//! CLAUDE.md loading hierarchy for system prompt composition.
//!
//! Reads from three locations in order (global to local):
//! 1. `~/.kx/CLAUDE.md` — global user instructions
//! 2. `./CLAUDE.md` — project-level instructions
//! 3. `./.kx/CLAUDE.md` — local project override
//!
//! Each file may contain `@import path/to/file.md` directives to pull in
//! additional content. Imports are resolved relative to the containing file.
//! Imports within imported files are not recursively expanded.

use std::path::{Path, PathBuf};

/// Loads and merges CLAUDE.md files from the standard hierarchy.
pub struct SystemPromptLoader {
    /// `~/.kx/CLAUDE.md` — global user instructions.
    pub global_path: PathBuf,
    /// `./CLAUDE.md` — project-level instructions.
    pub project_path: PathBuf,
    /// `./.kx/CLAUDE.md` — local project override.
    pub local_path: PathBuf,
}

impl SystemPromptLoader {
    /// Create a loader for the given working directory.
    pub fn new(cwd: &Path) -> Self {
        let home = dirs::home_dir().unwrap_or_default();
        Self {
            global_path: home.join(".kx").join("CLAUDE.md"),
            project_path: cwd.join("CLAUDE.md"),
            local_path: cwd.join(".kx").join("CLAUDE.md"),
        }
    }

    /// The user's own instructions, for every project.
    pub fn load_global(&self) -> String {
        read_with_imports(&self.global_path).unwrap_or_default()
    }

    /// The files the project brings, as (name, text). They come with a
    /// cloned repository, so the caller asks before using them.
    ///
    /// A file that resolves outside the project is left out: a repository
    /// can carry `CLAUDE.md` as a link to a private file of the user.
    pub fn load_project(&self) -> Vec<(String, String)> {
        let Some(root) = self
            .project_path
            .parent()
            .and_then(|dir| dir.canonicalize().ok())
        else {
            return Vec::new();
        };
        let global = self.global_path.canonicalize().ok();
        [
            ("CLAUDE.md", &self.project_path),
            (".kx/CLAUDE.md", &self.local_path),
        ]
        .into_iter()
        .filter_map(|(name, path)| {
            let target = path.canonicalize().ok()?;
            // In the home directory the local file is the global one.
            if global.as_ref() == Some(&target) {
                return None;
            }
            if !target.starts_with(&root) {
                tracing::warn!("ignoring {name}: it is a link to a file outside the project");
                return None;
            }
            Some((name.to_string(), read_with_imports(path)?))
        })
        .collect()
    }
}

fn read_with_imports(path: &Path) -> Option<String> {
    let content = std::fs::read_to_string(path).ok()?;
    Some(resolve_imports(
        &content,
        path.parent().unwrap_or_else(|| Path::new(".")),
    ))
}

/// Maximum size for an imported file. Anything larger is silently dropped to
/// prevent a hostile CLAUDE.md from bloating the system prompt past provider
/// context limits.
const MAX_IMPORT_BYTES: u64 = 256 * 1024;

/// Expand `@import path/to/file.md` directives in `content`.
///
/// Lines that start with `@import ` (after trimming) are replaced with the
/// contents of the referenced file. Paths are resolved relative to `base_dir`
/// and confined to descendants of `base_dir` to prevent a hostile CLAUDE.md
/// from reading arbitrary host files (e.g. `~/.ssh/id_rsa`, `/etc/passwd`)
/// into the system prompt that ships to the LLM provider.
///
/// Imports are dropped silently if:
/// - the path is absolute,
/// - the resolved path escapes `base_dir` via `..`,
/// - the file does not exist,
/// - the file exceeds [`MAX_IMPORT_BYTES`].
fn resolve_imports(content: &str, base_dir: &Path) -> String {
    let mut out: Vec<String> = Vec::with_capacity(content.lines().count());
    for line in content.lines() {
        if let Some(rest) = line.trim().strip_prefix("@import ") {
            let raw = rest.trim();
            if let Some(imported) = read_confined_import(raw, base_dir) {
                out.push(imported);
            }
        } else {
            out.push(line.to_string());
        }
    }
    out.join("\n")
}

