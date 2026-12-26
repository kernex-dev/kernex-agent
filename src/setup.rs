//! `kx setup`: choose how kx reaches an AI model, and remember it.
//!
//! It also starts by itself when someone runs `kx` in a terminal and no
//! provider is usable, so that the first command leads somewhere. The
//! choice goes to `~/.kx/config.toml`. An API key never does: kx reads keys
//! from the environment, and setup shows the line that puts one there.

use std::io::{BufRead, Write};
use std::path::Path;

use anyhow::Context;
use colored::Colorize;

use crate::agent_sandbox::UserConfig;
use crate::provider_check::has_claude_login;
use crate::provider_detect::{ollama_chat_models, ollama_host, on_path, OllamaModel};
use crate::runtime_glue::{api_key_var, CLAUDE_OAUTH_TOKEN_ENV};

/// What the user chose.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Picked {
    pub provider: String,
    pub model: Option<String>,
    /// Whether kx can start now. When not, setup said what is left to do.
    pub ready: bool,
}

/// How one part of the dialog ended.
enum Step {
    Done(Picked),
    Back,
    /// The user left, or the terminal closed.
    Quit,
}

/// Providers that take an API key: name, title, where to create a key.
const KEYED: [(&str, &str, &str); 9] = [
    (
        "anthropic",
        "Anthropic (Claude)",
        "https://platform.claude.com/settings/keys",
    ),
    ("openai", "OpenAI", "https://platform.openai.com/api-keys"),
    (
        "gemini",
        "Google Gemini",
        "https://aistudio.google.com/apikey",
    ),
    (
        "openrouter",
        "OpenRouter",
        "https://openrouter.ai/settings/keys",
    ),
    ("groq", "Groq", "https://console.groq.com/keys"),
    ("mistral", "Mistral", "https://console.mistral.ai/api-keys"),
    (
        "deepseek",
        "DeepSeek",
        "https://platform.deepseek.com/api_keys",
    ),
    (
        "fireworks",
        "Fireworks",
        "https://app.fireworks.ai/settings/users/api-keys",
    ),
    ("xai", "xAI (Grok)", "https://console.x.ai"),
];

/// Models offered for download: name, size and what to expect. All of them
/// can use tools, without which kx cannot read the project.
const DOWNLOADS: [(&str, &str); 2] = [
    (
        "qwen3:8b",
        "about 5 GB, for a computer with 16 GB of memory",
    ),
    (
        "qwen3-coder:30b",
        "about 19 GB, better at code, for 32 GB of memory or more",
    ),
];

/// Run the dialog and save the choice. `None` when the user left it.
pub fn run(data_dir: &Path) -> anyhow::Result<Option<Picked>> {
    say(&format!(
        "\n{}\nkx needs an AI model to work with. Choose one now; `kx setup` changes it later.",
        "Let's set up kx.".green().bold()
    ));
    loop {
        let url = ollama_host();
        let running = ollama_chat_models(&url);
        let ollama = match &running {
            Some(models) if !models.is_empty() => format!("ready, {} installed", count(models)),
            Some(_) => "running, no model yet".to_string(),
            None if on_path("ollama") => "installed, not running".to_string(),
            None => "not installed".to_string(),
        };
        let found: Vec<&str> = KEYED
            .iter()
            .filter(|(name, _, _)| key_is_set(name))
            .map(|(_, title, _)| *title)
            .collect();
        let keys = if found.is_empty() {
            "you create a key on their website".to_string()
        } else {
            format!("key found: {}", found.join(", "))
        };
        let claude = match (on_path("claude"), has_claude_login(data_dir)) {
            (true, true) => "ready",
            (true, false) => "installed, needs a login for kx",
            (false, _) => "not installed",
        };
        say(&format!(
            "\n  1) Ollama           runs on this computer, free and private  [{ollama}]\n  \
             2) An API key       Anthropic, OpenAI, Gemini and others     [{keys}]\n  \
             3) Claude Code CLI  uses your Claude subscription            [{claude}]\n"
        ));
        let step = match choose(3, "q to quit") {
            Pick::Number(1) => ollama_step(&url)?,
            Pick::Number(2) => key_step(),
            Pick::Number(_) => claude_step(data_dir),
            Pick::Back => Step::Quit,
            Pick::Quit => Step::Quit,
        };
        match step {
            Step::Back => continue,
            Step::Quit => {
                say(UNCHANGED);
                return Ok(None);
            }
            Step::Done(picked) => {
                save(&picked)?;
                return Ok(Some(picked));
            }
        }
    }
}

