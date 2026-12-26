use std::io::Read as _;
use std::path::Path;

use colored::Colorize;

use crate::approval::{is_hidden, printable};
use crate::project_trust::{has_terminal, read_answer};

use super::audit::{log_event, AuditEvent};
use super::manifest::{
    compute_sha256, skill_dir, skill_file_path, verify_skill, SkillsManifest, VerifyResult,
};
use super::parser::{parse_skill_md, parse_source, validate_skill_name, validate_skill_size};
use super::permissions::PermissionPolicy;
use super::prompt::format_permissions;
use super::types::{InstalledSkill, Permission, SkillSource, TrustLevel};

pub async fn list_skills(data_dir: &Path) {
    let manifest = SkillsManifest::load(data_dir);
    let skills = manifest.list();

    if skills.is_empty() {
        println!("{}", "  No skills installed.\n".dimmed());
        println!(
            "  Install a skill: {} <owner/repo>\n",
            "kx skills add".cyan()
        );
        return;
    }

    let count = skills.len();
    println!("\n  {}\n", "Active skills".bold());

    for skill in skills {
        let trust_badge = match skill.trust {
            TrustLevel::Sandboxed => "sandboxed".yellow(),
            TrustLevel::Standard => "standard".blue(),
            TrustLevel::Trusted => "trusted".green(),
        };

        println!("  {} [{}]", skill.name.bold(), trust_badge);
        println!("    {} {}", "Source:".dimmed(), skill.source);
        println!(
            "    {} {}",
            "Granted:".dimmed(),
            skill
                .granted_permissions
                .iter()
                .map(|p| p.to_string())
                .collect::<Vec<_>>()
                .join(", ")
        );

        let denied = skill.trust.denied();
        if !denied.is_empty() {
            println!("    {} {}", "Denied:".dimmed(), format_permissions(&denied));
        }
        println!();
    }

    println!(
        "  ({count} skill{} active)\n",
        if count == 1 { "" } else { "s" }
    );
}

/// Resolve the source's ref to a full commit SHA for the install record.
///
/// A pinned full SHA is its own resolution (no network). Tags, branches,
/// and the unpinned default branch resolve through the GitHub commits API.
/// Resolution failure degrades to `None` with a warning: the content
/// sha256 still pins the installed bytes; only the ref-to-commit audit
/// trail is lost.
async fn resolve_commit_sha(skill_source: &SkillSource) -> Option<String> {
    if skill_source.ref_is_full_sha() {
        return skill_source.git_ref.as_deref().map(str::to_lowercase);
    }
    let url = format!(
        "https://api.github.com/repos/{}/{}/commits/{}",
        skill_source.owner,
        skill_source.repo,
        skill_source.git_ref.as_deref().unwrap_or("main")
    );
    let result = tokio::task::spawn_blocking(move || -> Result<String, String> {
        let agent = ureq::AgentBuilder::new()
            .timeout_connect(std::time::Duration::from_secs(5))
            .timeout_read(std::time::Duration::from_secs(10))
            .timeout_write(std::time::Duration::from_secs(5))
            .build();
        let response = agent
            .get(&url)
            // This media type returns the bare commit SHA as text.
            .set("Accept", "application/vnd.github.sha")
            .set("User-Agent", "kx-skills")
            .call()
            .map_err(|e| e.to_string())?;
        let mut sha = String::new();
        response
            .into_reader()
            .take(64)
            .read_to_string(&mut sha)
            .map_err(|e| e.to_string())?;
        let sha = sha.trim().to_lowercase();
        if sha.len() == 40 && sha.bytes().all(|b| b.is_ascii_hexdigit()) {
            Ok(sha)
        } else {
            Err(format!("unexpected commit API response shape: {sha:.40}"))
        }
    })
    .await;

    match result {
        Ok(Ok(sha)) => Some(sha),
        Ok(Err(e)) => {
            eprintln!(
                "  {} could not resolve ref to a commit SHA ({e});                  recording content hash only",
                "warning:".yellow()
            );
            None
        }
        Err(e) => {
            eprintln!(
                "  {} commit resolution task failed ({e}); recording content hash only",
                "warning:".yellow()
            );
            None
        }
    }
}

