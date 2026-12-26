//! What the model may do after it reads a skill.
//!
//! A skill is text someone else wrote, and the model follows it. Its trust
//! level says which kinds of change it may lead to. The prompt states that
//! too, but a prompt cannot hold the model to it, so [`SkillLimits`] watches
//! the tool calls: once the model opens a skill, every later change that the
//! skill's trust does not cover needs the user's answer, for the rest of the
//! session. Text read earlier stays in the conversation, so nothing lifts
//! the limit again.
//!
//! The names and descriptions of all installed skills are in every prompt
//! and do not count as reading one.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, PoisonError};

use serde_json::Value;

use super::manifest::{skill_dir, SkillsManifest};
use super::types::{Permission, TrustLevel};

/// The skills the model has read in this session, and what they may lead to.
pub struct SkillLimits {
    root: PathBuf,
    read: Mutex<BTreeSet<String>>,
}

impl SkillLimits {
    /// Watch the skills installed under `data_dir`.
    pub fn new(data_dir: &Path) -> Self {
        Self {
            root: skill_dir(data_dir),
            read: Mutex::default(),
        }
    }

    /// Record skills whose text the prompt already holds.
    pub fn mark_read<'a>(&self, names: impl IntoIterator<Item = &'a str>) {
        self.read
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .extend(names.into_iter().map(str::to_string));
    }

    /// Record the skills that this tool call shows to the model.
    pub fn note_call(&self, tool: &str, input: &Value) {
        let arg = |key: &str| input.get(key).and_then(Value::as_str);
        let names = match tool.to_lowercase().as_str() {
            "read" => self.skills_at(arg("file_path").unwrap_or_default()),
            "grep" => self.skills_at(arg("path").unwrap_or(".")),
            "bash" => self.skills_in_command(arg("command").unwrap_or_default()),
            _ => return,
        };
        self.mark_read(names.iter().map(String::as_str));
    }

    /// The skill read so far that may not lead to a change needing
    /// `permission`, with its trust level.
    pub fn blocking(&self, permission: Permission) -> Option<(String, TrustLevel)> {
        let read = self.read.lock().unwrap_or_else(PoisonError::into_inner);
        if read.is_empty() {
            return None;
        }
        let manifest = self.root.parent().map(SkillsManifest::load);
        read.iter().find_map(|name| {
            // A skill copied in by hand has no entry: nobody vouched for it.
            let trust = manifest
                .as_ref()
                .and_then(|m| m.find(name))
                .map_or(TrustLevel::Sandboxed, |skill| skill.trust);
            (!Permission::for_trust_level(trust).contains(&permission))
                .then(|| (name.clone(), trust))
        })
    }

    /// Every skill directory, in the manifest or not.
    fn all(&self) -> Vec<String> {
        std::fs::read_dir(&self.root)
            .into_iter()
            .flatten()
            .flatten()
            .filter(|entry| entry.path().is_dir())
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .collect()
    }

    /// The skills a read of `path` shows: the one it is inside of, or all of
    /// them for a search that covers the skills directory.
    fn skills_at(&self, path: &str) -> Vec<String> {
        // A path that does not resolve cannot be read either.
        let (Ok(path), Ok(root)) = (Path::new(path).canonicalize(), self.root.canonicalize())
        else {
            return Vec::new();
        };
        match path.strip_prefix(&root) {
            Ok(inside) => match inside.components().next() {
                Some(name) => vec![name.as_os_str().to_string_lossy().into_owned()],
                None => self.all(),
            },
            Err(_) if root.starts_with(&path) => self.all(),
            Err(_) => Vec::new(),
        }
    }

    /// The skills a shell command may print. A command can name a path in
    /// many ways, so one that seems to reach kx's files or a `SKILL.md`
    /// counts for the skills it names, or for all when it names none.
    fn skills_in_command(&self, command: &str) -> Vec<String> {
        let root = self.root.to_string_lossy();
        if ![".kx", "SKILL.md", &*root]
            .iter()
            .any(|part| command.contains(part))
        {
            return Vec::new();
        }
        let all = self.all();
        let named: Vec<String> = all
            .iter()
            .filter(|name| command.contains(name.as_str()))
            .cloned()
            .collect();
        if named.is_empty() {
            all
        } else {
            named
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::skills::types::InstalledSkill;
    use serde_json::json;

    /// Skills `low` (sandboxed), `mid` (standard), `high` (trusted) and
    /// `loose`, which is not in the manifest.
    fn limits() -> (tempfile::TempDir, SkillLimits) {
        let dir = tempfile::tempdir().unwrap();
        let mut manifest = SkillsManifest::load(dir.path());
        for (name, trust) in [
            ("low", Some(TrustLevel::Sandboxed)),
            ("mid", Some(TrustLevel::Standard)),
            ("high", Some(TrustLevel::Trusted)),
            ("loose", None),
        ] {
            let skill = dir.path().join("skills").join(name);
            std::fs::create_dir_all(&skill).unwrap();
            std::fs::write(skill.join("SKILL.md"), "text").unwrap();
            if let Some(trust) = trust {
                manifest.add(InstalledSkill {
                    name: name.into(),
                    source: "someone/skills".into(),
                    sha256: String::new(),
                    size_bytes: 4,
                    installed_at: String::new(),
                    trust,
                    granted_permissions: BTreeSet::new(),
                    denied_permissions: BTreeSet::new(),
                    requested_ref: None,
                    resolved_commit: None,
                });
            }
        }
        manifest.save(dir.path()).unwrap();
        let limits = SkillLimits::new(dir.path());
        (dir, limits)
    }

    fn blocked(limits: &SkillLimits) -> [bool; 3] {
        [
            Permission::SuggestEdits,
            Permission::SuggestCommands,
            Permission::SuggestNetwork,
        ]
        .map(|p| limits.blocking(p).is_some())
    }

    #[test]
    fn the_trust_of_the_skill_that_was_read_decides() {
        for (name, expected) in [
            ("low", [true; 3]),
            ("mid", [false, true, true]),
            ("high", [false; 3]),
            ("loose", [true; 3]),
        ] {
            let (dir, limits) = limits();
            assert_eq!(blocked(&limits), [false; 3], "nothing read yet");
            let path = dir.path().join("skills").join(name).join("SKILL.md");
            limits.note_call("Read", &json!({ "file_path": path }));
            assert_eq!(blocked(&limits), expected, "{name}");
        }
    }

    #[test]
    fn reading_a_trusted_skill_later_does_not_lift_the_limit() {
        let (_dir, limits) = limits();
        limits.mark_read(["low"]);
        limits.mark_read(["high"]);
        let (name, trust) = limits.blocking(Permission::SuggestEdits).unwrap();
        assert_eq!((name.as_str(), trust), ("low", TrustLevel::Sandboxed));
    }

    #[test]
    fn other_ways_to_open_a_skill_count_and_other_files_do_not() {
        let (dir, _) = limits();
        let skills = dir.path().join("skills");
        let other = dir.path().join("notes.md");
        std::fs::write(&other, "x").unwrap();
        let roundabout = skills.join("high/../low/SKILL.md");
        let cat = |path: &Path| json!({"command": format!("cat {}", path.display())});
        for (tool, input, expected) in [
            ("read", json!({ "file_path": roundabout }), true),
            ("grep", json!({"pattern": "x", "path": skills}), true),
            ("grep", json!({"pattern": "x", "path": dir.path()}), true),
            ("bash", cat(&skills.join("low/SKILL.md")), true),
            (
                "bash",
                json!({"command": "cat ~/.kx/projects/p/skills/*/*"}),
                true,
            ),
            ("bash", cat(&skills.join("high/SKILL.md")), false),
            ("bash", json!({"command": "ls -la"}), false),
            ("read", json!({ "file_path": other }), false),
            ("read", json!({"file_path": "no/such/file"}), false),
            ("glob", json!({"pattern": "**/SKILL.md"}), false),
        ] {
            let limits = SkillLimits::new(dir.path());
            limits.note_call(tool, &input);
            assert_eq!(blocked(&limits)[0], expected, "{tool} {input}");
        }
    }
}