/// The Ollama part alone, for when Ollama is what kx found.
pub fn run_ollama() -> anyhow::Result<Option<Picked>> {
    match ollama_step(&ollama_host())? {
        Step::Done(picked) => {
            save(&picked)?;
            Ok(Some(picked))
        }
        Step::Back | Step::Quit => {
            say(UNCHANGED);
            Ok(None)
        }
    }
}

const UNCHANGED: &str = "\nNothing was changed. Run `kx setup` when you are ready.";

fn ollama_step(url: &str) -> anyhow::Result<Step> {
    loop {
        let Some(models) = ollama_chat_models(url) else {
            say(&if on_path("ollama") {
                "\nOllama is installed but not running. Open the Ollama app, or run this in \
                 another terminal:\n\n    ollama serve\n"
                    .to_string()
            } else {
                format!(
                    "\nOllama is not running at {url}. If you do not have it, install it from\n\n    \
                     https://ollama.com/download\n\nand open it.\n"
                )
            });
            match prompt("Press Enter when it is running (b to go back): ").as_deref() {
                None | Some("q") => return Ok(Step::Quit),
                Some("b") => return Ok(Step::Back),
                Some(_) => continue,
            }
        };
        if models.is_empty() {
            match download_step()? {
                Some(step) => return Ok(step),
                None => continue,
            }
        }
        let done = |m: &OllamaModel| {
            Step::Done(Picked {
                provider: "ollama".into(),
                model: Some(m.name.clone()),
                ready: true,
            })
        };
        if let [only] = models.as_slice() {
            if only.tools {
                return Ok(done(only));
            }
        }
        say("\nWhich model should kx use?\n");
        for (i, model) in models.iter().enumerate() {
            let note = if model.tools {
                ""
            } else {
                "  (cannot use tools: it answers, but cannot read or edit your files)"
            };
            say(&format!("  {}) {}{note}", i + 1, model.name));
        }
        say("");
        return Ok(match choose(models.len(), "b to go back") {
            Pick::Number(n) => done(&models[n - 1]),
            Pick::Back => Step::Back,
            Pick::Quit => Step::Quit,
        });
    }
}

/// Offer a first model. `None` when one may be there now.
fn download_step() -> anyhow::Result<Option<Step>> {
    say("\nOllama is running and has no model yet. kx can download one:\n");
    for (i, (name, about)) in DOWNLOADS.iter().enumerate() {
        say(&format!("  {}) {name:<16} {about}", i + 1));
    }
    say("");
    let name = match choose(DOWNLOADS.len(), "b to go back") {
        Pick::Number(n) => DOWNLOADS[n - 1].0,
        Pick::Back => return Ok(Some(Step::Back)),
        Pick::Quit => return Ok(Some(Step::Quit)),
    };
    if !on_path("ollama") {
        say(&format!(
            "\nRun this where Ollama is installed:\n\n    ollama pull {name}\n"
        ));
        return Ok(match prompt("Press Enter when it is done: ") {
            Some(_) => None,
            None => Some(Step::Quit),
        });
    }
    let status = std::process::Command::new("ollama")
        .args(["pull", name])
        .status()
        .context("could not run `ollama pull`")?;
    if !status.success() {
        say(&format!("\nThe download of {name} did not finish."));
    }
    Ok(None)
}