/// Show the whole text of a skill before it is installed: the model will
/// follow it, and the end of a long file is where something would hide.
fn show_for_review(source: &SkillSource, commit: Option<&str>, text: &str) {
    println!("\n  {}\n", "The agent will read this text:".bold());
    for line in printable(text).lines() {
        println!("  | {line}");
    }
    println!();
    // A byte order mark at the start is common and harmless.
    let hidden = text.chars().skip(1).filter(|c| is_hidden(*c)).count();
    if hidden > 0 {
        println!(
            "  {} it has {hidden} hidden characters, shown as \u{fffd}. They can carry words that \
             only the model reads.",
            "warning:".yellow().bold()
        );
    }
    if !source.ref_is_full_sha() {
        println!(
            "  {} not pinned to a commit, so another install can bring another text. Pinned: {}@{}",
            "note:".yellow(),
            source.display_source(),
            commit.unwrap_or("<commit-sha>")
        );
    }
}

pub async fn add_skill(
    data_dir: &Path,
    source: &str,
    trust_str: &str,
    policy: &PermissionPolicy,
    force: bool,
    yes: bool,
) -> Result<(), String> {
    let trust: TrustLevel = trust_str.parse()?;

    let skill_source = parse_source(source).map_err(|e| e.to_string())?;
    let url = skill_source.raw_url();

    println!("  {} {}", "Fetching:".dimmed(), url);

    // ureq's AgentBuilder::timeout sets the *connect* timeout in 2.x. A
    // hostile/slow server that completes the handshake but stalls the body
    // would otherwise block this thread indefinitely. timeout_read covers
    // the body. spawn_blocking moves the whole synchronous fetch off the
    // tokio worker so it can't stall other tasks even on a slow link.
    let url_owned = url.clone();
    let body = tokio::task::spawn_blocking(move || -> Result<Vec<u8>, String> {
        let agent = ureq::AgentBuilder::new()
            .timeout_connect(std::time::Duration::from_secs(5))
            .timeout_read(std::time::Duration::from_secs(15))
            .timeout_write(std::time::Duration::from_secs(5))
            .build();
        let response = agent.get(&url_owned).call().map_err(|e| {
            let msg = e.to_string();
            if msg.contains("timed out") || msg.contains("timeout") {
                "failed to fetch skill: request timed out. Check your connection or try again."
                    .to_string()
            } else {
                format!("failed to fetch skill: {e}")
            }
        })?;

        if response.status() != 200 {
            return Err(format!(
                "failed to fetch skill: HTTP {} - {}",
                response.status(),
                url_owned
            ));
        }

        let mut body = Vec::new();
        response
            .into_reader()
            .take(super::types::MAX_SKILL_SIZE + 1)
            .read_to_end(&mut body)
            .map_err(|e| format!("failed to read response: {e}"))?;
        Ok(body)
    })
    .await
    .map_err(|e| format!("skill fetch task panicked: {e}"))??;

    validate_skill_size(body.len() as u64).map_err(|e| e.to_string())?;

    let content_str =
        String::from_utf8(body.clone()).map_err(|_| "skill file is not valid UTF-8".to_string())?;

    let skill_manifest = parse_skill_md(&content_str).map_err(|e| e.to_string())?;

    // A skill can make the runtime start MCP servers and toolbox commands.
    // That is code execution on this machine, so it needs the explicit
    // `--trust trusted`, and the user sees the command lines either way.
    let commands = super::guard::commands_declared_by(&body)?;
    if !commands.is_empty() {
        if trust != TrustLevel::Trusted {
            return Err(format!(
                "skill '{}' declares commands that kx would run on this machine:\n    {}\n\
                 Skills at trust level '{trust}' may not do that. If you have read what it \
                 runs and want it, install with `--trust trusted`.",
                skill_manifest.name,
                commands.join("\n    ")
            ));
        }
        println!("  {}", "This skill runs commands on this machine:".yellow());
        for command in &commands {
            println!("    {command}");
        }
    }

    if policy.is_blocked(&skill_manifest.name) {
        return Err(format!(
            "skill '{}' is blocked by project config",
            skill_manifest.name
        ));
    }

    let granted = Permission::for_trust_level(trust);
    let denied = trust.denied();

    println!("\n  {} {}", "Skill:".dimmed(), skill_manifest.name.bold());
    println!("  {} {}", "Source:".dimmed(), skill_source.display_source());
    println!(
        "  {} {}",
        "Description:".dimmed(),
        skill_manifest.description
    );
    println!("  {} {trust}", "Trust level:".dimmed());
    println!("  {} {}", "Granted:".dimmed(), format_permissions(&granted));
    if !denied.is_empty() {
        println!("  {} {}", "Denied:".dimmed(), format_permissions(&denied));
    }

    // Refuse to silently shadow an existing skill from a different source.
    // Without this guard, `kx skills add hostile/repo` whose SKILL.md
    // declared `name = "senior-developer"` would replace the trusted
    // builtin's manifest entry (and overwrite its SHA-256), so a later
    // verify would report OK against the attacker's content.
    let new_source = skill_source.display_source();
    let mut manifest = SkillsManifest::load(data_dir);
    if let Some(existing) = manifest.find(&skill_manifest.name) {
        if existing.source != new_source && !force {
            return Err(format!(
                "skill '{}' is already installed from a different source ({}). \
                 Pass --force to replace it.",
                skill_manifest.name, existing.source
            ));
        }
    }

    let resolved_commit = resolve_commit_sha(&skill_source).await;
    if let Some(ref sha) = resolved_commit {
        println!("  {} {}", "Commit:".dimmed(), sha);
    }
    show_for_review(&skill_source, resolved_commit.as_deref(), &content_str);
    if !yes {
        if !has_terminal() {
            return Err(
                "not installed: there is no terminal to ask on. Read the text above, then pass \
                 `--yes`, best with a source pinned to a commit."
                    .to_string(),
            );
        }
        let question = format!(
            "Install '{}' at trust level {trust}? [y]es, [N]o: ",
            skill_manifest.name
        );
        if !matches!(read_answer(&question).as_str(), "y" | "yes") {
            return Err("not installed".to_string());
        }
    }

    let skill_path = skill_dir(data_dir).join(&skill_manifest.name);
    std::fs::create_dir_all(&skill_path)
        .map_err(|e| format!("failed to create skill directory: {e}"))?;

    let file_path = skill_path.join("SKILL.md");
    std::fs::write(&file_path, &body).map_err(|e| format!("failed to write skill file: {e}"))?;

    let sha256 = compute_sha256(&body);

    let installed = InstalledSkill {
        name: skill_manifest.name.clone(),
        source: new_source,
        sha256,
        size_bytes: body.len() as u64,
        installed_at: current_timestamp(),
        trust,
        granted_permissions: granted,
        denied_permissions: denied,
        requested_ref: skill_source.git_ref.clone(),
        resolved_commit,
    };

    log_event(
        data_dir,
        &AuditEvent::Installed {
            name: &installed.name,
            source: &installed.source,
            sha256: &installed.sha256,
            trust: &installed.trust,
        },
    );

    manifest.add(installed);
    manifest
        .save(data_dir)
        .map_err(|e| format!("failed to save manifest: {e}"))?;

    println!(
        "\n  {} {} installed successfully.\n",
        "OK".green().bold(),
        skill_manifest.name.bold()
    );

    Ok(())
}

