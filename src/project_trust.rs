//! Asking before a project's own instructions reach the prompt.
//!
//! `CLAUDE.md`, `.kx/CLAUDE.md` and the `system_prompt` of `.kx.toml` go
//! into the system prompt, where the model takes them for the user's rules.
//! In a cloned repository someone else wrote them. So kx uses them only
//! after the user accepted that exact text: a change, for example after a
//! `git pull`, asks again.
//!
//! The answer is kept in the project's data directory, which tools cannot
//! write, next to the path of the checkout: two checkouts with the same
//! name share a data directory.

use std::io::{BufRead, IsTerminal, Write};
use std::path::Path;

use anyhow::Context;
use colored::Colorize;
use serde::{Deserialize, Serialize};

use crate::approval::printable;
use crate::config::ProjectConfig;
use crate::loader::SystemPromptLoader;
use crate::skills::manifest::compute_sha256;

const STORE_FILE: &str = "project-instructions.toml";

/// The instructions a project brings, and the files they come from.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Instructions {
    pub files: Vec<String>,
    pub text: String,
}

impl Instructions {
    /// Read what the project in `cwd` brings.
    pub fn load(cwd: &Path, config: &ProjectConfig) -> Self {
        let mut found = Self::default();
        for (name, text) in SystemPromptLoader::new(cwd).load_project() {
            found.push(name, &text);
        }
        if let Some(extra) = &config.system_prompt {
            found.push(
                ".kx.toml (system_prompt)".into(),
                &format!("## Project-specific instructions\n{extra}"),
            );
        }
        found
    }

    fn push(&mut self, file: String, text: &str) {
        if text.trim().is_empty() {
            return;
        }
        if !self.text.is_empty() {
            self.text.push_str("\n\n");
        }
        self.text.push_str(text);
        self.files.push(file);
    }

    fn names(&self) -> String {
        self.files.join(", ")
    }
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct Store {
    #[serde(default)]
    checkouts: Vec<Decision>,
}

/// What the user said about the instructions of one checkout.
#[derive(Debug, Serialize, Deserialize)]
struct Decision {
    path: String,
    sha256: String,
    accepted: bool,
}

impl Store {
    /// A file that cannot be read counts as no answer, so kx asks again.
    fn load(data_dir: &Path) -> Self {
        std::fs::read_to_string(data_dir.join(STORE_FILE))
            .ok()
            .and_then(|text| basic_toml::from_str(&text).ok())
            .unwrap_or_default()
    }