fn key_step() -> Step {
    say("\nWhose key do you want to use?\n");
    for (i, (name, title, _)) in KEYED.iter().enumerate() {
        let found = if key_is_set(name) {
            "  [key found]"
        } else {
            ""
        };
        say(&format!("  {}) {title}{found}", i + 1));
    }
    say("");
    let (name, title, url) = match choose(KEYED.len(), "b to go back") {
        Pick::Number(n) => KEYED[n - 1],
        Pick::Back => return Step::Back,
        Pick::Quit => return Step::Quit,
    };
    let ready = key_is_set(name);
    if !ready {
        let var = api_key_var(name);
        say(&format!(
            "\nkx reads the key from {var} and never stores it.\n\n  \
             1. Create a key for {title}: {url}\n  \
             2. {}\n  \
             3. Run `kx` again.",
            export_hint(var, "your-key")
        ));
    }
    Step::Done(Picked {
        provider: name.into(),
        model: None,
        ready,
    })
}

fn claude_step(data_dir: &Path) -> Step {
    if !on_path("claude") {
        say(
            "\nThe Claude Code CLI is not installed. Get it from\n\n    \
             https://claude.com/download\n\nand run `kx setup` again.",
        );
        return Step::Back;
    }
    let ready = has_claude_login(data_dir);
    if !ready {
        say(&format!(
            "\nkx runs the Claude CLI with a login of its own, apart from the one you use \
             in your terminal.\n\n  \
             1. Create a token:  claude setup-token\n  \
             2. {}\n  \
             3. Run `kx` again.",
            export_hint(CLAUDE_OAUTH_TOKEN_ENV, "the-token")
        ));
    }
    say("\nNote: the Claude CLI edits files on its own, without kx asking you first.");
    Step::Done(Picked {
        provider: "claude-code".into(),
        model: None,
        ready,
    })
}

/// How to set `var` for good in the user's shell.
fn export_hint(var: &str, value: &str) -> String {
    let shell = std::env::var("SHELL").unwrap_or_default();
    export_hint_for(&shell, var, value)
}

fn export_hint_for(shell: &str, var: &str, value: &str) -> String {
    let file = match shell.rsplit('/').next().unwrap_or_default() {
        "fish" => return format!("Run once: set -Ux {var} {value}"),
        "zsh" => "~/.zshrc",
        "bash" => "~/.bashrc",
        _ => "your shell's startup file",
    };
    format!("Add this line to {file} and open a new terminal:\n\n       export {var}={value}\n")
}

fn key_is_set(provider: &str) -> bool {
    std::env::var(api_key_var(provider)).is_ok_and(|v| !v.is_empty())
}

fn count(models: &[OllamaModel]) -> String {
    match models.len() {
        1 => "1 model".to_string(),
        n => format!("{n} models"),
    }
}

/// Write the choice to `~/.kx/config.toml`.
fn save(picked: &Picked) -> anyhow::Result<()> {
    let path = UserConfig::path();
    save_to(&path, picked)?;
    let model = picked
        .model
        .as_ref()
        .map_or_else(String::new, |m| format!(" with {m}"));
    say(&format!(
        "\n{} kx will use {}{model}. Saved in {}.",
        "OK".green().bold(),
        picked.provider,
        path.display()
    ));
    Ok(())
}

fn save_to(path: &Path, picked: &Picked) -> anyhow::Result<()> {
    let old = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(e) => return Err(e).with_context(|| format!("cannot read {}", path.display())),
    };
    let new = with_choice(&old, picked)?;
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).with_context(|| format!("cannot create {}", dir.display()))?;
    }
    std::fs::write(path, new).with_context(|| format!("cannot write {}", path.display()))
}

