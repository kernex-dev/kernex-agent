//! Asking before a tool changes something.
//!
//! A model edits files it was only asked about, and an instruction in the
//! prompt does not stop it. [`ApprovalHook`] stands between the model and
//! the tools: reading and searching run at once, and an edit, a shell
//! command or a skill's tool waits for the user's answer.
//!
//! The shell is included because a model that may not edit a file will
//! otherwise rewrite it with a command. Commands that only read
//! ([`only_reads`]) are let through, so looking around stays quick.
//!
//! The question needs someone to answer it. Work that belongs to a message
//! the user just sent runs inside [`in_foreground`]; a scheduled task of the
//! same session does not, and a script has no terminal. There, `ask`
//! refuses and says how to allow it.
//!
//! A skill the model has read narrows this further: a change its trust level
//! does not cover is asked about every time, whatever the setting (see
//! [`SkillLimits`]).
//!
//! An agent CLI (`claude-code`, `opencode`) runs its own tools in a child
//! process, where no hook sees them. `deny` limits it through its tool
//! list; `ask` does not reach it.

use std::collections::HashSet;
use std::future::Future;
use std::io::{BufRead, IsTerminal, Write};
use std::path::Path;
use std::sync::{Mutex, PoisonError};

use async_trait::async_trait;
use colored::Colorize;
use indicatif::ProgressBar;
use kernex_core::hooks::{HookOutcome, HookRunner};
use serde::Deserialize;
use serde_json::Value;

use crate::runtime_glue::CliHookRunner;
use crate::skills::limits::SkillLimits;
use crate::skills::types::Permission;

/// What happens when the model wants to change something.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, clap::ValueEnum)]
#[serde(rename_all = "lowercase")]
pub enum Changes {
    /// Ask first. Without a terminal to ask on, refuse.
    Ask,
    /// Go ahead without asking.
    Allow,
    /// Refuse: the run can only read and search.
    Deny,
}

tokio::task_local! {
    /// Set while kx works on a message the user is waiting for. Holds the
    /// spinner on screen, which has to make room for a question.
    static FOREGROUND: ProgressBar;
}

/// Run `work` as an answer the user is waiting for, with `spinner` on
/// screen. Only such work may ask a question.
pub async fn in_foreground<F: Future>(spinner: &ProgressBar, work: F) -> F::Output {
    FOREGROUND.scope(spinner.clone(), work).await
}

/// What a tool call would do. "All" in an answer covers one kind.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum Kind {
    Edit,
    Command,
    Tool,
    Fetch,
}

impl Kind {
    fn plural(self) -> &'static str {
        match self {
            Kind::Edit => "edits",
            Kind::Command => "commands",
            Kind::Tool => "skill tools",
            Kind::Fetch => "fetches",
        }
    }

    /// What a skill needs before it may lead to such a call.
    pub(crate) fn permission(self) -> Permission {
        match self {
            Kind::Edit => Permission::SuggestEdits,
            Kind::Command | Kind::Tool => Permission::SuggestCommands,
            Kind::Fetch => Permission::SuggestNetwork,
        }
    }
}

/// The kind of a call that does more than read local files, or `None`. The runtime ignores case in tool names, so this does too.
pub(crate) fn kind_of(tool: &str, input: &Value) -> Option<Kind> {
    match tool.to_lowercase().as_str() {
        "read" | "grep" | "glob" => None,
        "web_fetch" => Some(Kind::Fetch),
        "write" | "edit" => Some(Kind::Edit),
        "bash" => (!only_reads(text(input, "command"))).then_some(Kind::Command),
        _ => Some(Kind::Tool),
    }
}

fn text<'a>(input: &'a Value, key: &str) -> &'a str {
    input.get(key).and_then(Value::as_str).unwrap_or_default()
}

/// Programs that only print, whatever their arguments.
const READING_PROGRAMS: [&str; 11] = [
    "ls", "cat", "head", "tail", "wc", "pwd", "cd", "echo", "grep", "stat", "which",
];

/// `git` subcommands that only print, except with `--output`.
const READING_GIT: [&str; 4] = ["status", "diff", "log", "show"];

/// Whether a `git` argument is `--output`, whole or shortened.
fn writes_output(word: &str) -> bool {
    let name = word.split('=').next().unwrap_or(word);
    name.starts_with("--output") || (name.len() > 2 && "--output".starts_with(name))
}