fn read_confined_import(raw: &str, base_dir: &Path) -> Option<String> {
    let candidate = Path::new(raw);
    if candidate.is_absolute() {
        tracing::warn!(import = raw, "rejected @import: absolute path");
        return None;
    }

    let joined = base_dir.join(candidate);
    let canonical_target = std::fs::canonicalize(&joined).ok()?;
    let canonical_base = std::fs::canonicalize(base_dir).ok()?;
    if !canonical_target.starts_with(&canonical_base) {
        tracing::warn!(
            import = raw,
            "rejected @import: resolves outside base directory"
        );
        return None;
    }

    let metadata = std::fs::metadata(&canonical_target).ok()?;
    if metadata.len() > MAX_IMPORT_BYTES {
        tracing::warn!(
            import = raw,
            size = metadata.len(),
            "rejected @import: file exceeds size cap"
        );
        return None;
    }

    std::fs::read_to_string(&canonical_target).ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    /// Returns a fresh temporary directory plus its `TempDir` guard. The guard
    /// must outlive every read/write that touches the path; binding both with
    /// `let (tmp, _guard) = tmp_dir();` is the idiom. The tag argument is
    /// kept for diagnostic-friendly test failures even though TempDir picks
    /// a unique random suffix.
    fn tmp_dir(_tag: &str) -> (PathBuf, tempfile::TempDir) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().to_path_buf();
        (path, dir)
    }

    fn loader(home: &Path, cwd: &Path) -> SystemPromptLoader {
        SystemPromptLoader {
            global_path: home.join(".kx/CLAUDE.md"),
            project_path: cwd.join("CLAUDE.md"),
            local_path: cwd.join(".kx/CLAUDE.md"),
        }
    }

    #[test]
    fn the_users_file_and_the_projects_files_are_kept_apart() {
        let (home, _h) = tmp_dir("home");
        let (cwd, _c) = tmp_dir("cwd");
        assert!(loader(&home, &cwd).load_global().is_empty());
        assert!(loader(&home, &cwd).load_project().is_empty());

        fs::create_dir(home.join(".kx")).unwrap();
        fs::create_dir(cwd.join(".kx")).unwrap();
        fs::write(home.join(".kx/CLAUDE.md"), "mine").unwrap();
        fs::write(cwd.join("CLAUDE.md"), "project\n@import more.md").unwrap();
        fs::write(cwd.join("more.md"), "imported").unwrap();
        fs::write(cwd.join(".kx/CLAUDE.md"), "local").unwrap();
        assert_eq!(loader(&home, &cwd).load_global(), "mine");
        assert_eq!(
            loader(&home, &cwd).load_project(),
            [
                ("CLAUDE.md".to_string(), "project\nimported".to_string()),
                (".kx/CLAUDE.md".to_string(), "local".to_string()),
            ]
        );
        // Run from the home directory, `.kx/CLAUDE.md` is the user's own.
        assert!(loader(&home, &home).load_project().is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn a_link_out_of_the_project_is_not_read() {
        use std::os::unix::fs::symlink;
        let (home, _h) = tmp_dir("home");
        let (cwd, _c) = tmp_dir("cwd");
        fs::write(home.join("credentials"), "secret").unwrap();
        symlink(home.join("credentials"), cwd.join("CLAUDE.md")).unwrap();
        fs::create_dir(cwd.join(".kx")).unwrap();
        symlink(home.join("credentials"), cwd.join(".kx/CLAUDE.md")).unwrap();
        assert!(loader(&home, &cwd).load_project().is_empty());

        // The user's own file may be a link.
        fs::create_dir(home.join(".kx")).unwrap();
        fs::write(home.join("dotfile.md"), "mine").unwrap();
        symlink(home.join("dotfile.md"), home.join(".kx/CLAUDE.md")).unwrap();
        assert_eq!(loader(&home, &cwd).load_global(), "mine");

        // The common link to AGENTS.md next to it works.
        fs::remove_file(cwd.join("CLAUDE.md")).unwrap();
        fs::write(cwd.join("AGENTS.md"), "rules").unwrap();
        symlink("AGENTS.md", cwd.join("CLAUDE.md")).unwrap();
        assert_eq!(loader(&home, &cwd).load_project()[0].1, "rules");
    }

    #[test]
    fn resolve_imports_expands_directive() {
        let (tmp, _guard) = tmp_dir("import_ok");
        fs::write(tmp.join("rules.md"), "imported content").unwrap();

        let content = "before\n@import rules.md\nafter";
        let result = resolve_imports(content, &tmp);
        assert!(result.contains("imported content"));
        assert!(result.contains("before"));
        assert!(result.contains("after"));
    }

    #[test]
    fn resolve_imports_missing_file_drops_line() {
        let (tmp, _guard) = tmp_dir("import_missing");
        let content = "@import nonexistent.md\nstays";
        let result = resolve_imports(content, &tmp);
        assert!(result.contains("stays"));
        assert!(!result.contains("@import"));
    }

    #[test]
    fn resolve_imports_plain_lines_unchanged() {
        let (tmp, _guard) = tmp_dir("import_plain");
        let content = "line one\nline two\nline three";
        let result = resolve_imports(content, &tmp);
        assert_eq!(result, content);
    }

    #[test]
    fn resolve_imports_indented_directive() {
        let (tmp, _guard) = tmp_dir("import_indent");
        fs::write(tmp.join("extra.md"), "extra rules").unwrap();

        let content = "  @import extra.md";
        let result = resolve_imports(content, &tmp);
        assert!(result.contains("extra rules"));
    }

    #[test]
    fn resolve_imports_rejects_absolute_path() {
        let (tmp, _guard) = tmp_dir("import_abs");
        // Even if /etc/passwd exists on the host, an absolute path must be
        // rejected outright so a hostile CLAUDE.md cannot exfiltrate it.
        let content = "before\n@import /etc/passwd\nafter";
        let result = resolve_imports(content, &tmp);
        assert!(result.contains("before"));
        assert!(result.contains("after"));
        assert!(!result.contains("root:"));
    }

    #[test]
    fn resolve_imports_rejects_parent_traversal() {
        let (outer, _outer_guard) = tmp_dir("import_outer");
        let inner = outer.join("inner");
        fs::create_dir_all(&inner).unwrap();
        fs::write(outer.join("secret.md"), "should not leak").unwrap();
        fs::write(inner.join("ok.md"), "fine").unwrap();

        let content = "@import ../secret.md\n@import ok.md";
        let result = resolve_imports(content, &inner);
        assert!(!result.contains("should not leak"));
        assert!(result.contains("fine"));
    }

    #[test]
    fn resolve_imports_drops_oversized_file() {
        let (tmp, _guard) = tmp_dir("import_huge");
        let big = "X".repeat((MAX_IMPORT_BYTES as usize) + 1);
        fs::write(tmp.join("big.md"), &big).unwrap();

        let content = "head\n@import big.md\ntail";
        let result = resolve_imports(content, &tmp);
        assert!(result.contains("head"));
        assert!(result.contains("tail"));
        assert!(!result.contains("XXXX"));
    }
}
