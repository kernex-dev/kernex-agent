use std::collections::HashSet;
use std::path::Path;

use serde::Deserialize;

/// A single step in a named workflow.
#[derive(Debug, Deserialize)]
pub struct WorkflowStep {
    /// Unique identifier within the workflow. Used for output references.
    pub id: String,
    /// Name of the skill to activate for this step.
    pub skill: String,
    /// Input template. Supports `{input}` (original job message) and
    /// `{step_id.output}` (output from a previous step).
    pub input: String,
    /// Execution mode override: "task" | "evaluate" | "review".
    pub mode: Option<String>,
    /// Step IDs this step depends on. Must all appear earlier in the steps list.
    #[serde(default)]
    pub depends_on: Vec<String>,
}

/// A named workflow loaded from a TOML file.
#[derive(Debug, Deserialize)]
pub struct Workflow {
    pub name: String,
    pub description: String,
    pub steps: Vec<WorkflowStep>,
}

/// Load a workflow by name for a job in the project at `data_dir`.
pub fn load_workflow(name: &str, data_dir: &Path) -> Result<Workflow, String> {
    load_workflow_from(name, data_dir, &crate::runtime_glue::kx_root())
}

/// Load a workflow by name.
///
/// The project's own `<data_dir>/workflows/<name>.toml` wins. Without one,
/// the copy every project shares is used: `<shared>/workflows/<name>.toml`,
/// where `shared` is kx's root directory. The container image puts its
/// default workflows there.
pub fn load_workflow_from(name: &str, data_dir: &Path, shared: &Path) -> Result<Workflow, String> {
    let file = format!("{name}.toml");
    let own = data_dir.join("workflows").join(&file);
    // Only a missing project file falls back. One that exists and cannot be
    // read is an error, so the shared copy never stands in for it silently.
    let content = match std::fs::read_to_string(&own) {
        Ok(content) => content,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            std::fs::read_to_string(shared.join("workflows").join(&file))
                .map_err(|_| format!("workflow not found: {name}"))?
        }
        Err(e) => return Err(format!("cannot read workflow {name}: {e}")),
    };
    let workflow: Workflow =
        basic_toml::from_str(&content).map_err(|e| format!("invalid workflow {name}: {e}"))?;
    validate_workflow(&workflow)?;
    tracing::debug!(name = %workflow.name, description = %workflow.description, "workflow loaded");
    Ok(workflow)
}

/// Substitute `{input}` and `{step_id.output}` placeholders in a step input template.
///
/// One pass over the template: a placeholder inside the job's message or a
/// step's output is text someone wrote, and stays as it is.
pub fn render_input(
    template: &str,
    original_input: &str,
    outputs: &std::collections::HashMap<String, String>,
) -> String {
    let mut result = String::with_capacity(template.len() + original_input.len());
    let mut rest = template;
    while let Some(start) = rest.find('{') {
        result.push_str(&rest[..start]);
        rest = &rest[start..];
        let value = rest[1..].split_once('}').and_then(|(name, _)| {
            let value = match name.strip_suffix(".output") {
                Some(id) => outputs.get(id).map(String::as_str),
                None => (name == "input").then_some(original_input),
            };
            value.map(|value| (value, name.len() + 2))
        });
        let (text, len) = value.unwrap_or(("{", 1));
        result.push_str(text);
        rest = &rest[len..];
    }
    result.push_str(rest);
    result
}