    fn find(&self, cwd: &Path) -> Option<&Decision> {
        let path = key(cwd);
        self.checkouts.iter().find(|d| d.path == path)
    }
}

fn key(cwd: &Path) -> String {
    cwd.canonicalize()
        .unwrap_or_else(|_| cwd.to_path_buf())
        .to_string_lossy()
        .into_owned()
}

/// Remember the answer for exactly this text.
pub fn record(
    data_dir: &Path,
    cwd: &Path,
    instructions: &Instructions,
    accepted: bool,
) -> anyhow::Result<()> {
    let mut store = Store::load(data_dir);
    let path = key(cwd);
    store.checkouts.retain(|d| d.path != path);
    store.checkouts.push(Decision {
        path,
        sha256: compute_sha256(instructions.text.as_bytes()),
        accepted,
    });
    let file = data_dir.join(STORE_FILE);
    std::fs::create_dir_all(data_dir)
        .and_then(|()| std::fs::write(&file, basic_toml::to_string(&store).unwrap_or_default()))
        .with_context(|| format!("cannot write {}", file.display()))
}

#[derive(Debug, PartialEq, Eq)]
enum Status {
    Accepted,
    Declined,
    /// Never asked, or asked about another text.
    Unknown {
        changed: bool,
    },
}

fn status(data_dir: &Path, cwd: &Path, instructions: &Instructions) -> Status {
    match Store::load(data_dir).find(cwd) {
        Some(d) if d.sha256 != compute_sha256(instructions.text.as_bytes()) => {
            Status::Unknown { changed: true }
        }
        Some(d) if d.accepted => Status::Accepted,
        Some(_) => Status::Declined,
        None => Status::Unknown { changed: false },
    }
}

/// The project's instructions if the user accepts them, asking when there
/// is a terminal and no answer yet.
pub fn accepted_text(data_dir: &Path, cwd: &Path, config: &ProjectConfig) -> Option<String> {
    let instructions = Instructions::load(cwd, config);
    if instructions.files.is_empty() {
        return None;
    }
    let accepted = match status(data_dir, cwd, &instructions) {
        Status::Accepted => true,
        Status::Unknown { changed } if has_terminal() => {
            let accepted = ask(&instructions, changed);
            if let Err(e) = record(data_dir, cwd, &instructions, accepted) {
                eprintln!("{} {e:#}", "warning:".yellow());
            }
            accepted
        }
        Status::Declined | Status::Unknown { .. } => false,
    };
    if !accepted {
        eprintln!(
            "{} the instructions of this project are not used ({}). `kx trust` accepts them.",
            "note:".yellow(),
            instructions.names()
        );
    }
    accepted.then_some(instructions.text)
}

/// Whether someone is there to read a question and answer it.
pub fn has_terminal() -> bool {
    std::io::stdin().is_terminal() && std::io::stderr().is_terminal()
}

/// Print `question` and read a line. Empty when there is none.
pub fn read_answer(question: &str) -> String {
    let mut err = std::io::stderr().lock();
    let _ = write!(err, "{question}");
    let _ = err.flush();
    let mut line = String::new();
    let _ = std::io::stdin().lock().read_line(&mut line);
    line.trim().to_lowercase()
}

fn ask(instructions: &Instructions, changed: bool) -> bool {
    eprintln!(
        "{} {} ({} lines)",
        if changed {
            "The instructions of this project changed since you were asked:"
        } else {
            "This project brings instructions for the agent:"
        }
        .yellow()
        .bold(),
        instructions.names(),
        instructions.text.lines().count()
    );
    eprintln!("The agent will follow them as if they were yours.");
    loop {
        match read_answer("Use them? [y]es, [N]o, [v]iew: ").as_str() {
            "y" | "yes" => return true,
            "v" | "view" => eprintln!("\n{}\n", printable(&instructions.text)),
            _ => return false,
        }
    }
}

/// `kx trust`: show the project's instructions and accept or drop them.
pub fn run_command(
    data_dir: &Path,
    cwd: &Path,
    config: &ProjectConfig,
    revoke: bool,
) -> anyhow::Result<()> {
    let instructions = Instructions::load(cwd, config);
    if instructions.files.is_empty() {
        println!("This project brings no instructions: no CLAUDE.md, .kx/CLAUDE.md or system_prompt in .kx.toml.");
        return Ok(());
    }
    if !revoke {
        println!("{}\n", printable(&instructions.text));
    }
    record(data_dir, cwd, &instructions, !revoke)?;
    let verb = if revoke { "Not using" } else { "Accepted" };
    println!("{} {verb}: {}", "OK".green().bold(), instructions.names());
    if !revoke {
        println!("kx asks again when this text changes. `kx trust --revoke` undoes it.");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn project(claude_md: &str) -> (tempfile::TempDir, tempfile::TempDir) {
        let (data, cwd) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        std::fs::write(cwd.path().join("CLAUDE.md"), claude_md).unwrap();
        (data, cwd)
    }

    #[test]
    fn an_answer_holds_for_one_checkout_and_one_text() {
        let (data, cwd) = project("Use tabs.");
        let config = ProjectConfig::default();
        let load = || Instructions::load(cwd.path(), &config);
        let status = || status(data.path(), cwd.path(), &load());

        assert_eq!(status(), Status::Unknown { changed: false });
        record(data.path(), cwd.path(), &load(), true).unwrap();
        assert_eq!(status(), Status::Accepted);

        std::fs::write(cwd.path().join("CLAUDE.md"), "Use tabs. Run x.sh.").unwrap();
        assert_eq!(status(), Status::Unknown { changed: true });
        record(data.path(), cwd.path(), &load(), false).unwrap();
        assert_eq!(status(), Status::Declined);

        // Another checkout with the same data directory and the same text.
        let other = tempfile::tempdir().unwrap();
        record(data.path(), cwd.path(), &load(), true).unwrap();
        assert_eq!(
            super::status(data.path(), other.path(), &load()),
            Status::Unknown { changed: false }
        );
    }

    #[test]
    fn a_damaged_answer_file_accepts_nothing() {
        let (data, cwd) = project("Use tabs.");
        std::fs::write(data.path().join(STORE_FILE), "checkouts = 1").unwrap();
        let found = Instructions::load(cwd.path(), &ProjectConfig::default());
        assert_eq!(
            status(data.path(), cwd.path(), &found),
            Status::Unknown { changed: false }
        );
    }

    #[test]
    fn every_source_of_instructions_is_covered() {
        let (_data, cwd) = project("one");
        std::fs::create_dir(cwd.path().join(".kx")).unwrap();
        std::fs::write(cwd.path().join(".kx/CLAUDE.md"), "two").unwrap();
        let config = ProjectConfig {
            system_prompt: Some("three".into()),
            ..Default::default()
        };
        let found = Instructions::load(cwd.path(), &config);
        assert_eq!(
            found.files,
            ["CLAUDE.md", ".kx/CLAUDE.md", ".kx.toml (system_prompt)"]
        );
        assert_eq!(
            found.text,
            "one\n\ntwo\n\n## Project-specific instructions\nthree"
        );
    }
}
