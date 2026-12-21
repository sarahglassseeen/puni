---
name: crew
description: Coordinate PUNI Crew — a team of coding CLI agents (Aizen + 12 CLIs) using the native built-in `crew` tool, Crew Blueprints (`build-review`, `parallel-worktree`), Arena / Consensus mode, git worktrees, and remote SSH nodes. Use for `/crew run`, `/crew squad`, `/crew arena`, multi-agent parallel coding or review, "đội agent", or supervising running crew members.
---

# PUNI Crew

PUNI Crew runs coding CLI agents in persistent local or remote SSH terminal sessions through the native built-in `crew` tool. It supports **Aizen** plus 12 CLIs: `claude`, `codex`, `agy`, `opencode`, `qoder`, `kiro-cli`, `copilot`, `pi`, `omp`, `muse`, `grok`, and `devin`. Mutating actions remain governed by `RULES.md`.

## Native `crew` Tool Actions

| Action | Purpose |
| --- | --- |
| `status` | Inspect PUNI Crew runtime installation, running state, version, home, and member count. |
| `list` | List active and known crew members, IDs/references, CLI types, nodes, and workdirs. |
| `clis` | Check whether Aizen and the 12 supported coding CLIs are installed and where. |
| `start` | Launch a member (`cli`, optional `name`, `workdir`, git `worktree`, or remote `machine`). |
| `stop` | Stop one member (`target`) or all members (`all=true`). |
| `resume` | Resume a stopped member by `target`. |
| `screen` | Snapshot recent terminal lines (`target`, optional `lines`) when a member is blocked or silent. |
| `send` | Send structured task instructions to a member's inbox (`target`, `text`). |
| `type` | Type literal text into a member's terminal (`target`, `text`, optional `enter`). |
| `blueprint` | Launch a coordinated preset (`build-review`, `parallel-worktree`, or `arena`) with a `task`. |
| `mesh_list` | List configured remote SSH nodes. |
| `mesh_add` | Register a remote SSH node (`ssh_args`). |
| `mesh_connect` | Connect to a remote SSH node (`ssh_args`). |

## Blueprints & Arena Mode

- **`build-review`**: pairs a `builder` and a distinct `reviewer` (for example `claude` + `aizen` or `codex`) so edits are implemented and reviewed cleanly without overwriting each other.
- **`parallel-worktree`**: launches `worker-a` and `worker-b` on separate git `worktree` branches when the working directory is a git repo so concurrent edits never collide.
- **`arena`** (Consensus mode): launches 2–3 distinct installed CLIs (`arena-<cli>`) independently on the same problem, then compares trade-offs and synthesizes the strongest consensus.

## Recommended Workflow

1. **Inspect first**: call `crew(action="list")` and `crew(action="clis")` before spawning to reuse healthy members and avoid duplicate names.
2. **Isolate parallel writers**: when 2+ members edit the same git repository concurrently, always assign separate `worktree` branches.
3. **Deliver clear briefs**: send exact scope, verification steps, and reporting instructions with `send`. For `aizen` custom PTY sessions, fall back to `type` with `enter=true` if inbox delivery is unsupported.
4. **Avoid busy-polling**: call `screen` only when a member looks stuck, idle unexpectedly, or waiting on confirmation. Ask the user before confirming sensitive permission or trust prompts.
5. **Clean shutdown**: once results are reviewed and verified, summarize each member's contribution and stop temporary members with `crew(action="stop", target=...)`.

## Slash Commands (EN / VI)

- `/crew` or `/crew status` — runtime status & installed CLIs (0 tokens)
- `/crew list [--local]` | `/crew clis`
- `/crew start <cli> [--name N] [--workdir W] [--worktree B] [--machine M]` | `/crew stop <id|all>` | `/crew resume <id>`
- `/crew screen <id> [lines]` | `/crew send <id> <msg>` | `/crew type <id> <text>`
- `/crew mesh [list|add <ssh...>|connect <ssh...>]`
- `/crew install [runtime|aizen]` | `/crew on` (`bật`) | `/crew off` (`tắt`)
- `/crew run <task>` (`chạy <việc>`) — orchestrate with the native `crew` tool
- `/crew squad <build-review|parallel-worktree|arena> <task>` | `/crew arena <task>` — launch a blueprint or Arena / Consensus workflow