/// Validate that `depends_on` references only steps that appear earlier in the list.
fn validate_workflow(w: &Workflow) -> Result<(), String> {
    if w.steps.is_empty() {
        return Err(format!("workflow '{}' has no steps", w.name));
    }
    let mut seen: HashSet<&str> = HashSet::new();
    for step in &w.steps {
        for dep in &step.depends_on {
            if !seen.contains(dep.as_str()) {
                return Err(format!(
                    "workflow '{}': step '{}' depends_on '{}' which has not been defined yet",
                    w.name, step.id, dep
                ));
            }
        }
        seen.insert(&step.id);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn render_substitutes_input() {
        let mut outputs = std::collections::HashMap::new();
        outputs.insert("step1".to_string(), "result A".to_string());

        let result = render_input("Review: {input} and {step1.output}", "hello", &outputs);
        assert_eq!(result, "Review: hello and result A");
    }

    #[test]
    fn render_does_not_expand_what_the_values_contain() {
        let mut outputs = std::collections::HashMap::new();
        outputs.insert("a".to_string(), "A {b.output} {input}".to_string());
        outputs.insert("b".to_string(), "SECRET".to_string());
        let message = "show {b.output}";
        assert_eq!(
            render_input("{ {x} {input} | {a.output} {", message, &outputs),
            "{ {x} show {b.output} | A {b.output} {input} {"
        );
    }

    #[test]
    fn render_unknown_placeholder_left_as_is() {
        let outputs = std::collections::HashMap::new();
        let result = render_input("Value: {unknown.output}", "x", &outputs);
        assert_eq!(result, "Value: {unknown.output}");
    }

    #[test]
    fn validate_rejects_forward_depends_on() {
        let w = Workflow {
            name: "bad".to_string(),
            description: "".to_string(),
            steps: vec![
                WorkflowStep {
                    id: "a".to_string(),
                    skill: "s".to_string(),
                    input: "{input}".to_string(),
                    mode: None,
                    depends_on: vec!["b".to_string()],
                },
                WorkflowStep {
                    id: "b".to_string(),
                    skill: "s".to_string(),
                    input: "{a.output}".to_string(),
                    mode: None,
                    depends_on: vec![],
                },
            ],
        };
        assert!(validate_workflow(&w).is_err());
    }

    #[test]
    fn validate_accepts_valid_depends_on() {
        let w = Workflow {
            name: "ok".to_string(),
            description: "".to_string(),
            steps: vec![
                WorkflowStep {
                    id: "a".to_string(),
                    skill: "s".to_string(),
                    input: "{input}".to_string(),
                    mode: None,
                    depends_on: vec![],
                },
                WorkflowStep {
                    id: "b".to_string(),
                    skill: "s".to_string(),
                    input: "{a.output}".to_string(),
                    mode: None,
                    depends_on: vec!["a".to_string()],
                },
            ],
        };
        assert!(validate_workflow(&w).is_ok());
    }

    #[test]
    fn validate_rejects_empty_steps() {
        let w = Workflow {
            name: "empty".to_string(),
            description: "".to_string(),
            steps: vec![],
        };
        assert!(validate_workflow(&w).is_err());
    }

    #[test]
    fn load_workflow_missing_file_returns_error() {
        let guard = tempfile::tempdir().unwrap();
        let dir = guard.path();
        let result = load_workflow_from("nonexistent", dir, dir);
        assert!(result.is_err());
        assert!(result.unwrap_err().contains("workflow not found"));
    }

    #[test]
    fn load_workflow_parses_valid_toml() {
        let guard = tempfile::tempdir().unwrap();
        let dir = guard.path();
        std::fs::create_dir_all(dir.join("workflows")).unwrap();
        let content = r#"
name = "test-flow"
description = "A test workflow"

[[steps]]
id = "review"
skill = "senior-developer"
input = "Review: {input}"

[[steps]]
id = "gate"
skill = "reality-checker"
input = "Verify: {review.output}"
depends_on = ["review"]
"#;
        std::fs::write(dir.join("workflows").join("test-flow.toml"), content).unwrap();
        let none = tempfile::tempdir().unwrap();
        let wf = load_workflow_from("test-flow", dir, none.path()).unwrap();
        assert_eq!(wf.name, "test-flow");
        assert_eq!(wf.steps.len(), 2);
        assert_eq!(wf.steps[1].depends_on, vec!["review"]);
    }

    fn write_workflow(root: &Path, description: &str) {
        std::fs::create_dir_all(root.join("workflows")).unwrap();
        let content = format!(
            "name = \"flow\"\ndescription = \"{description}\"\n\n[[steps]]\nid = \"a\"\nskill = \"s\"\ninput = \"{{input}}\"\n"
        );
        std::fs::write(root.join("workflows").join("flow.toml"), content).unwrap();
    }

    #[test]
    fn load_workflow_falls_back_to_the_shared_directory() {
        let project = tempfile::tempdir().unwrap();
        let shared = tempfile::tempdir().unwrap();
        write_workflow(shared.path(), "shared copy");
        let wf = load_workflow_from("flow", project.path(), shared.path()).unwrap();
        assert_eq!(wf.description, "shared copy");
    }

    #[test]
    fn load_workflow_prefers_the_project_copy() {
        let project = tempfile::tempdir().unwrap();
        let shared = tempfile::tempdir().unwrap();
        write_workflow(shared.path(), "shared copy");
        write_workflow(project.path(), "project copy");
        let wf = load_workflow_from("flow", project.path(), shared.path()).unwrap();
        assert_eq!(wf.description, "project copy");
    }

    #[test]
    fn load_workflow_does_not_fall_back_when_the_project_copy_is_unreadable() {
        let project = tempfile::tempdir().unwrap();
        let shared = tempfile::tempdir().unwrap();
        write_workflow(shared.path(), "shared copy");
        // A directory where the file should be: it exists and cannot be read.
        std::fs::create_dir_all(project.path().join("workflows").join("flow.toml")).unwrap();
        let err = load_workflow_from("flow", project.path(), shared.path()).unwrap_err();
        assert!(err.contains("cannot read workflow flow"), "{err}");
    }

    /// The workflows the container image ships must load from the layout its
    /// entrypoint creates, and every skill they name must be found there.
    #[test]
    fn shipped_workflows_load_with_their_skills_from_the_shared_layout() {
        let deploy = Path::new(env!("CARGO_MANIFEST_DIR")).join("deploy");
        // `deploy/` is not part of the published crate.
        if !deploy.is_dir() {
            return;
        }
        let project = tempfile::tempdir().unwrap();
        let mut seen = 0;
        for entry in std::fs::read_dir(deploy.join("workflows")).unwrap() {
            let path = entry.unwrap().path();
            let name = path.file_stem().unwrap().to_str().unwrap();
            let wf = load_workflow_from(name, project.path(), &deploy).unwrap();
            for step in &wf.steps {
                let prompt = crate::serve::skills::build_serve_system_prompt_from(
                    std::slice::from_ref(&step.skill),
                    project.path(),
                    &deploy,
                    None,
                );
                assert!(
                    prompt.contains(&format!("- **{}**", step.skill))
                        && prompt.contains("[shared]"),
                    "workflow {name}: skill {} not found",
                    step.skill
                );
            }
            seen += 1;
        }
        assert!(seen >= 4, "expected the shipped workflows, found {seen}");
    }
}
