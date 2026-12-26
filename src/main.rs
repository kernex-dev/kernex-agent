#![deny(clippy::unwrap_used, clippy::expect_used)]
#![cfg_attr(test, allow(clippy::unwrap_used, clippy::expect_used))]
#![deny(warnings)]

// All module declarations now live in `src/lib.rs`. main.rs imports
// the library's public surface so existing `cli::`, `commands::`,
// `mem::`, etc. paths continue to resolve. The binary entry point
// remains here; integration tests reach the same modules via the
// library crate path (e.g. `use kernex_agent::mem::cli::*`).
use kernex_agent::agent_sandbox::UserConfig;
use kernex_agent::approval::{in_foreground, ApprovalHook, Changes};
use kernex_agent::handoff::as_data;
#[cfg(feature = "memory-cli")]
use kernex_agent::mem;
use kernex_agent::runtime_glue::{report_flags, ReportHookRunner};
use kernex_agent::skills::limits::SkillLimits;
use kernex_agent::{
    build_provider, builtins, cli, cli_tools, commands, config, context_needs, data_dir_for,
    loader, project_trust, prompts, provider_check, scheduler, session, skills, stack,
    CliHookRunner, ProviderFlags, PROVIDERS,
};

use std::sync::Arc;

use anyhow::Context as _;
use clap::Parser;
use colored::Colorize;
use indicatif::{ProgressBar, ProgressStyle};
use kernex_core::context::ContextNeeds;
use kernex_core::message::Request;
use kernex_core::traits::Provider;
use kernex_runtime::{Runtime, RuntimeBuilder};
use rustyline::error::ReadlineError;
use rustyline::DefaultEditor;

use cli::{Cli, Command, CronAction, PipelineAction, SkillsAction};
use commands::CommandResult;
#[cfg(feature = "serve")]
use kernex_agent::serve::cmd_serve;

#[tokio::main]
async fn main() {
    if let Err(e) = run().await {
        // `kx mem *` subcommands render their own structured stderr line
        // (CC-6: a single JSON object on stderr when JSON mode is active,
        // `error: ...\n  Try: ...` on a TTY). Reprinting `e` here would
        // duplicate that. Every other error path keeps the colorized
        // top-level shape.
        if !is_already_rendered(&e) {
            eprintln!("{} {e}", "error:".red().bold());
        }
        std::process::exit(exit_code_for(&e).into());
    }
}

fn is_already_rendered(err: &anyhow::Error) -> bool {
    // Walk the whole anyhow chain, not just the leaf. A future `kx mem *`
    // handler that does `?` on a `kernex_memory::MemoryError` without an
    // explicit `.map_err(|e| CliError::Runtime { ... })` would otherwise
    // bypass this guard and double-print (one structured line from
    // `mem::dispatch`, one colorized `error: ...` line from main).
    #[cfg(feature = "memory-cli")]
    {
        for cause in err.chain() {
            if cause.is::<mem::errors::CliError>() {
                return true;
            }
        }
    }
    let _ = err;
    false
}

/// Map an error chain to the OS exit code the operator should see.
///
/// `kx mem *` subcommands surface a structured `CliError` whose
/// `exit_code()` follows ADR-005 of the kx-mem-cli-promotion change
/// (2 = usage, 3 = not found, 4 = sandbox refusal, 5 = runtime,
/// 7 = transient / retryable). Every other error path defaults to 1
/// so existing subcommands keep their pre-existing behavior.
fn exit_code_for(err: &anyhow::Error) -> u8 {
    #[cfg(feature = "memory-cli")]
    {
        // Walk the chain so a wrapped CliError still yields the correct
        // ADR-005 exit code. Matches the chain walk in `is_already_rendered`.
        for cause in err.chain() {
            if let Some(cli) = cause.downcast_ref::<mem::errors::CliError>() {
                return cli.exit_code();
            }
        }
    }
    let _ = err;
    1
}

async fn run() -> anyhow::Result<()> {
    let cli = Cli::parse();

    // Initialize a global tracing subscriber once, before subcommand dispatch.
    // Previously this was wired only inside `kx serve`, so every other command
    // (dev REPL, scheduler tick, pipeline runner, audit, docs) silently dropped
    // its `tracing::info!` / `tracing::warn!` output. `try_init` is used so
    // multiple subcommands within the same process (tests, or future
    // composition) don't panic on a re-init attempt.
    let _ = tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("warn")),
        )
        .with_writer(std::io::stderr)
        .try_init();

    let provider_flags = kernex_agent::provider_detect::provider_flags(&cli)?;

    match cli.command {
        Some(Command::Dev { message }) => cmd_dev(message, &provider_flags).await,
        Some(Command::Audit) => cmd_audit(&provider_flags).await,
        Some(Command::Docs) => cmd_docs(&provider_flags).await,
        Some(Command::Setup) => cmd_setup(&provider_flags).await,
        Some(Command::Init) => cmd_init().await,
        Some(Command::Doctor) => cmd_doctor(&provider_flags).await,
        Some(Command::Pipeline { action }) => cmd_pipeline(action, &provider_flags).await,
        Some(Command::Skills { action }) => cmd_skills(action).await,
        Some(Command::Cron { action }) => cmd_cron(action).await,
        Some(Command::Trust { revoke }) => cmd_trust(revoke, &provider_flags),
        #[cfg(feature = "serve")]
        Some(Command::Serve {
            host,
            port,
            auth_token,
            workers,
            tools,
        }) => cmd_serve(host, port, auth_token, workers, tools, &provider_flags).await,
        #[cfg(feature = "agent-claude")]
        Some(Command::Install {
            agent,
            preset,
            yes,
            dry_run,
            verify_deep,
        }) => {
            let args = kernex_agent::install::cli::InstallArgs {
                agent,
                preset,
                yes,
                dry_run,
                verify_deep,
            };
            let code = kernex_agent::install::cli::dispatch(args).await?;
            std::process::exit(code);
        }
        #[cfg(feature = "mcp")]
        Some(Command::Mcp) => kernex_agent::mcp::serve().await,
        // Without the feature the subcommand still parses, so `kx mcp`
        // fails here instead of being sent to the provider as a prompt.
        #[cfg(not(feature = "mcp"))]
        Some(Command::Mcp) => anyhow::bail!(
            "this kx build does not include the MCP server; rebuild with `--features mcp`"
        ),
        #[cfg(feature = "memory-cli")]
        Some(Command::Mem {
            action,
            json,
            compact,
            select,
        }) => {
            let cwd = std::env::current_dir()?;
            // `--project` is the global flag (shared with `kx dev`, `kx
            // serve`, etc). When the operator passes it, treat the
            // project as explicit (per-subcommand existence checks fire
            // per S-history-4). When omitted, derive from cwd and
            // auto-create the data dir on first use (matches
            // `kx mem search` and `kx dev`).
            let project_override = cli.project.clone();
            let default_project = project_override
                .clone()
                .unwrap_or_else(|| stack::project_name(&cwd));
            let flags = mem::RenderFlags {
                json,
                compact,
                select,
            };
            mem::dispatch(action, &default_project, project_override.as_deref(), flags).await
        }
        None => cmd_dev(cli.message, &provider_flags).await,
    }
}