/// Set the trust level of a skill that is already on disk: one installed
/// earlier, or one the user wrote or copied in by hand.
pub fn trust_skill(data_dir: &Path, name: &str, level: &str) -> Result<(), String> {
    let trust: TrustLevel = level.parse()?;
    let path = skill_file_path(data_dir, name).ok_or_else(|| format!("invalid name: {name}"))?;
    let body = std::fs::read(&path).map_err(|_| format!("skill not found: {name}"))?;
    let sha256 = compute_sha256(&body);
    let mut manifest = SkillsManifest::load(data_dir);

    let mut skill = match manifest.find(name) {
        Some(entry) if entry.sha256 != sha256 => {
            return Err(format!(
                "the SKILL.md of '{name}' changed after install. Check {} and reinstall it, \
                 or remove it with `kx skills remove {name}`.",
                path.display()
            ));
        }
        Some(entry) => entry.clone(),
        None => {
            let text = String::from_utf8(body.clone())
                .map_err(|_| "skill file is not valid UTF-8".to_string())?;
            let declared = parse_skill_md(&text).map_err(|e| e.to_string())?.name;
            if declared != name {
                return Err(format!(
                    "the skill in '{name}' calls itself '{declared}'; the two must match"
                ));
            }
            InstalledSkill {
                name: name.to_string(),
                source: "local".to_string(),
                sha256,
                size_bytes: body.len() as u64,
                installed_at: current_timestamp(),
                trust,
                granted_permissions: Default::default(),
                denied_permissions: Default::default(),
                requested_ref: None,
                resolved_commit: None,
            }
        }
    };
    let commands = super::guard::commands_declared_by(&body)?;
    if !commands.is_empty() {
        println!("  {}", "This skill runs commands on this machine:".yellow());
        for command in &commands {
            println!("    {command}");
        }
    }
    skill.trust = trust;
    skill.granted_permissions = Permission::for_trust_level(trust);
    skill.denied_permissions = trust.denied();
    log_event(
        data_dir,
        &AuditEvent::Installed {
            name: &skill.name,
            source: &skill.source,
            sha256: &skill.sha256,
            trust: &skill.trust,
        },
    );
    manifest.add(skill);
    manifest
        .save(data_dir)
        .map_err(|e| format!("failed to save manifest: {e}"))?;
    println!("  {} {name} is now {trust}.", "OK".green().bold());
    Ok(())
}

