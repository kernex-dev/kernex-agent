use std::path::Path;

use crate::skills::manifest::{skill_file_path, SkillsManifest};
use crate::skills::parser::parse_skill_md;

/// Build the serve-mode system prompt for a job in the project at `data_dir`.
pub fn build_serve_system_prompt(
    skill_names: &[String],
    data_dir: &Path,
    mode: Option<&str>,
) -> String {
    build_serve_system_prompt_from(skill_names, data_dir, &crate::runtime_glue::kx_root(), mode)
}

/// Build a serve-mode system prompt from a base instruction block + Level 1 skill metadata.
///
/// Level 1 means only name, description, domain, and trust level are injected (30-100 tokens
/// per skill). The full SKILL.md body never enters context at this level.
///
/// If `skill_names` is empty the base prompt is returned as-is.
/// Skills that are not installed or fail to parse are skipped with a warning log.
///
/// A skill installed in the project (`data_dir`) wins. Without one, the copy
/// every project shares is used: `<shared>/skills/<name>/SKILL.md`, where
/// `shared` is kx's root directory and the container image puts its default
/// skills. A shared skill has no manifest entry, hash or trust level, so its
/// line is tagged `shared` where an installed skill shows its trust level.
/// Only the metadata line reaches the prompt either way.
pub fn build_serve_system_prompt_from(
    skill_names: &[String],
    data_dir: &Path,
    shared: &Path,
    mode: Option<&str>,
) -> String {
    let base = match mode {
        Some("evaluate") | Some("review") => {
            "You are an evaluation agent running in headless server mode. \
             Analyze the provided input and return a structured assessment. \
             Be objective, cite specific evidence for every claim, and never \
             assert facts you cannot verify from the provided context."
        }
        _ => {
            "You are a task agent running in headless server mode. \
             Complete the requested task and return your output. \
             Only assert facts you can verify from the provided context."
        }
    };

    if skill_names.is_empty() {
        return base.to_string();
    }

    let manifest = SkillsManifest::load(data_dir);
    let mut skill_lines: Vec<String> = Vec::new();

    for name in skill_names {
        // `skill_file_path` refuses a name that is not a single safe path
        // component, for the manifest's stored name and the requested one alike.
        let (path, tag) = if let Some(installed) = manifest.find(name) {
            let Some(path) = skill_file_path(data_dir, &installed.name) else {
                tracing::warn!(
                    skill = %name,
                    stored_name = %installed.name,
                    "manifest entry has invalid name (path traversal attempt?), skipping"
                );
                continue;
            };
            (path, installed.trust.to_string())
        } else {
            let found = skill_file_path(shared, name).filter(|path| path.is_file());
            let Some(path) = found else {
                tracing::warn!(skill = %name, "requested skill not installed, skipping");
                continue;
            };
            (path, "shared".to_string())
        };
        let raw = match std::fs::read_to_string(&path) {
            Ok(r) => r,
            Err(e) => {
                tracing::warn!(skill = %name, error = %e, "failed to read skill file, skipping");
                continue;
            }
        };

        let parsed = match parse_skill_md(&raw) {
            Ok(p) => p,
            Err(e) => {
                tracing::warn!(skill = %name, error = %e, "failed to parse skill, skipping");
                continue;
            }
        };

        let domain_tag = parsed.domain.map(|d| format!(" [{d}]")).unwrap_or_default();
        let trigger_tag = if parsed.triggers.is_empty() {
            String::new()
        } else {
            format!(" triggers: {}", parsed.triggers.join(", "))
        };

        let tool_tag = if parsed.toolbox.is_empty() {
            String::new()
        } else {
            let names = parsed
                .toolbox
                .iter()
                .map(|t| t.name.as_str())
                .collect::<Vec<_>>()
                .join(", ");
            format!(" tools: [{names}]")
        };

        skill_lines.push(format!(
            "- **{}**{} [{}]: {}{}{}",
            parsed.name, domain_tag, tag, parsed.description, trigger_tag, tool_tag
        ));
    }

    if skill_lines.is_empty() {
        return base.to_string();
    }

    let mut prompt = base.to_string();
    prompt.push_str("\n\n## Active Skills\n");
    for line in &skill_lines {
        prompt.push('\n');
        prompt.push_str(line);
    }
    prompt
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_skills_returns_base_prompt() {
        let dir = tempfile::tempdir().unwrap();
        let tmp = dir.path();

        let prompt = build_serve_system_prompt_from(&[], tmp, tmp, None);
        assert!(prompt.contains("task agent"));
        assert!(!prompt.contains("Active Skills"));
    }

    #[test]
    fn evaluate_mode_changes_base_prompt() {
        let dir = tempfile::tempdir().unwrap();
        let tmp = dir.path();

        let prompt = build_serve_system_prompt_from(&[], tmp, tmp, Some("evaluate"));
        assert!(prompt.contains("evaluation agent"));
        assert!(!prompt.contains("task agent"));
    }

    #[test]
    fn review_mode_is_evaluation_variant() {
        let dir = tempfile::tempdir().unwrap();
        let tmp = dir.path();

        let prompt = build_serve_system_prompt_from(&[], tmp, tmp, Some("review"));
        assert!(prompt.contains("evaluation agent"));
    }

    #[test]
    fn unknown_skill_is_skipped() {
        let dir = tempfile::tempdir().unwrap();
        let tmp = dir.path();

        let skill_names = vec!["nonexistent-skill".to_string()];
        let prompt = build_serve_system_prompt_from(&skill_names, tmp, tmp, None);
        // Should return base prompt without Active Skills block (skill was skipped)
        assert!(!prompt.contains("Active Skills"));
        assert!(prompt.contains("task agent"));
    }

    fn write_shared_skill(shared: &Path, name: &str) {
        let dir = shared.join("skills").join(name);
        std::fs::create_dir_all(&dir).unwrap();
        let body = format!("---\nname: {name}\ndescription: Shared test skill.\n---\n\n# Body\n");
        std::fs::write(dir.join("SKILL.md"), body).unwrap();
    }

    #[test]
    fn shared_skill_is_used_when_the_project_has_none() {
        let project = tempfile::tempdir().unwrap();
        let shared = tempfile::tempdir().unwrap();
        write_shared_skill(shared.path(), "shared-skill");

        let names = vec!["shared-skill".to_string()];
        let prompt = build_serve_system_prompt_from(&names, project.path(), shared.path(), None);
        assert!(prompt.contains("- **shared-skill** [shared]: Shared test skill."));
    }

    #[test]
    fn shared_lookup_refuses_a_name_that_leaves_the_skills_directory() {
        let project = tempfile::tempdir().unwrap();
        let shared = tempfile::tempdir().unwrap();
        write_shared_skill(shared.path(), "real");
        // `skills/x/../real/SKILL.md` exists on disk; the name must still be refused.
        std::fs::create_dir_all(shared.path().join("skills").join("x")).unwrap();

        let names = vec!["x/../real".to_string(), "../skills/real".to_string()];
        let prompt = build_serve_system_prompt_from(&names, project.path(), shared.path(), None);
        assert!(!prompt.contains("Active Skills"));
    }
}