fn cmd_trust(revoke: bool, flags: &ProviderFlags) -> anyhow::Result<()> {
    let cwd = std::env::current_dir()?;
    let config = config::ProjectConfig::load(&cwd)?;
    let name = flags
        .project
        .clone()
        .unwrap_or_else(|| stack::project_name(&cwd));
    project_trust::run_command(&data_dir_for(&name), &cwd, &config, revoke)
}

async fn cmd_skills(action: SkillsAction) -> anyhow::Result<()> {
    let cwd = std::env::current_dir()?;
    let project_config = config::ProjectConfig::load(&cwd)?;
    let project_name = stack::project_name(&cwd);
    let data_dir = data_dir_for(&project_name);
    let policy = project_config.skills_policy();

    match action {
        SkillsAction::List => {
            skills::cli_handler::list_skills(&data_dir).await;
            Ok(())
        }
        SkillsAction::Add {
            source,
            trust,
            force,
            yes,
        } => skills::cli_handler::add_skill(&data_dir, &source, &trust, &policy, force, yes)
            .await
            .map_err(anyhow::Error::msg),
        SkillsAction::Remove { name } => skills::cli_handler::remove_skill(&data_dir, &name)
            .await
            .map_err(anyhow::Error::msg),
        SkillsAction::Trust { name, level } => {
            skills::cli_handler::trust_skill(&data_dir, &name, &level).map_err(anyhow::Error::msg)
        }
        SkillsAction::Verify => {
            skills::cli_handler::verify_skills(&data_dir).await;
            Ok(())
        }
        SkillsAction::Lint { path } => {
            let lint_path = std::path::Path::new(&path);
            if skills::cli_handler::lint_skill_dir(lint_path) {
                Ok(())
            } else {
                // Returning Err lets `main` set the exit code in one place
                // after the tracing subscriber has flushed. Calling
                // process::exit here skips tokio destructors and any
                // buffered tracing output, dropping diagnostic context.
                Err(anyhow::anyhow!("lint failed"))
            }
        }
    }
}

/// The dev prompt, the user's `~/.kx/CLAUDE.md` and, once accepted, the
/// project's own instructions (see [`project_trust`]).
fn project_system_prompt(
    stack: stack::Stack,
    project_name: &str,
    cwd: &std::path::Path,
    data_dir: &std::path::Path,
    config: &config::ProjectConfig,
) -> String {
    let mut prompt = prompts::dev_system_prompt(stack, project_name, cwd);

    let global = loader::SystemPromptLoader::new(cwd).load_global();
    let project = project_trust::accepted_text(data_dir, cwd, config).unwrap_or_default();
    for text in [global, project] {
        if !text.is_empty() {
            prompt.push_str("\n\n");
            prompt.push_str(&text);
        }
    }
    prompt
}

/// `--changes`, else `changes` in the user's config.
fn changes_setting(flags: &ProviderFlags) -> anyhow::Result<Option<Changes>> {
    Ok(flags.access.changes.or(UserConfig::load()?.changes))
}