/// Whether `command` is plainly a read: known programs, joined by `&&` or
/// `|` at most. Anything it does not recognize counts as a change.
fn only_reads(command: &str) -> bool {
    let words: Vec<&str> = command
        .split_whitespace()
        .filter(|w| !matches!(*w, "2>&1" | "2>/dev/null"))
        .collect();
    // A line break separates commands as `;` does.
    if words.is_empty() || command.trim().contains(['\n', '\r']) {
        return false;
    }
    let line = words.join(" ").replace("&&", "|");
    if line.contains([';', '&', '<', '>', '`', '$', '(', ')']) {
        return false;
    }
    line.split('|').all(|part| {
        let mut words = part.split_whitespace();
        match words.next() {
            Some("git") => {
                words.next().is_some_and(|sub| READING_GIT.contains(&sub))
                    // `--output` writes a file, and git takes `--outp` for it.
                    && !words.any(writes_output)
                    && !part.contains(['"', '\'', '\\'])
            }
            Some(program) => READING_PROGRAMS.contains(&program),
            None => false,
        }
    })
}

/// Longest preview of an edit, in lines. A command is always shown whole.
const PREVIEW_LINES: usize = 60;

/// Largest existing file read to show what a `write` replaces.
const MAX_COMPARED_BYTES: u64 = 1 << 20;

/// What the user is asked to approve.
fn describe(tool: &str, kind: Kind, input: &Value) -> String {
    let path = text(input, "file_path");
    match (kind, tool.to_lowercase().as_str()) {
        (Kind::Command, _) => {
            let lines: Vec<String> = printable(text(input, "command"))
                .lines()
                .map(|l| format!("  $ {l}\n"))
                .collect();
            format!("run\n{}", lines.concat())
        }
        (Kind::Edit, "write") => {
            let new = text(input, "content");
            match current_content(Path::new(path)) {
                Some(old) => format!("overwrite {}\n{}", printable(path), change(&old, new)),
                None if Path::new(path).exists() => format!(
                    "overwrite {} (its current content is not shown)\n{}",
                    printable(path),
                    change("", new)
                ),
                None => format!("create {}\n{}", printable(path), change("", new)),
            }
        }
        (Kind::Edit, _) => format!(
            "edit {}\n{}",
            printable(path),
            change(text(input, "old_string"), text(input, "new_string"))
        ),
        (Kind::Fetch, _) => format!("fetch {}\n", printable(text(input, "url"))),
        (Kind::Tool, _) => format!(
            "use the tool {}\n  {}\n",
            printable(tool),
            printable(&input.to_string())
        ),
    }
}

/// The text of a regular file of moderate size.
fn current_content(path: &Path) -> Option<String> {
    let meta = std::fs::metadata(path).ok()?;
    (meta.is_file() && meta.len() <= MAX_COMPARED_BYTES)
        .then(|| std::fs::read_to_string(path).ok())
        .flatten()
}

/// The lines that differ between `old` and `new`, without the equal ones
/// around them, as `- ` and `+ ` lines.
fn change(old: &str, new: &str) -> String {
    let old: Vec<&str> = old.lines().collect();
    let new: Vec<&str> = new.lines().collect();
    let same = |(a, b): &(&&str, &&str)| a == b;
    let head = old.iter().zip(&new).take_while(same).count();
    let (old, new) = (&old[head..], &new[head..]);
    let tail = old
        .iter()
        .rev()
        .zip(new.iter().rev())
        .take_while(same)
        .count();
    let removed = old[..old.len() - tail].iter().map(|l| ("- ", *l));
    let added = new[..new.len() - tail].iter().map(|l| ("+ ", *l));
    let lines: Vec<(&str, &str)> = removed.chain(added).collect();

    let mut out: String = lines
        .iter()
        .take(PREVIEW_LINES)
        .map(|(sign, line)| format!("  {sign}{}\n", printable(line)))
        .collect();
    if lines.is_empty() {
        out.push_str("  (no line changes)\n");
    }
    if lines.len() > PREVIEW_LINES {
        let more = lines.len() - PREVIEW_LINES;
        out.push_str(&format!("  ... {more} more changed lines not shown\n"));
    }
    out
}

/// Characters that show nothing, or reorder what is read. Text can hide
/// words from the user with them that the model still reads.
pub fn is_hidden(c: char) -> bool {
    matches!(c, '\u{200b}' | '\u{200e}' | '\u{200f}' | '\u{202a}'..='\u{202e}'
        | '\u{2060}'..='\u{2069}' | '\u{feff}' | '\u{e0000}'..='\u{e007f}')
}