/// `text`, the content of the config file, with the provider and model of
/// `picked` and everything else as it was, comments included.
fn with_choice(text: &str, picked: &Picked) -> anyhow::Result<String> {
    let is_choice = |line: &&str| {
        line.split_once('=')
            .is_some_and(|(key, _)| matches!(key.trim(), "provider" | "model"))
    };
    let mut new = format!("provider = {}\n", quoted(&picked.provider));
    if let Some(model) = &picked.model {
        new.push_str(&format!("model = {}\n", quoted(model)));
    }
    for line in text.lines().filter(|line| !is_choice(line)) {
        new.push_str(line);
        new.push('\n');
    }
    // A file this cannot edit safely is left alone.
    let read: UserConfig = basic_toml::from_str(&new)
        .context("~/.kx/config.toml could not be updated; fix or move it, then try again")?;
    anyhow::ensure!(
        read.provider.as_ref() == Some(&picked.provider) && read.model == picked.model,
        "~/.kx/config.toml could not be updated; set `provider` and `model` in it by hand"
    );
    Ok(new)
}

fn quoted(text: &str) -> String {
    serde_json::Value::String(text.to_string()).to_string()
}

enum Pick {
    /// From 1 to the number of options.
    Number(usize),
    Back,
    Quit,
}

/// Ask for a number until one of the options, `b` or `q` comes back.
fn choose(options: usize, other: &str) -> Pick {
    loop {
        let Some(answer) = prompt(&format!("Type a number from 1 to {options} ({other}): ")) else {
            return Pick::Quit;
        };
        match answer.as_str() {
            "q" => return Pick::Quit,
            "b" => return Pick::Back,
            text => match text.parse() {
                Ok(n) if (1..=options).contains(&n) => return Pick::Number(n),
                _ => {}
            },
        }
    }
}

/// Ask on stderr, so that stdout holds only the answer of a one-shot run.
/// `None` when the terminal is closed.
fn prompt(question: &str) -> Option<String> {
    let mut err = std::io::stderr().lock();
    let _ = write!(err, "{question}");
    let _ = err.flush();
    let mut line = String::new();
    match std::io::stdin().lock().read_line(&mut line) {
        Ok(n) if n > 0 => Some(line.trim().to_lowercase()),
        _ => None,
    }
}

fn say(text: &str) {
    eprintln!("{text}");
}

#[cfg(test)]
mod tests {
    use super::*;

    fn picked(provider: &str, model: Option<&str>) -> Picked {
        Picked {
            provider: provider.into(),
            model: model.map(Into::into),
            ready: true,
        }
    }

    #[test]
    fn the_rest_of_the_config_survives_a_new_choice() {
        let old = "# mine\nprovider = \"openai\"\nmodel=\"gpt-6-luna\"\nread_paths = [\n  \"~/notes\",\n]\nchanges = \"ask\"\n";
        let new = with_choice(old, &picked("ollama", Some("qwen3:8b"))).unwrap();
        assert_eq!(
            new,
            "provider = \"ollama\"\nmodel = \"qwen3:8b\"\n# mine\nread_paths = [\n  \"~/notes\",\n]\nchanges = \"ask\"\n"
        );
        // A provider without a model drops the model of the one before.
        let new = with_choice(&new, &picked("anthropic", None)).unwrap();
        assert!(!new.contains("model"), "{new}");
    }

    #[test]
    fn a_config_that_does_not_parse_is_not_replaced() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("kx/config.toml");
        save_to(&path, &picked("ollama", None)).unwrap();
        std::fs::write(&path, "read_paths = [").unwrap();
        assert!(save_to(&path, &picked("openai", None)).is_err());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "read_paths = [");
    }

    #[test]
    fn every_provider_with_a_key_is_offered() {
        let offered: Vec<&str> = KEYED.iter().map(|(name, _, _)| *name).collect();
        for spec in crate::runtime_glue::PROVIDERS {
            assert_eq!(
                spec.api_key_env.is_some(),
                offered.contains(&spec.name),
                "{}",
                spec.name
            );
        }
    }

    #[test]
    fn the_export_line_fits_the_shell() {
        let hint = |shell| export_hint_for(shell, "X_API_KEY", "your-key");
        assert!(hint("/bin/zsh").contains("~/.zshrc"));
        assert!(hint("/usr/bin/bash").contains("export X_API_KEY=your-key"));
        assert!(hint("/opt/homebrew/bin/fish").contains("set -Ux X_API_KEY your-key"));
        assert!(hint("").contains("startup file"));
    }
}