pub async fn remove_skill(data_dir: &Path, name: &str) -> Result<(), String> {
    let mut manifest = SkillsManifest::load(data_dir);

    if manifest.find(name).is_none() {
        return Err(format!("skill not found: {name}"));
    }

    let skill_path = skill_dir(data_dir).join(name);
    if skill_path.exists() {
        std::fs::remove_dir_all(&skill_path)
            .map_err(|e| format!("failed to remove skill directory: {e}"))?;
    }

    manifest.remove(name);
    manifest
        .save(data_dir)
        .map_err(|e| format!("failed to save manifest: {e}"))?;

    println!("\n  {} {} removed.\n", "OK".green().bold(), name.bold());

    log_event(data_dir, &AuditEvent::Removed { name });

    Ok(())
}

pub async fn verify_skills(data_dir: &Path) {
    // Verify is the integrity-check entry point; if the manifest itself is
    // corrupted, refuse rather than reporting "no skills installed".
    let manifest = match SkillsManifest::load_strict(data_dir) {
        Ok(m) => m,
        Err(e) => {
            eprintln!("{} {e}", "error:".red().bold());
            eprintln!("  skills.toml is the integrity root; cannot proceed with verify.");
            return;
        }
    };
    let skills = manifest.list();

    if skills.is_empty() {
        println!("{}", "  No skills installed.\n".dimmed());
        return;
    }

    println!("\n  {}\n", "Verifying skills".bold());

    let mut ok_count = 0;
    let mut warn_count = 0;

    for skill in skills {
        match verify_skill(data_dir, skill) {
            VerifyResult::Ok => {
                println!("  {} {} (SHA256 OK)", "OK".green(), skill.name);
                log_event(
                    data_dir,
                    &AuditEvent::Verified {
                        name: &skill.name,
                        result: "ok",
                    },
                );
                ok_count += 1;
            }
            VerifyResult::Modified { expected, actual } => {
                let exp_short = truncate_hash(&expected);
                let act_short = truncate_hash(&actual);
                println!(
                    "  {} {} (modified!)",
                    "FAIL".red().bold(),
                    skill.name.bold()
                );
                println!("    {} {exp_short}", "Expected:".dimmed());
                println!("    {} {act_short}", "Actual:".dimmed());
                log_event(
                    data_dir,
                    &AuditEvent::Verified {
                        name: &skill.name,
                        result: "modified",
                    },
                );
                warn_count += 1;
            }
            VerifyResult::Missing => {
                println!(
                    "  {} {} (file missing!)",
                    "FAIL".red().bold(),
                    skill.name.bold()
                );
                log_event(
                    data_dir,
                    &AuditEvent::Verified {
                        name: &skill.name,
                        result: "missing",
                    },
                );
                warn_count += 1;
            }
        }
    }

    println!();

    if warn_count == 0 {
        println!(
            "  {} All {ok_count} skill(s) verified.\n",
            "OK".green().bold()
        );
    } else {
        println!(
            "  {} {warn_count} skill(s) have issues.\n",
            "WARN".yellow().bold()
        );
    }
}