async fn cmd_dev(one_shot: Option<String>, flags: &ProviderFlags) -> anyhow::Result<()> {
    let cwd = std::env::current_dir()?;
    let project_config = config::ProjectConfig::load(&cwd)?;
    let detected_stack = project_config.resolve_stack(stack::detect(&cwd));
    let project_name = flags
        .project
        .clone()
        .unwrap_or_else(|| stack::project_name(&cwd));

    let data_dir = data_dir_for(&project_name);

    let mut system_prompt = project_system_prompt(
        detected_stack,
        &project_name,
        &cwd,
        &data_dir,
        &project_config,
    );

    let skills_manifest = skills::manifest::SkillsManifest::load(&data_dir);
    let loaded_skills = skills::prompt::load_skills(&data_dir, skills_manifest.list());
    // With a read tool the model opens each skill's file when it needs it;
    // an agent CLI has one only when its tool list names `Read`.
    let cli_tools = kernex_agent::cli_tools::for_flags(flags)?;
    let mode = skills::prompt::SkillsPromptMode::for_tools(cli_tools.as_deref());
    let skills_section = skills::prompt::build_skills_prompt(&loaded_skills, mode);
    system_prompt.push_str(&skills_section);

    // Before the runtime creates the database.
    let is_first_run = !data_dir.join("memory.db").exists();
    let (raw_provider, model_label) = build_provider(flags, &project_config, &data_dir)?;
    let provider: Arc<dyn Provider> = Arc::from(raw_provider);
    let changes = changes_setting(flags)?.unwrap_or(Changes::Ask);

    provider_check::check_provider(provider.as_ref(), flags).await?;

    // The runtime starts whatever commands installed skills declare.
    skills::guard::check_installed(&data_dir).map_err(|e| anyhow::anyhow!(e))?;
    let limits = SkillLimits::new(&data_dir);
    if mode == skills::prompt::SkillsPromptMode::FullBodies {
        limits.mark_read(loaded_skills.iter().map(|s| s.installed.name.as_str()));
    }
    let runtime = Arc::new(
        RuntimeBuilder::new()
            .data_dir(&data_dir.to_string_lossy())
            .system_prompt(&system_prompt)
            .channel(flags.channel.as_deref().unwrap_or("cli"))
            .project(&project_name)
            .auto_compact(flags.auto_compact)
            .hook_runner(Arc::new(ApprovalHook::new(
                changes,
                limits,
                CliHookRunner {
                    verbose: flags.verbose,
                },
            )))
            .build()
            .await
            .with_context(|| {
                format!(
                    "initializing runtime for project '{project_name}' (data_dir = {})",
                    data_dir.display()
                )
            })?,
    );

    let needs = context_needs(flags.no_memory);

    if let Some(msg) = one_shot {
        // One-shot mode does not need the scheduler running.
        let request = Request::text("user", &msg);
        let no_spinner = ProgressBar::hidden();
        let answer = runtime.complete_with_needs(provider.as_ref(), &request, &needs);
        let response = in_foreground(&no_spinner, answer).await.map_err(|e| {
            anyhow::anyhow!(provider_check::explain_error(
                provider.name(),
                &data_dir,
                &e
            ))
        })?;
        println!("{}", response.text);
        if needs.store {
            commands::close_conversation(&runtime).await;
        }
        return Ok(());
    }

    let scheduler_handle = scheduler::spawn_for_session(&runtime, &provider, &needs, 60);

    if is_first_run {
        show_first_run_welcome(changes == Changes::Ask && !cli_tools::is_agent_cli(&flags.name));
    }

    println!(
        "{} {} ({}) [{}]",
        "kx dev".green().bold(),
        project_name.bold(),
        detected_stack,
        model_label.cyan()
    );
    println!("{}", "Type /help for commands, /quit to exit.\n".dimmed());
    if changes == Changes::Ask && cli_tools::is_agent_cli(&flags.name) {
        println!(
            "  {} {} runs its own tools and edits files without asking. \
             Use {} to only read.\n",
            "note:".yellow(),
            flags.name.trim(),
            "--changes deny".cyan()
        );
    }

    if skills_manifest.list().is_empty() {
        println!(
            "  {} No skills installed. Run {} to set up builtin skills.\n",
            "tip:".yellow(),
            "kx init".cyan().bold()
        );
    }

    let history_path = session::history_path(&data_dir, &needs);
    let editor = Arc::new(tokio::sync::Mutex::new(session::create_editor(
        &history_path,
    )?));
    let mut last_input: Option<String> = None;

    loop {
        let input = {
            let ed = editor.clone();
            match tokio::task::spawn_blocking(move || ed.blocking_lock().readline("> ")).await? {
                Ok(line) => line,
                Err(ReadlineError::Interrupted) => {
                    graceful_shutdown(&runtime, &needs).await;
                    session::save_history(&editor, &history_path).await;
                    break;
                }
                Err(ReadlineError::Eof) => {
                    graceful_shutdown(&runtime, &needs).await;
                    session::save_history(&editor, &history_path).await;
                    break;
                }
                Err(e) => {
                    eprintln!("{} readline: {e}", "error:".red().bold());
                    break;
                }
            }
        };

        let trimmed = input.trim();

        if trimmed.is_empty() {
            continue;
        }

        editor.lock().await.add_history_entry(&input).ok();

        if trimmed == "\"\"\"" {
            let multiline = read_multiline(&editor).await;
            match multiline {
                Some(text) if !text.trim().is_empty() => {
                    let ok = send_message(&runtime, provider.as_ref(), &needs, &text).await;
                    if !ok {
                        last_input = Some(text);
                    } else {
                        last_input = None;
                    }
                }
                _ => continue,
            }
            continue;
        }

        if trimmed.starts_with("\"\"\"") {
            let first = trimmed.trim_start_matches("\"\"\"");
            let rest = read_multiline(&editor).await.unwrap_or_default();
            let full = format!("{first}\n{rest}");
            if !full.trim().is_empty() {
                let ok = send_message(&runtime, provider.as_ref(), &needs, &full).await;
                if !ok {
                    last_input = Some(full);
                } else {
                    last_input = None;
                }
            }
            continue;
        }

        if trimmed == "/retry" {
            match &last_input {
                Some(msg) => {
                    println!("{}", "  Retrying last message...".dimmed());
                    let ok = send_message(&runtime, provider.as_ref(), &needs, msg).await;
                    if ok {
                        last_input = None;
                    }
                }
                None => {
                    eprintln!("{}", "  Nothing to retry.\n".dimmed());
                }
            }
            continue;
        }

        if trimmed.starts_with('/') {
            match commands::handle(trimmed, &runtime, detected_stack, &project_config, &needs).await
            {
                CommandResult::Quit => {
                    graceful_shutdown(&runtime, &needs).await;
                    session::save_history(&editor, &history_path).await;
                    break;
                }
                CommandResult::Continue => continue,
                CommandResult::Unknown => {
                    eprintln!("{} Unknown command: {trimmed}\n", "warn:".yellow().bold());
                    continue;
                }
            }
        }

        let ok = send_message(&runtime, provider.as_ref(), &needs, trimmed).await;
        if !ok {
            last_input = Some(trimmed.to_string());
        } else {
            last_input = None;
        }
    }

    // Stop the scheduler so any in-flight task batch settles before the
    // tokio runtime drops; without this, the loop runs until the runtime
    // tears down and KAIROS tasks may be cancelled mid-completion.
    scheduler::shutdown(scheduler_handle).await;

    Ok(())
}

