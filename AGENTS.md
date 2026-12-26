# AGENTS.md

Instructions for coding agents (Codex, Cursor, Gemini, Aider, Claude Code
and others) that work in this repository.

## Quick links

- Features, providers, serve API and configuration: [`README.md`](README.md)
- Development setup and commit style: [`CONTRIBUTING.md`](CONTRIBUTING.md)
- Security policy and threat-model caveats: [`SECURITY.md`](SECURITY.md)
- Deployment guide: [`deploy/SETUP.md`](deploy/SETUP.md)
- Release history: [`CHANGELOG.md`](CHANGELOG.md)

## Pre-commit gate

Every change must pass:

```
cargo build
cargo clippy --all-targets -- -D warnings
cargo test
cargo fmt --check
```

The bin uses `#![deny(warnings)]` and `#![deny(clippy::unwrap_used,
clippy::expect_used)]`, with a paired `#![cfg_attr(test, allow(...))]` for
test code only. Library / production code stays under the deny.

## Authorship

Do not add `Co-Authored-By` trailers or rewrite AI-tool authorship via
`.mailmap`. Commits are signed by the human who reviewed and pushed them; the
agent's involvement is a working detail, not a contributor.