pub fn lint_skill_dir(path: &std::path::Path) -> bool {
    let skill_path = path.join("SKILL.md");

    let content = match std::fs::read_to_string(&skill_path) {
        Ok(c) => c,
        Err(_) => {
            println!(
                "{} SKILL.md not found in {}",
                "ERROR".red().bold(),
                path.display()
            );
            return false;
        }
    };

    let (frontmatter, body) = match skill_frontmatter_and_body(&content) {
        Some(pair) => pair,
        None => {
            println!(
                "{} missing or malformed frontmatter (expected --- delimiters)",
                "ERROR".red().bold()
            );
            return false;
        }
    };

    let name = extract_fm_value(frontmatter, "name").unwrap_or_default();
    let mut errors: Vec<String> = Vec::new();
    let mut warnings: Vec<String> = Vec::new();

    // Required fields
    if extract_fm_value(frontmatter, "name").is_none() {
        errors.push("missing required field: name".to_string());
    }
    if extract_fm_value(frontmatter, "description").is_none() {
        errors.push("missing required field: description".to_string());
    }

    // Recommended fields
    if extract_fm_value(frontmatter, "version").is_none() {
        warnings.push("missing recommended field: version".to_string());
    }
    if extract_fm_value(frontmatter, "author").is_none() {
        warnings.push("missing recommended field: author".to_string());
    }

    // Name validation (only if present)
    if !name.is_empty() {
        if let Err(e) = validate_skill_name(&name) {
            errors.push(format!("invalid name: {e}"));
        }
        if name.contains("--") {
            errors.push(format!(
                "invalid name '{name}': consecutive hyphens not allowed"
            ));
        }
    }

    // Required section
    if !has_section(body, &["Workflow"]) {
        errors.push("missing required section: ## Workflow".to_string());
    }

    // Recommended sections
    if !has_section(body, &["Examples"]) {
        warnings.push("missing recommended section: ## Examples".to_string());
    }
    if !has_section(body, &["Output Format"]) {
        warnings.push("missing recommended section: ## Output Format".to_string());
    }

    // Anti-pattern detection
    let body_lower = body.to_lowercase();
    for pattern in &["ask the user", "ask for clarification", "prompt the user"] {
        let count = body_lower.matches(pattern).count();
        if count > 0 {
            warnings.push(format!("anti-pattern ({count}x): \"{pattern}\""));
        }
    }

    let display_name = if name.is_empty() { "unknown" } else { &name };
    print_lint_results(display_name, &errors, &warnings);

    errors.is_empty()
}