async fn send_message(
    runtime: &Runtime,
    provider: &dyn Provider,
    needs: &ContextNeeds,
    input: &str,
) -> bool {
    let spinner = create_spinner("Thinking...");

    let request = Request::text("user", input);
    let answer = runtime.complete_with_needs(provider, &request, needs);
    let result = in_foreground(&spinner, answer).await;

    spinner.finish_and_clear();

    match result {
        Ok(response) => {
            println!("\n{}\n", response.text);
            true
        }
        Err(e) => {
            let data_dir = std::path::Path::new(&runtime.data_dir);
            let text = provider_check::explain_error(provider.name(), data_dir, &e);
            eprintln!("{} {text}\n", "error:".red().bold());
            false
        }
    }
}

fn create_spinner(msg: &str) -> ProgressBar {
    let pb = ProgressBar::new_spinner();
    let style = ProgressStyle::default_spinner()
        .tick_strings(&["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"]);
    if let Ok(s) = style.template("{spinner:.cyan} {msg}") {
        pb.set_style(s);
    }
    pb.set_message(msg.to_string());
    pb.enable_steady_tick(std::time::Duration::from_millis(80));
    pb
}

async fn read_multiline(editor: &Arc<tokio::sync::Mutex<DefaultEditor>>) -> Option<String> {
    println!(
        "{}",
        "  Multiline mode (\"\"\" to finish, Ctrl+C to cancel)".dimmed()
    );
    let mut lines = Vec::new();
    let mut line_num: usize = 1;
    loop {
        let prompt = format!("{} {} ", format!("{line_num:>3}").cyan(), "|".dimmed());
        let ed = editor.clone();
        match tokio::task::spawn_blocking(move || ed.blocking_lock().readline(&prompt))
            .await
            .ok()?
        {
            Ok(line) => {
                if line.trim() == "\"\"\"" {
                    break;
                }
                lines.push(line);
                line_num += 1;
            }
            Err(_) => return None,
        }
    }
    let count = lines.len();
    println!("{}", format!("  ({count} lines captured)").dimmed());
    Some(lines.join("\n"))
}

/// End the session. Closing the conversation writes to memory, so a
/// session without memory (`needs.store` off) skips it.
async fn graceful_shutdown(runtime: &Runtime, needs: &ContextNeeds) {
    if needs.store {
        commands::close_conversation(runtime).await;
    }
    println!("{}", "Bye.".dimmed());
}

/// Shown the first time kx runs in a project. `asks` is whether kx asks
/// before a change in this session.
fn show_first_run_welcome(asks: bool) {
    println!();
    println!("{}", "Welcome to kx!".green().bold());
    println!("Ask in your own words. kx reads the files of this project to answer.");
    if asks {
        println!("It shows you every edit and command first, and waits for your yes.");
    }
    println!("\nTry one of these:");
    for example in [
        "Explain what this project does",
        "Find a bug in the code I changed last",
        "Add a test for the main function",
    ] {
        println!("  {}", example.cyan());
    }
    println!();
}

/// Whether kx has a provider without being told one on the command line.
fn has_provider() -> anyhow::Result<bool> {
    let named = std::env::var("KERNEX_PROVIDER")
        .ok()
        .or(UserConfig::load()?.provider);
    Ok(kernex_agent::provider_detect::choose(named.as_deref()).is_ok())
}

async fn cmd_setup(flags: &ProviderFlags) -> anyhow::Result<()> {
    if !project_trust::has_terminal() {
        anyhow::bail!(
            "`kx setup` asks questions and needs a terminal. Without one, set `provider` and \
             `model` in {}, or pass --provider and -m.",
            UserConfig::path().display()
        );
    }
    let cwd = std::env::current_dir()?;
    let project = flags
        .project
        .clone()
        .unwrap_or_else(|| stack::project_name(&cwd));
    let data_dir = data_dir_for(&project);
    let picked = tokio::task::block_in_place(|| kernex_agent::setup::run(&data_dir))?;
    let Some(picked) = picked.filter(|p| p.ready) else {
        return Ok(());
    };
    let flags = ProviderFlags {
        name: picked.provider,
        saved_model: picked.model,
        base_url: None,
        ..flags.clone()
    };
    let flags = kernex_agent::provider_detect::with_ollama_host(flags);
    let (provider, _) = build_provider(&flags, &config::ProjectConfig::default(), &data_dir)?;
    provider_check::check_provider(provider.as_ref(), &flags).await?;
    println!(
        "\nReady. Go to a project and run {}, or ask one question:\n\n    {}\n",
        "kx".cyan(),
        "kx \"Explain what this project does\"".cyan()
    );
    Ok(())
}