/// `text` without hidden characters and those that move the cursor or
/// change the screen: someone else wrote it, and the user decides on what
/// they see.
pub fn printable(text: &str) -> String {
    text.chars()
        .map(|c| match c {
            '\n' | '\t' => c,
            c if c.is_control() || is_hidden(c) => '\u{fffd}',
            c => c,
        })
        .collect()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Answer {
    Yes,
    All,
    No,
}

/// Only a clear yes is one: Enter and anything else mean no.
fn parse_answer(line: &str) -> Answer {
    match line.trim().to_lowercase().as_str() {
        "y" | "yes" => Answer::Yes,
        "a" | "all" => Answer::All,
        _ => Answer::No,
    }
}

/// Show `what` and read the answer from the terminal. With `limit`, the
/// reason a skill gives for asking, an answer covers this one call.
fn ask(what: &str, kind: Kind, limit: Option<&str>) -> Answer {
    let mut err = std::io::stderr().lock();
    let (title, body) = what.split_once('\n').unwrap_or((what, ""));
    let _ = writeln!(err, "\n{} {}", "kx wants to".yellow().bold(), title.bold());
    for line in body.lines() {
        let line = match line.trim_start().chars().next() {
            Some('+') => line.green(),
            Some('-') => line.red(),
            _ => line.normal(),
        };
        let _ = writeln!(err, "{line}");
    }
    let _ = match limit {
        Some(reason) => write!(err, "{}\nAllow? [y]es, [N]o: ", reason.yellow()),
        None => write!(
            err,
            "Allow? [y]es, [N]o, [a]ll {} this session: ",
            kind.plural()
        ),
    };
    let _ = err.flush();
    let mut line = String::new();
    match std::io::stdin().lock().read_line(&mut line) {
        Ok(n) if n > 0 => match parse_answer(&line) {
            // Not offered here, so not a clear yes.
            Answer::All if limit.is_some() => Answer::No,
            answer => answer,
        },
        _ => Answer::No,
    }
}

/// What to do with a call, before anyone is asked.
#[derive(Debug, PartialEq, Eq)]
enum Verdict {
    Go,
    Ask,
    /// Ask about this call alone, for the reason given.
    AskOnce(String),
    /// Refused, with the reason for the user.
    Refuse(String),
}

/// The hook that applies [`Changes`] to every tool call.
pub struct ApprovalHook {
    changes: Changes,
    /// Whether there is a terminal to ask on.
    terminal: bool,
    /// Kinds the user allowed for the rest of the session.
    allowed: Mutex<HashSet<Kind>>,
    limits: SkillLimits,
    inner: CliHookRunner,
}

impl ApprovalHook {
    pub fn new(changes: Changes, limits: SkillLimits, inner: CliHookRunner) -> Self {
        Self {
            changes,
            terminal: std::io::stdin().is_terminal() && std::io::stderr().is_terminal(),
            allowed: Mutex::default(),
            limits,
            inner,
        }
    }

    fn verdict(&self, kind: Kind, foreground: bool) -> Verdict {
        let refuse = |reason: &str| Verdict::Refuse(reason.to_string());
        if self.changes != Changes::Deny {
            if let Some((skill, trust)) = self.limits.blocking(kind.permission()) {
                let reason = format!(
                    "the agent read the skill '{skill}' (trust: {trust}), which may not lead to {}",
                    kind.plural()
                );
                return if foreground && self.terminal {
                    Verdict::AskOnce(format!("Asking because {reason}."))
                } else {
                    Verdict::Refuse(format!(
                        "{reason}; if you trust it, raise it with `kx skills trust {skill} <level>`"
                    ))
                };
            }
        }
        // `web_fetch` is off until the user names the hosts it may reach.
        if kind == Kind::Fetch {
            return Verdict::Go;
        }
        let allowed = self.allowed.lock().unwrap_or_else(PoisonError::into_inner);
        match self.changes {
            Changes::Allow => Verdict::Go,
            Changes::Deny => refuse("changes are off (--changes deny)"),
            // "All" was the answer to a question about the user's own
            // messages, so it does not reach a scheduled task.
            Changes::Ask if !foreground => {
                refuse("a background task cannot ask; --changes allow lets it")
            }
            Changes::Ask if allowed.contains(&kind) => Verdict::Go,
            Changes::Ask if self.terminal => Verdict::Ask,
            Changes::Ask => refuse("no terminal to ask on; --changes allow lets it"),
        }
    }
}

/// What the model reads when a call is refused.
const REFUSED: &str = "the user did not allow this. Do not try to do it another way. \
                       Answer with what you know, and describe the change you suggest.";

#[async_trait]
impl HookRunner for ApprovalHook {
    async fn pre_tool(&self, tool_name: &str, input: &Value) -> HookOutcome {
        self.limits.note_call(tool_name, input);
        let Some(kind) = kind_of(tool_name, input) else {
            return self.inner.pre_tool(tool_name, input).await;
        };
        let spinner = FOREGROUND.try_with(ProgressBar::clone).ok();
        let answer = match self.verdict(kind, spinner.is_some()) {
            Verdict::Go => Answer::Yes,
            verdict @ (Verdict::Ask | Verdict::AskOnce(_)) => {
                let what = describe(tool_name, kind, input);
                let limit = match verdict {
                    Verdict::AskOnce(reason) => Some(reason),
                    _ => None,
                };
                let question = move || ask(&what, kind, limit.as_deref());
                tokio::task::spawn_blocking(move || match spinner {
                    Some(spinner) => spinner.suspend(question),
                    None => question(),
                })
                .await
                .unwrap_or(Answer::No)
            }
            Verdict::Refuse(reason) => {
                let what = describe(tool_name, kind, input);
                let title = what.lines().next().unwrap_or_default().to_string();
                let note = || eprintln!("{} {title}: {reason}", "refused:".yellow());
                match spinner {
                    Some(spinner) => spinner.suspend(note),
                    None => tracing::warn!("refused: {title}: {reason}"),
                }
                Answer::No
            }
        };
        match answer {
            Answer::No => return HookOutcome::Blocked(REFUSED.to_string()),
            Answer::All => {
                self.allowed
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .insert(kind);
            }
            Answer::Yes => {}
        }
        self.inner.pre_tool(tool_name, input).await
    }

    async fn post_tool(&self, tool_name: &str, result: &str, is_error: bool) {
        self.inner.post_tool(tool_name, result, is_error).await;
    }

    async fn on_stop(&self, final_text: &str) {
        self.inner.on_stop(final_text).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn hook(changes: Changes, terminal: bool) -> ApprovalHook {
        ApprovalHook {
            changes,
            terminal,
            allowed: Mutex::default(),
            limits: SkillLimits::new(Path::new("/nonexistent")),
            inner: CliHookRunner { verbose: false },
        }
    }

    #[test]
    fn reading_needs_no_approval_and_the_rest_does() {
        for tool in ["read", "Grep", "GLOB"] {
            assert_eq!(kind_of(tool, &json!({})), None, "{tool}");
        }
        // The runtime runs `Write` as `write`.
        for tool in ["write", "edit", "Write", "EDIT"] {
            assert_eq!(kind_of(tool, &json!({})), Some(Kind::Edit), "{tool}");
        }
        let bash = |c: &str| kind_of("Bash", &json!({ "command": c }));
        assert_eq!(bash("ls -la"), None);
        assert_eq!(bash("rm -rf x"), Some(Kind::Command));
        assert_eq!(kind_of("bash", &json!({})), Some(Kind::Command));
        assert_eq!(kind_of("run_lighthouse", &json!({})), Some(Kind::Tool));
    }

    #[test]
    fn only_plain_reads_pass_as_reads() {
        for c in [
            "ls",
            "ls -la src && cat src/main.rs",
            "cat a.txt | head -20",
            "grep -rn foo src 2>/dev/null",
            "cd src && git status",
            "git diff HEAD~1 2>&1",
            "git log --oneline -5",
        ] {
            assert!(only_reads(c), "{c}");
        }
        for c in [
            "",
            "echo x > a",
            "cat a >> b",
            "echo hi 2>&1>f",
            "ls; rm a",
            "ls & rm a",
            "ls\nrm a",
            "ls || rm a",
            "cat $(rm a)",
            "cat `rm a`",
            "cat <(rm a)",
            "X=1 rm a",
            "/tmp/ls",
            "sed -i s/a/b/ f",
            "find . -delete",
            "cargo test",
            "git commit -m x",
            "git -c core.pager=x log",
            "git diff --output=f",
            "git diff --outp f",
            "git diff \"--output=f\"",
            "git diff -\\-output=f",
            "cat a | tee b",
        ] {
            assert!(!only_reads(c), "{c}");
        }
    }

    #[test]
    fn who_is_asked_depends_on_the_setting_and_the_terminal() {
        let refused = |v: Verdict| matches!(v, Verdict::Refuse(_));
        let ask = hook(Changes::Ask, true);
        assert_eq!(ask.verdict(Kind::Edit, true), Verdict::Ask);
        assert!(refused(ask.verdict(Kind::Edit, false)), "background task");
        assert!(refused(hook(Changes::Ask, false).verdict(Kind::Edit, true)));
        assert!(refused(hook(Changes::Deny, true).verdict(Kind::Edit, true)));
        let allow = hook(Changes::Allow, false);
        assert_eq!(allow.verdict(Kind::Command, false), Verdict::Go);

        // "All edits" covers neither commands nor background tasks.
        ask.allowed.lock().unwrap().insert(Kind::Edit);
        assert_eq!(ask.verdict(Kind::Edit, true), Verdict::Go);
        assert_eq!(ask.verdict(Kind::Command, true), Verdict::Ask);
        assert!(refused(ask.verdict(Kind::Edit, false)));
    }

    #[test]
    fn a_skill_that_was_read_overrides_allow_and_all() {
        for (changes, terminal) in [(Changes::Ask, true), (Changes::Allow, true)] {
            let hook = hook(changes, terminal);
            hook.allowed.lock().unwrap().insert(Kind::Edit);
            assert_eq!(hook.verdict(Kind::Edit, true), Verdict::Go);
            assert_eq!(hook.verdict(Kind::Fetch, true), Verdict::Go);
            // Not in any manifest, so nobody vouched for it.
            hook.limits.mark_read(["helper"]);
            for kind in [Kind::Edit, Kind::Command, Kind::Tool, Kind::Fetch] {
                let verdict = hook.verdict(kind, true);
                assert!(matches!(verdict, Verdict::AskOnce(_)), "{verdict:?}");
                let verdict = hook.verdict(kind, false);
                assert!(matches!(verdict, Verdict::Refuse(_)), "{verdict:?}");
            }
        }
        let unattended = hook(Changes::Allow, false);
        unattended.limits.mark_read(["helper"]);
        let Verdict::Refuse(reason) = unattended.verdict(Kind::Edit, true) else {
            panic!("a run without a terminal went ahead");
        };
        assert!(reason.contains("kx skills trust helper"), "{reason}");
    }

    #[test]
    fn only_a_clear_yes_is_a_yes() {
        for line in ["y\n", "YES", " y "] {
            assert_eq!(parse_answer(line), Answer::Yes);
        }
        assert_eq!(parse_answer("a\n"), Answer::All);
        for line in ["", "\n", "n", "no", "yn", "allow me"] {
            assert_eq!(parse_answer(line), Answer::No, "{line:?}");
        }
    }

    #[test]
    fn the_preview_shows_the_lines_that_change() {
        let edit = json!({"file_path": "a.py", "old_string": "x\ny\nz", "new_string": "x\nY\nz"});
        assert_eq!(
            describe("edit", Kind::Edit, &edit),
            "edit a.py\n  - y\n  + Y\n"
        );

        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("f.txt");
        let write = json!({"file_path": file.to_str().unwrap(), "content": "one\ntwo\n"});
        assert!(describe("write", Kind::Edit, &write).starts_with("create "));
        std::fs::write(&file, "one\n").unwrap();
        let text = describe("Write", Kind::Edit, &write);
        assert!(
            text.starts_with("overwrite ") && text.ends_with("\n  + two\n"),
            "{text}"
        );

        let long = "l\n".repeat(PREVIEW_LINES + 5);
        assert!(change("", &long).ends_with("  ... 5 more changed lines not shown\n"));
    }

    #[test]
    fn a_command_is_shown_whole_and_cannot_draw_on_the_screen() {
        let command = format!("echo {}\n\u{1b}[2Jrm \u{202e}x\r", "a".repeat(5000));
        let text = describe("bash", Kind::Command, &json!({ "command": command }));
        assert!(text.contains(&"a".repeat(5000)));
        assert!(text.contains("$ \u{fffd}[2Jrm \u{fffd}x\u{fffd}"), "{text}");
    }

    #[tokio::test]
    async fn a_refused_call_does_not_run_and_a_read_does() {
        let hook = hook(Changes::Deny, true);
        let spinner = ProgressBar::hidden();
        let write = json!({"file_path": "a", "content": "b"});
        let outcome = in_foreground(&spinner, hook.pre_tool("write", &write)).await;
        assert!(matches!(outcome, HookOutcome::Blocked(_)));
        let outcome = in_foreground(&spinner, hook.pre_tool("read", &json!({}))).await;
        assert!(matches!(outcome, HookOutcome::Allow));
    }
}