fn skill_frontmatter_and_body(content: &str) -> Option<(&str, &str)> {
    let trimmed = content.trim_start();
    let rest = trimmed.strip_prefix("---")?;
    let closing_idx = rest.find("\n---")?;
    let fm = &rest[..closing_idx];
    let after = &rest[closing_idx + 4..]; // skip "\n---"
    let body = after.strip_prefix('\n').unwrap_or(after);
    Some((fm, body))
}

fn extract_fm_value(frontmatter: &str, key: &str) -> Option<String> {
    let yaml_prefix = format!("{key}:");
    let toml_prefix = format!("{key} =");
    for line in frontmatter.lines() {
        let trimmed = line.trim();
        if let Some(rest) = trimmed.strip_prefix(yaml_prefix.as_str()) {
            let val = rest.trim().trim_matches('"').trim_matches('\'').to_string();
            if !val.is_empty() {
                return Some(val);
            }
        } else if let Some(rest) = trimmed.strip_prefix(toml_prefix.as_str()) {
            let val = rest.trim().trim_matches('"').trim_matches('\'').to_string();
            if !val.is_empty() {
                return Some(val);
            }
        }
    }
    None
}

fn has_section(body: &str, keywords: &[&str]) -> bool {
    body.lines().any(|line| {
        let trimmed = line.trim();
        trimmed.starts_with("##") && keywords.iter().any(|kw| trimmed.contains(kw))
    })
}

fn print_lint_results(name: &str, errors: &[String], warnings: &[String]) {
    println!("\n  {} {}\n", "Linting skill:".dimmed(), name.bold());

    for err in errors {
        println!("  {} {}", "ERROR".red().bold(), err);
    }
    for warn in warnings {
        println!("  {} {}", "WARN".yellow().bold(), warn);
    }

    if errors.is_empty() && warnings.is_empty() {
        println!("  {} No issues found.", "OK".green().bold());
    } else if errors.is_empty() {
        println!(
            "\n  {} {} warning(s), 0 errors.",
            "OK".green().bold(),
            warnings.len()
        );
    } else {
        println!(
            "\n  {} {} error(s), {} warning(s).",
            "FAIL".red().bold(),
            errors.len(),
            warnings.len()
        );
    }
    println!();
}

fn truncate_hash(hash: &str) -> &str {
    if hash.len() >= 16 {
        &hash[..16]
    } else {
        hash
    }
}

fn current_timestamp() -> String {
    crate::utils::iso_timestamp()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn trust_can_be_changed_for_installed_and_local_skills_only_while_unchanged() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("skills/mine/SKILL.md");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let text = "---\nname: mine\ndescription: Notes.\n---\n\nBody.\n";
        std::fs::write(&path, text).unwrap();
        let trust = || {
            SkillsManifest::load(dir.path())
                .find("mine")
                .map(|s| s.trust)
        };

        assert_eq!(trust(), None);
        trust_skill(dir.path(), "mine", "standard").unwrap();
        assert_eq!(trust(), Some(TrustLevel::Standard));
        trust_skill(dir.path(), "mine", "trusted").unwrap();
        assert_eq!(trust(), Some(TrustLevel::Trusted));

        std::fs::write(&path, format!("{text}More.\n")).unwrap();
        let err = trust_skill(dir.path(), "mine", "sandboxed").unwrap_err();
        assert!(err.contains("changed after install"), "{err}");
        assert!(trust_skill(dir.path(), "mine", "full").is_err());
        assert!(trust_skill(dir.path(), "absent", "standard").is_err());
        assert!(trust_skill(dir.path(), "../mine", "standard").is_err());
    }
}