async fn cmd_init() -> anyhow::Result<()> {
    let cwd = std::env::current_dir()?;
    let project_name = stack::project_name(&cwd);
    let data_dir = data_dir_for(&project_name);

    std::fs::create_dir_all(&data_dir)?;

    println!(
        "  {} builtin skills from kernex-dev...",
        "Installing".dimmed()
    );
    let installed = builtins::install_builtin_skills(&data_dir)?;

    println!("{}", "kx init complete.".green().bold());
    println!("  {} {}", "Project:".dimmed(), project_name.bold());
    println!("  {} {}", "Data dir:".dimmed(), data_dir.display());
    println!(
        "  {} {installed} builtin skills installed",
        "Skills:".dimmed()
    );
    let next = if has_provider()? {
        format!("Run {} to start.", "kx".cyan())
    } else {
        format!("Next, choose an AI model: {}", "kx setup".cyan())
    };
    println!("\n  {next}\n");
    Ok(())
}

/// Diagnose the local kx install. Reports binary version, project + stack
/// detection, data dir status, `.kx.toml` parse health, the per-provider
/// API-key matrix (which env vars are set), and an availability probe of the
/// active provider. Surfaces the common case where a stale `KERNEX_*_API_KEY`
/// export shadows a saved config or where the configured provider's CLI/SDK
/// is simply not reachable.
async fn cmd_doctor(flags: &ProviderFlags) -> anyhow::Result<()> {
    let cwd = std::env::current_dir()?;
    let project_name = flags
        .project
        .clone()
        .unwrap_or_else(|| stack::project_name(&cwd));
    let detected = stack::detect(&cwd);
    let data_dir = data_dir_for(&project_name);

    println!("\n  {}", "kx doctor".bold());
    println!("  {} {}", "version:".dimmed(), env!("CARGO_PKG_VERSION"));
    if let Ok(exe) = std::env::current_exe() {
        println!("  {} {}", "binary:".dimmed(), exe.display());
    }

    println!("\n  {}", "Project".bold());
    println!("  {} {}", "cwd:".dimmed(), cwd.display());
    println!("  {} {project_name}", "name:".dimmed());
    println!("  {} {detected}", "stack:".dimmed());
    println!("  {} {}", "data dir:".dimmed(), data_dir.display());
    if data_dir.exists() {
        println!("  {} present", "data dir status:".dimmed());
    } else {
        println!(
            "  {} missing — run {} to bootstrap",
            "WARN".yellow().bold(),
            "kx init".cyan()
        );
    }

    let kx_toml = cwd.join(".kx.toml");
    if kx_toml.exists() {
        match config::ProjectConfig::load(&cwd) {
            Ok(_) => println!("  {} .kx.toml parses cleanly", "OK".green().bold()),
            Err(e) => println!("  {} .kx.toml: {e}", "FAIL".red().bold()),
        }
    } else {
        println!("  {} no .kx.toml (using defaults)", "info:".dimmed());
    }

    println!("\n  {}", "Providers".bold());
    let active = |name: &str| name.eq_ignore_ascii_case(flags.name.trim());
    for spec in PROVIDERS {
        let marker = if active(spec.name) { "*" } else { " " };
        let key_status = kernex_agent::provider_detect::doctor_status(spec, flags);
        println!("  {marker} {:<12} {key_status}", spec.name);
    }

    println!("\n  {}", "Active provider check".bold());
    let project_config = config::ProjectConfig::load(&cwd).unwrap_or_default();
    match build_provider(flags, &project_config, &data_dir) {
        Ok((provider, label)) => {
            println!("  {} {label}", "selected:".dimmed());
            if provider.name() == "claude-code" {
                let status = provider_check::claude_login_status(&data_dir);
                println!("  {} {status}", "claude-code".dimmed());
            }
            match provider_check::check_provider(provider.as_ref(), flags).await {
                Ok(()) => {
                    println!("  {} provider is reachable", "OK".green().bold());
                    if let Some(problem) = provider_check::missing_ollama_model(&label, flags) {
                        println!("  {} {problem}", "FAIL".red().bold());
                    }
                }
                Err(e) => {
                    println!("  {} {e}", "FAIL".red().bold());
                }
            }
        }
        Err(e) => {
            println!("  {} could not build provider: {e}", "FAIL".red().bold());
        }
    }

    println!();
    Ok(())
}

