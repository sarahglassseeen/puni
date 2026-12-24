//! Coding-agent helpers, much of it modelled on the aizen CLI
//! (github.com/talmetis-labs/aizen, Apache-2.0) and on what Claude Code,
//! Codex and Gemini CLI have in common:
//!
//! - [`project`]: repository root, instruction files (AGENTS.md, CLAUDE.md,
//!   GEMINI.md …) and the project's quick check command.
//! - [`verify`]: the verify gate that runs that check and the tests of the
//!   edited files before a turn that edited code ends, and sends failures back
//!   for a fix round; [`check_output`] reads what checks print,
//!   [`check_commands`] knows which commands are checks, [`related_tests`]
//!   which tests belong to a file.
//! - [`after_edit`]: whether a file still parses, right after an edit.
//! - [`todo`]: the `todo_write` plan list.
//! - [`commands`]: custom slash commands (also those of other CLIs).
//! - [`code_search`]: ranked (BM25) search over the project's code.
//! - [`git`]: the read-only `git` tool.
//! - [`lsp`]: the `lsp` tool over installed language servers.
//! - [`nested`]: instructions for a part of the project, told when it is touched.
//! - [`progress`]: is the turn getting anywhere: repeated calls, the round limit.
//! - [`cli_agents`]: installed coding CLIs (Claude Code, Codex, Gemini CLI …),
//!   their sign-in state, and the `coding_agent` tool that hands them a task
//!   (headless JSON modes, or [`acp`] for Antigravity, Kiro, Kimi, Droid).
//! - [`approval`]: asking the user before shell commands, file changes and coding CLIs
//!   ([`approval_vi`]: those questions in Vietnamese).
//! - [`command_risk`]: what a shell command does: only looks, changes, destroys;
//!   [`command_runs`] lists the commands a line runs, [`launchers`] knows the
//!   programs that start another one (`npx x`), [`command_files`] what a command
//!   does to which files.
//! - [`checkpoint`]: file snapshots before the agent's edits, for `/rewind`.
//! - [`hooks`]: the user's commands before/after tool calls and at the end of a turn.
//! - [`foreign`]: importing Claude Code and Codex conversations.

pub mod acp;
pub mod after_edit;
pub mod approval;
pub mod approval_vi;
pub mod check_commands;
pub mod check_output;
pub mod checkpoint;
pub mod claims;
pub mod cli_agents;
pub mod code_search;
pub mod command_files;
pub mod command_risk;
pub mod command_runs;
pub mod commands;
pub mod foreign;
pub mod git;
pub mod hooks;
pub mod launchers;
pub mod nested;
pub mod progress;
pub mod lsp;
pub mod project;
pub mod project_commands;
pub mod related_tests;
pub mod todo;
pub mod verify;
