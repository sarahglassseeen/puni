---
name: facade
description: Coordinate a team of coding CLI agents (Claude Code, Codex, Antigravity, OpenCode, Kiro, Copilot, Pi, Grok, Devin, etc.) in parallel PTYs via Facade Code MCP tools, git worktrees, and SSH Mesh. Use when the user asks for `/facade run`, `/team run`, multi-agent parallel coding/review, "đội agent", "chạy song song nhiều agent", or supervising running Facade agents.
---

# Facade Code (Đội Agent / Agent Team)

Facade Code runs coding CLI agents in persistent local or SSH-connected PTYs. When enabled and `facade-mcp.exe` is installed, PUNI automatically connects the `facade` MCP server (8 tools prefixed with `mcp_facade_`). All `mcp_facade_*` calls remain governed by `RULES.md`.

## 8 MCP Tools

| Tool | Purpose |
| --- | --- |
| `mcp_facade_start_agent` | Launch a CLI agent (`claude`, `codex`, `agy`, `opencode`, `qoder`, `kiro-cli`, `copilot`, `pi`, `omp`, `muse`, `grok`, `devin`). Pass a descriptive name, working directory, optional git `worktree` branch, or SSH `machine`. |
| `mcp_facade_list_agents` | List known agents, states, IDs/references, CLI types, machines, and workdirs. |
| `mcp_facade_stop_agent` | Stop one finished/stuck agent (or clean up your team after work completes). |
| `mcp_facade_send_message` | Send structured peer/coordinator instructions to an agent's inbox. |
| `mcp_facade_read_messages` | Read inbox messages sent by teammate agents (prefer over scraping terminals). |
| `mcp_facade_read_screen` | Snapshot recent PTY output when an agent is blocked, prompting, or silent. |
| `mcp_facade_type_text` | Type literal text into an interactive CLI prompt (for dialogs or REPL input). |
| `mcp_facade_press_keys` | Send control keys (e.g. Enter, Escape, Ctrl+C, arrows) to unblock a prompt. |

## Recommended Workflow

1. **Check before spawning**: call `mcp_facade_list_agents` first to reuse healthy idle agents or avoid duplicate names.
2. **Isolate parallel edits with git worktrees**: whenever 2+ agents edit the same repo concurrently, assign separate `worktree` branches (one writer per branch/module). Never point two coding agents at the same uncommitted working tree.
3. **Brief clearly**: tell each agent via `mcp_facade_send_message` (or initial prompt) its exact files, constraints, test command, and how to report back.
4. **Use SSH Mesh deliberately**: pass `machine` only for remote machines already configured and connected (check `/facade machines` or Settings → Đội Agent).
5. **Avoid busy-polling**: do NOT call `mcp_facade_read_screen` or `mcp_facade_list_agents` in tight loops. Check `mcp_facade_read_messages` between meaningful work steps, and only read a screen when an agent appears idle, stuck, or awaiting confirmation.
6. **Handle Windows prompts carefully**: if an agent stalls on a trust/permission/login prompt in ConPTY, inspect with `mcp_facade_read_screen` and ask the user before confirming sensitive permissions; do not bypass approvals.
7. **Clean shutdown**: once results are reviewed/merged and verified, summarize what each agent produced and call `mcp_facade_stop_agent` for temporary teammates you spawned (keep agents the user asked to leave running).

## Slash Commands (VI / EN)

- `/facade` or `/team` — status & quick guide (0 tokens)
- `/facade list` | `/facade start <cli> [--name N] [--worktree B] [--machine M]` | `/facade stop <id|all>` | `/facade resume <id>`
- `/facade screen <id> [lines]` | `/facade send <id> <msg>` | `/facade type <id> <text>`
- `/facade machines` | `/facade machine add <name> <ssh...>` | `/facade machine connect <name>`
- `/facade on` (`bật`) | `/facade off` (`tắt`) | `/facade install` (`cài đặt`)
- `/facade run <task>` / `/team run <task>` (`chạy <việc>`) — asks PUNI to orchestrate the task with this skill and the 8 MCP tools.

## Troubleshooting

- If `mcp_facade_*` tools are missing, run `/facade` to check installation, `/facade on` to enable auto-registration, or `/facade install` (downloads & SHA-256 verifies official `v0.1.1`).
- Never set or forward `FACADE_AGENT` when running `facade.exe` directly from PUNI; keep `~/.facade` shared with the IDE unless a custom `FACADE_HOME` is configured.