async fn cmd_pipeline(action: PipelineAction, flags: &ProviderFlags) -> anyhow::Result<()> {
    let cwd = std::env::current_dir()?;
    let project_config = config::ProjectConfig::load(&cwd)?;
    let project_name = flags
        .project
        .clone()
        .unwrap_or_else(|| stack::project_name(&cwd));
    let data_dir = data_dir_for(&project_name);

    match action {
        PipelineAction::Run { name } => {
            let data_str = data_dir.to_string_lossy();
            let loaded = kernex_pipelines::load_topology(&data_str, &name)?;

            println!(
                "{} {} (v{})",
                "pipeline:".green().bold(),
                loaded.topology.topology.name.bold(),
                loaded.topology.topology.version
            );
            println!(
                "  {} {}",
                "Description:".dimmed(),
                loaded.topology.topology.description
            );
            println!(
                "  {} {} phases, {} agents\n",
                "Topology:".dimmed(),
                loaded.topology.phases.len(),
                loaded.agents.len()
            );

            let (provider, _model_label) = build_provider(flags, &project_config, &data_dir)?;
            provider_check::check_provider(provider.as_ref(), flags).await?;

            // Pre-build one Runtime per unique agent so each runs with its own system prompt.
            // Running a pipeline asks for its work, so it stops for a question
            // only when the user set that.
            let changes = changes_setting(flags)?.unwrap_or(Changes::Allow);
            if changes == Changes::Allow {
                println!(
                    "{}\n",
                    "This pipeline edits files and runs commands without asking. \
                     Use `--changes ask` to approve each one."
                        .yellow()
                );
            }
            let hook = Arc::new(ApprovalHook::new(
                changes,
                SkillLimits::new(&data_dir),
                CliHookRunner {
                    verbose: flags.verbose,
                },
            ));
            let mut agent_runtimes: std::collections::HashMap<String, Runtime> =
                std::collections::HashMap::new();
            for phase in &loaded.topology.phases {
                build_agent_runtime(
                    &data_str,
                    &loaded,
                    &phase.agent,
                    &project_name,
                    &hook,
                    &mut agent_runtimes,
                )
                .await?;
                if phase.phase_type == kernex_pipelines::PhaseType::CorrectiveLoop {
                    if let Some(ref retry) = phase.retry {
                        build_agent_runtime(
                            &data_str,
                            &loaded,
                            &retry.fix_agent,
                            &project_name,
                            &hook,
                            &mut agent_runtimes,
                        )
                        .await?;
                    }
                }
            }

            let needs = context_needs(flags.no_memory);

            let handoff_dir = cwd.join(".kx-pipeline").join(&name);
            std::fs::create_dir_all(&handoff_dir)?;

            let mut prev_output: Option<(String, String)> = None;

            for (i, phase) in loaded.topology.phases.iter().enumerate() {
                let phase_num = i + 1;
                let total = loaded.topology.phases.len();

                println!(
                    "{} [{phase_num}/{total}] {} (agent: {})",
                    "phase:".cyan().bold(),
                    phase.name.bold(),
                    phase.agent
                );

                if let Some(ref pre_val) = phase.pre_validation {
                    check_pre_validation(pre_val, &cwd)?;
                }

                let prompt = build_phase_prompt(
                    &phase.name,
                    &loaded.topology.topology.name,
                    prev_output.as_ref(),
                );

                let output = run_phase_with_retry(
                    &agent_runtimes,
                    provider.as_ref(),
                    &needs,
                    phase,
                    &cwd,
                    &prompt,
                )
                .await?;

                let handoff_file = handoff_dir.join(format!("{}.md", phase.name));
                std::fs::write(&handoff_file, output.as_bytes())?;

                println!("{}\n", output);
                prev_output = Some((phase.name.clone(), output));
            }

            println!("{}", "Pipeline complete.".green().bold());
            Ok(())
        }
        PipelineAction::List => {
            let topologies_dir = data_dir.join("topologies");
            if !topologies_dir.exists() {
                println!(
                    "{}",
                    "  No pipelines found. Add topologies to ~/.kx/projects/<project>/topologies/\n"
                        .dimmed()
                );
                return Ok(());
            }

            println!("\n  {}\n", "Available pipelines".bold());
            let entries = std::fs::read_dir(&topologies_dir)?;
            let mut found = false;
            for entry in entries.flatten() {
                if entry.file_type().map(|t| t.is_dir()).unwrap_or(false) {
                    let name = entry.file_name().to_string_lossy().to_string();
                    let toml_path = entry.path().join("TOPOLOGY.toml");
                    if toml_path.exists() {
                        println!("  {}", name.cyan());
                        found = true;
                    }
                }
            }
            if !found {
                println!("{}", "  No pipelines found.\n".dimmed());
            } else {
                println!();
            }
            Ok(())
        }
    }
}

async fn cmd_audit(flags: &ProviderFlags) -> anyhow::Result<()> {
    run_oneshot_command(flags, "audit", "kx audit", |stack, name| {
        format!(
            "Perform a comprehensive repository health audit for this {} project '{}'.\n\n\
             Check and report on:\n\
             1. **Dependencies** — outdated, vulnerable, or unused deps\n\
             2. **Tests** — test coverage, missing tests, flaky tests\n\
             3. **Code quality** — linting issues, dead code, complexity hotspots\n\
             4. **Documentation** — missing or outdated docs, README completeness\n\
             5. **Project structure** — file organization, naming conventions\n\
             6. **Security** — hardcoded secrets, insecure patterns\n\
             7. **CI/CD** — build config, missing checks\n\n\
             Provide a structured report with severity levels (critical/warning/info) \
             and actionable recommendations. \
             This is a report: you can read and search files, not change them or run commands.",
            stack, name
        )
    })
    .await
}

async fn cmd_docs(flags: &ProviderFlags) -> anyhow::Result<()> {
    run_oneshot_command(flags, "docs", "kx docs", |stack, name| {
        format!(
            "Perform a documentation audit for this {} project '{}'.\n\n\
             Analyze and report on:\n\
             1. **README** — completeness, accuracy, setup instructions\n\
             2. **API docs** — missing or outdated function/module documentation\n\
             3. **Inline comments** — misleading or stale comments\n\
             4. **Examples** — missing usage examples, broken code snippets\n\
             5. **Changelog** — whether changes are tracked\n\
             6. **Architecture docs** — missing high-level design documentation\n\n\
             For each issue found, suggest specific fixes. \
             Flag any docs that reference code that no longer exists. \
             This is a report: you can read and search files, not change them or run commands.",
            stack, name
        )
    })
    .await
}

async fn run_oneshot_command(
    flags: &ProviderFlags,
    channel: &str,
    label: &str,
    build_prompt: impl FnOnce(stack::Stack, &str) -> String,
) -> anyhow::Result<()> {
    let flags = &report_flags(flags);
    let cwd = std::env::current_dir()?;
    let project_config = config::ProjectConfig::load(&cwd)?;
    let detected_stack = project_config.resolve_stack(stack::detect(&cwd));
    let project_name = flags
        .project
        .clone()
        .unwrap_or_else(|| stack::project_name(&cwd));
    let data_dir = data_dir_for(&project_name);

    let (provider, _model_label) = build_provider(flags, &project_config, &data_dir)?;
    provider_check::check_provider(provider.as_ref(), flags).await?;

    let system_prompt = project_system_prompt(
        detected_stack,
        &project_name,
        &cwd,
        &data_dir,
        &project_config,
    );

    // The runtime starts whatever commands installed skills declare.
    skills::guard::check_installed(&data_dir).map_err(|e| anyhow::anyhow!(e))?;
    let runtime = RuntimeBuilder::new()
        .data_dir(&data_dir.to_string_lossy())
        .system_prompt(&system_prompt)
        .channel(channel)
        .project(&project_name)
        .auto_compact(flags.auto_compact)
        .hook_runner(Arc::new(ReportHookRunner(CliHookRunner {
            verbose: flags.verbose,
        })))
        .build()
        .await?;

    let needs = context_needs(flags.no_memory);
    let prompt = build_prompt(detected_stack, &project_name);

    println!(
        "{} {} ({})\n",
        label.green().bold(),
        project_name.bold(),
        detected_stack
    );

    let spinner = create_spinner(&format!("Running {channel}..."));
    let request = Request::text("user", &prompt);
    let result = runtime
        .complete_with_needs(provider.as_ref(), &request, &needs)
        .await;
    spinner.finish_and_clear();

    if needs.store {
        commands::close_conversation(&runtime).await;
    }

    // An error here sets the exit code, so a script or a CI job sees it.
    let response = result.map_err(|e| {
        let text = provider_check::explain_error(provider.name(), &data_dir, &e);
        anyhow::anyhow!("{channel} failed: {text}")
    })?;
    println!("{}\n", response.text);
    Ok(())
}

async fn cmd_cron(action: CronAction) -> anyhow::Result<()> {
    let cwd = std::env::current_dir()?;
    let project_name = stack::project_name(&cwd);
    let data_dir = data_dir_for(&project_name);

    // The runtime starts whatever commands installed skills declare.
    skills::guard::check_installed(&data_dir).map_err(|e| anyhow::anyhow!(e))?;
    let runtime = RuntimeBuilder::new()
        .data_dir(&data_dir.to_string_lossy())
        .system_prompt("")
        .channel("cron")
        .project(&project_name)
        .build()
        .await?;

    match action {
        CronAction::Create {
            description,
            at,
            repeat,
        } => {
            let id = runtime
                .store
                .create_task(
                    "cli",
                    "user",
                    "cli",
                    &description,
                    &at,
                    repeat.as_deref(),
                    "scheduled",
                    &project_name,
                )
                .await
                .map_err(anyhow::Error::msg)?;
            println!("{} {}", "scheduled:".green().bold(), &id[..8.min(id.len())]);
            println!("  {} {}", "task:".dimmed(), description);
            println!("  {} {}", "at:".dimmed(), at);
            if let Some(r) = repeat {
                println!("  {} {}", "repeat:".dimmed(), r);
            }
        }
        CronAction::List => {
            let tasks = runtime
                .store
                .get_tasks_for_sender("user")
                .await
                .map_err(anyhow::Error::msg)?;
            if tasks.is_empty() {
                println!("{}", "  No scheduled tasks.\n".dimmed());
            } else {
                println!("\n  {}\n", "Scheduled tasks".bold());
                for (id, description, due_at, repeat, _task_type, _project) in &tasks {
                    let short = &id[..8.min(id.len())];
                    let repeat_label = repeat
                        .as_deref()
                        .map(|r| format!(" [{r}]"))
                        .unwrap_or_default();
                    println!("  {} {}{}", short.cyan(), description, repeat_label);
                    println!("       {} {}", "due:".dimmed(), due_at);
                }
                println!();
            }
        }
        CronAction::Delete { id } => {
            let cancelled = runtime
                .store
                .cancel_task(&id, "user")
                .await
                .map_err(anyhow::Error::msg)?;
            if cancelled {
                println!("{} {}", "cancelled:".green().bold(), id);
            } else {
                eprintln!(
                    "{} No pending task found with ID prefix: {id}",
                    "error:".red().bold()
                );
            }
        }
    }

    Ok(())
}

/// The message for a phase, with the name and output of the one before it.
fn build_phase_prompt(
    phase_name: &str,
    pipeline_name: &str,
    prev_output: Option<&(String, String)>,
) -> String {
    let mut prompt = format!(
        "Execute phase '{}' of pipeline '{}'. Work in the current directory.",
        phase_name, pipeline_name
    );
    if let Some((name, output)) = prev_output {
        prompt.push_str("\n\n## Previous phase output\n");
        prompt.push_str(&as_data(&format!("phase '{name}'"), output));
    }
    prompt
}

fn check_pre_validation(
    validation: &kernex_pipelines::ValidationConfig,
    cwd: &std::path::Path,
) -> anyhow::Result<()> {
    match &validation.validation_type {
        kernex_pipelines::ValidationType::FileExists => {
            for path in &validation.paths {
                if !cwd.join(path).exists() {
                    anyhow::bail!("Pre-validation failed: required file '{}' not found", path);
                }
            }
        }
        kernex_pipelines::ValidationType::FilePatterns => {
            for pattern in &validation.patterns {
                if !dir_contains_pattern(cwd, pattern) {
                    anyhow::bail!(
                        "Pre-validation failed: no file matching '{}' found",
                        pattern
                    );
                }
            }
        }
    }
    Ok(())
}

fn missing_post_validation_paths(paths: &[String], cwd: &std::path::Path) -> Vec<String> {
    paths
        .iter()
        .filter(|p| !cwd.join(p.as_str()).exists())
        .cloned()
        .collect()
}

fn dir_contains_pattern(dir: &std::path::Path, pattern: &str) -> bool {
    /// Cap recursion to keep `kx pipeline run` from stack-overflowing on a
    /// deep node_modules tree (or a symlink loop). 32 levels is well past
    /// any sane source tree.
    const MAX_DEPTH: usize = 32;
    fn walk(dir: &std::path::Path, pattern: &str, depth: usize) -> bool {
        if depth > MAX_DEPTH {
            return false;
        }
        let Ok(entries) = std::fs::read_dir(dir) else {
            return false;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let file_name = entry.file_name();
            let name = file_name.to_string_lossy();
            if name.starts_with('.') {
                continue;
            }
            // file_type() does not follow symlinks; refuse to descend into
            // links to avoid loops via /tmp -> ../tmp etc.
            let file_type = match entry.file_type() {
                Ok(t) => t,
                Err(_) => continue,
            };
            if file_type.is_symlink() {
                continue;
            }
            if file_type.is_dir() {
                if walk(&path, pattern, depth + 1) {
                    return true;
                }
            } else if matches_glob_pattern(&name, pattern) {
                return true;
            }
        }
        false
    }
    walk(dir, pattern, 0)
}

fn matches_glob_pattern(name: &str, pattern: &str) -> bool {
    if !pattern.contains('*') {
        return name == pattern;
    }
    let parts: Vec<&str> = pattern.splitn(2, '*').collect();
    match parts.as_slice() {
        [prefix, suffix] => name.starts_with(prefix) && name.ends_with(suffix),
        _ => name == pattern,
    }
}

async fn build_agent_runtime(
    data_str: &str,
    loaded: &kernex_pipelines::LoadedTopology,
    agent_name: &str,
    project_name: &str,
    hook: &Arc<ApprovalHook>,
    runtimes: &mut std::collections::HashMap<String, Runtime>,
) -> anyhow::Result<()> {
    if runtimes.contains_key(agent_name) {
        return Ok(());
    }
    let content = loaded.agent_content(agent_name)?;
    // The runtime starts whatever commands installed skills declare.
    skills::guard::check_installed(std::path::Path::new(data_str))
        .map_err(|e| anyhow::anyhow!(e))?;
    let runtime = RuntimeBuilder::new()
        .data_dir(data_str)
        .system_prompt(content)
        .channel("pipeline")
        .project(project_name)
        .hook_runner(hook.clone())
        .build()
        .await?;
    runtimes.insert(agent_name.to_string(), runtime);
    Ok(())
}

async fn run_phase_with_retry(
    runtimes: &std::collections::HashMap<String, Runtime>,
    provider: &dyn Provider,
    needs: &ContextNeeds,
    phase: &kernex_pipelines::Phase,
    cwd: &std::path::Path,
    prompt: &str,
) -> anyhow::Result<String> {
    let runtime = runtimes
        .get(phase.agent.as_str())
        .ok_or_else(|| anyhow::anyhow!("No runtime for agent '{}'", phase.agent))?;

    let mut output = execute_single_phase(runtime, provider, needs, &phase.name, prompt).await?;

    match &phase.phase_type {
        kernex_pipelines::PhaseType::CorrectiveLoop => {}
        _ => return Ok(output),
    }

    let retry = match &phase.retry {
        Some(r) => r,
        None => return Ok(output),
    };

    let post_paths = match &phase.post_validation {
        Some(p) => p.clone(),
        None => return Ok(output),
    };

    let fix_runtime = runtimes
        .get(retry.fix_agent.as_str())
        .ok_or_else(|| anyhow::anyhow!("No runtime for fix agent '{}'", retry.fix_agent))?;

    for attempt in 0..retry.max {
        let missing = missing_post_validation_paths(&post_paths, cwd);
        if missing.is_empty() {
            return Ok(output);
        }

        eprintln!(
            "{} post-validation: {} path(s) missing (attempt {}/{}): {}",
            "warn:".yellow().bold(),
            missing.len(),
            attempt + 1,
            retry.max,
            missing.join(", ")
        );

        let fix_prompt = format!(
            "The following outputs from phase '{}' are missing:\n{}\n\n\
             Correct the issue so all required outputs are produced.",
            phase.name,
            missing.join("\n"),
        );

        if let Err(e) =
            execute_single_phase(fix_runtime, provider, needs, &retry.fix_agent, &fix_prompt).await
        {
            eprintln!(
                "{} fix agent '{}' failed: {e}",
                "warn:".yellow().bold(),
                retry.fix_agent
            );
        }

        output = execute_single_phase(runtime, provider, needs, &phase.name, prompt).await?;
    }

    let missing = missing_post_validation_paths(&post_paths, cwd);
    if !missing.is_empty() {
        anyhow::bail!(
            "Phase '{}' post-validation failed after {} retries. Missing: {}",
            phase.name,
            retry.max,
            missing.join(", ")
        );
    }

    Ok(output)
}

async fn execute_single_phase(
    runtime: &Runtime,
    provider: &dyn Provider,
    needs: &ContextNeeds,
    label: &str,
    prompt: &str,
) -> anyhow::Result<String> {
    let spinner = create_spinner(&format!("Running {label}..."));
    let request = Request::text("pipeline", prompt);
    let answer = runtime.complete_with_needs(provider, &request, needs);
    let result = in_foreground(&spinner, answer).await;
    spinner.finish_and_clear();
    Ok(result?.text)
}
