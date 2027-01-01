# Third-party notices

PUNI (`nanobot-rs`) adapts designs and code from these projects. Their
licences apply to the parts named here.

## aizen

- Source: https://github.com/talmetis-labs/aizen (studied at commit 6ff177a, release 0.7.13, and 2adb3a1, release 0.7.14)
- Licence: Apache License 2.0. Copyright 2026 Aizen authors.
- "Aizen" is a trademark of the Aizen authors; PUNI is not Aizen and does not
  use its name or logo except to refer to the Aizen gateway service and CLI.
- Adapted, with changes, in `crates/punibot-core/src/`:
  - `coding/verify.rs`: the verify gate (check after edits, "toolchain missing"
    is not a failure, cargo error shaping).
  - `coding/progress.rs` (was `loop_guard.rs`): repeated tool-call detection;
    since December 17, 2026 judged by results, see the next section.
  - `coding/commands.rs`: custom slash commands (`$ARGUMENTS`, `$1`…`$9`,
    `@path`, `` !`cmd` ``).
  - `coding/project.rs`: instruction files read from the repository root down.
  - `coding/foreign/` (was `foreign.rs`): importing Claude Code and Codex
    transcripts and repairing their tool-call history (three bugs of the
    original fixed). The other sources there (MiniMax Agent, Aizen, pi, Qoder,
    OpenCode, Kilo, Grok CLI, WorkBuddy/CodeBuddy, Qwen Code, Gemini CLI,
    Antigravity) were written for PUNI from the files those programs keep on
    the user's computer and their public documentation; no code was copied.
  - `coding/approval.rs`: approval modes and the read-only shell command rules.
  - `coding/code_search.rs`: identifier tokenizer, symbol chunking and BM25 ranking.
  - `coding/lsp.rs`: the LSP tool set (definition, references, hover, symbols,
    diagnostics) and server table.
  - `coding/hooks.rs`: pre/post tool and stop hooks (JSON on stdin, exit 2 or
    `decision: deny` blocks, context appended to the result).
  - `oauth.rs`: single-flight token refresh, the callback listener, device-code
    polling rules.
  - `oauth_aizen.rs`: Aizen gateway device pairing (`/v1/device/*`,
    `/v1/gateway/config`).
  - `context_condense.rs` (0.7.14, `agent/compact/automatic.rs` and
    `extract.rs`): folding old tool exchanges into short local records and
    excerpting long old replies, without a model call.
  - `context.rs::push_tool_images` (0.7.14): not re-sending an image already in
    the request and keeping pixels only in the newest image messages.
- Changes: rewritten for PUNI's runtime (Tokio, egui GUI, its tool and event
  model); behaviour differs where noted in each module's doc comment.
- Release 0.7.14 (2adb3a1, one commit over 0.7.13), reviewed change by change:
  - Compacting older tool exchanges locally, excerpting long old replies:
    adopted (`context_condense.rs`).
  - Not re-sending repeated image payloads: adopted for tool images
    (`context::push_tool_images`); its reference-image registry and Desktop
    "restored handles" path have no counterpart in PUNI.
  - Case-insensitive finish reasons, `end_turn` as a normal stop: adopted
    (`providers::normalize_finish`).
  - Intent routing and browser tool choice for Computer Use: not adopted,
    PUNI has no Computer Use surface.
  - Memory retrieval, persona-bound post-turn learning, the Mnemos recall
    filter and the memory-model `LearningUnavailable` errors: not adopted,
    they serve Aizen's persona and Mnemos plugin, which PUNI does not have.
  - Private bot topics, title changes, recoverable deletion, verified Desktop
    jobs and worktrees: not adopted, they belong to Aizen's bot plugin and
    Desktop app.
  - New `aizen agent` flags (`--desktop-workspace-only` and others): additions
    only; the arguments PUNI passes (`cli_agents.rs`) are unchanged.

## Agent CLIs studied on December 16, 2026

The agent loop, the tools, skills, memory and the questions to the user were
reworked after reading the sources or the public documentation of about forty
agents. The code and the wording are PUNI's own; the ideas and numbers named
here come from these projects:

| Project | Licence | What PUNI took up |
|---|---|---|
| openai/codex | Apache-2.0 | patch envelope and hunk matching (`tools/patch.rs`), unified exec sessions, what a checkpoint of the conversation keeps, prompt-cache key |
| just-every/code (Every Code) | Apache-2.0 | background commands that report when they end |
| google-gemini/gemini-cli, QwenLM/qwen-code | Apache-2.0 | recovery from loops, masking of old tool output, plan mode with an approved plan file, questions with options |
| block/goose | Apache-2.0 | repetition checks, read-only judgement of tools, final check of a goal |
| antinomyhq/forge | Apache-2.0 | repair of tool arguments, doom-loop reminders |
| mistralai/mistral-vibe | Apache-2.0 | asking once more whether everything is done, notes of the app in their own lane |
| MoonshotAI/kimi-cli, cline/cline, letta-ai/letta-code, vinhnx/vtcode | Apache-2.0 | context budgets, read-before-write, memory blocks, reflection on a chat that went quiet |
| sst/opencode, Kilo-Org/kilocode | MIT | edits that tolerate wrong whitespace, output kept in files, pruning, per-agent permissions |
| NousResearch/hermes-agent | MIT | shape and limits of the `memory` tool, review of a chat by cheap signals, titles, full-text search of chats, quiet scheduled runs |
| openclaw/openclaw | MIT | repetition of streamed text, transcript repair, skill lists that fit a budget, prompts of unattended runs |
| can1357/oh-my-pi, badlogic/pi-mono | MIT | rules told when their files are touched, secrets that are masked |
| OpenHands SDK, gptme, SWE-agent/mini-swe-agent, bytedance/trae-agent, plandex | MIT | stuck detection, stop conditions, verification after edits |
| obra/superpowers | MIT | how a review and a debugging session are laid out (built-in skills) |
| Aider-AI/aider | Apache-2.0 | errors right after an edit, only new ones |

Claude Code, Copilot CLI, Cursor, Amp, Droid, Warp and others were studied
through their public documentation only. Crush (FSL) and the `engine/` and
`proxy/` parts of rtk (BUSL) were looked at, and nothing of them was taken.
The papers "Meta-Harness" and "Agentic Harness Engineering" gave measured
effects of single rules.

## Interfaces studied on December 18, 2026

The chat view, its motion and the shortcuts were reworked after reading the
source code or the design notes of these projects (found through a list of
open-source motion libraries for agents, and the desktop apps of Claude,
ChatGPT/Codex, Gemini, z.ai, WorkBuddy, Qoder, Trae, Kimi and Manus). Only
ideas and numbers were taken; the code is PUNI's own, drawn with egui.

| Project | What PUNI took up |
|---|---|
| flohoeller/affectui (MIT) | one motion per area, tool groups that say what was done, folds and their timing, a quiet message action bar |
| motiondivision/motion, juliangarnier/anime, franciscop/ola, jeremyckahn/shifty | ease-out curves, reduced motion that keeps colour fades and drops movement |
| assistant-ui, vercel/ai (smoothStream), vercel/streamdown (remend) | streamed words paced by the backlog (200 characters a second at least, a quarter second to catch up), half-written markdown held back or closed (`md_tail.rs`) |
| openai/codex (TUI) | the light that passes over a status label and rests, "Worked for …" at the end of a turn, a clock that leaves out the wait for the user |
| sst/opencode, Cherry Studio, Cline, Jan, Chatbox, LibreChat | shimmer at a steady speed, no indicator for waits under half a second, step durations only when they say something, diffs drawn like a review |
| stackblitz-labs/use-stick-to-bottom, LobeHub | following the end of a growing chat until the user scrolls away, a "jump to latest" button with a count |
| zai-org/ZCode (design notes) | a group of steps that narrates the current step, then sums it up by kind; "finished while you were away" marks |
| zed-industries/zed, block/goose | the state of a step on its icon, not in a spinner after it |
| Emil Kowalski, Rauno Freiberg, Vercel Web Interface Guidelines, Apple HIG, Material 3, Fluent | timing by how often a thing is used, nothing animated on a key press, concentric corners, layered shadows, contrast of small grey text and orange buttons |

## Rule enforcement studied on December 18, 2026

The owner's rules (Settings → Rules, `punibot-core/src/rules.rs`) follow how
these vendors and papers make models keep to a policy. Only ideas were taken;
the code and the wording are PUNI's own, and none of their services is called.
The table tells where the first version came from: since December 22, 2026 (see
below) no separate call to a model checks answers or actions any more.

| Source | What PUNI took up |
|---|---|
| OpenAI Model Spec (chain of command), "The Instruction Hierarchy" (Wallace et al., 2024), GPT-4.1 and GPT-5 prompting guides | rules in the system prompt, the order of precedence spelled out, text from outside without authority, instructions at the start and a reminder at the end, no contradicting rules |
| Anthropic prompting guides, Claude Code (CLAUDE.md as a reminder that overrides), Constitutional Classifiers | the reminder behind every message, judging an answer together with its request |
| AWS Bedrock Guardrails (word filters, Automated Reasoning checks) | forbidden phrases found without a model; findings with the rule that was broken, fed back for a rewrite in a few rounds |
| NVIDIA NeMo Guardrails (self-check output rail), Guardrails AI (validators with reask, refrain) | a separate call that checks every answer before it is shown; rewrite, then show with a warning or refuse |
| Claude Code (CLAUDE.md, PreToolUse hooks, deny rules), OpenAI Codex (AGENTS.md skipped in untrusted projects, `.rules` with forbidden decisions), Cursor and Windsurf rules, Kiro steering, Gemini CLI (policy engine, fingerprinted project hooks), the "Rules File Backdoor" report by Pillar Security | rules in `RULES.md` files with one rule per heading, a project's file only after the owner approved its text, hidden characters taken out, forbidden commands, paths and phrases refused in code before a call runs, a separate check of the actions of a round |
| Anthropic's tool search tool and Claude Code's deferred tools, OpenAI's `tool_search`, Cursor's dynamic context discovery | rarely used tools held back behind `tool_search` and called by name or through `call_tool`, the tool list unchanged within a turn |
| DeepSeek thinking mode documentation | `thinking: disabled` for calls behind the scenes, which "low" does not turn off |
| Liu et al. "Lost in the Middle" (2023), Li et al. on instruction drift (2024), IFScale (2025), RuLES (Mu et al., 2023), IFEval (Zhou et al., 2023), Huang et al. on self-correction (2023) | reminders against drift, few short checkable rules, feedback from outside the model instead of asking it to look again |

## Long-term memory & token optimization studied on December 20, 2026

PUNI's three-tier long-term memory (`punibot-core/src/memory.rs`,
`memory/vault.rs`, `memory/learn.rs`) draws on ideas and public design patterns
from these projects. Only ideas were taken; the code and wording are PUNI's own,
no code was copied, and none of their services is called.

| Source | Licence | What PUNI took up |
|---|---|---|
| Letta / MemGPT (`letta-ai/letta`) | Apache-2.0 | tiered Core (`USER.md` / `MEMORY.md`) vs. Archival paging (`memory/vault.sqlite3`) |
| Zep / Graphiti (`getzep/graphiti`) | Apache-2.0 | bi-temporal validity (`valid_from`, `valid_until`, `superseded_by`) for non-destructive updates and history |
| Mem0 (`mem0ai/mem0`) | Apache-2.0 | deduplication and structured memory updates |
| SimpleMem (`aiming-lab/SimpleMem`) | MIT | lightweight semantic compression and low-token retrieval |
| OpenViking (`volcengine/OpenViking`), MemPalace (`MemPalace/mempalace`), local SQLite FTS5 / BM25 & prompt-caching patterns | AGPL-3.0 (OpenViking), MIT (MemPalace) — ideas only, no code copied | zero-API-cost local indexing, tiered retrieval, and cache-stable injection (recall kept out of the static system prompt) |

## Harness rule enforcement studied on December 20, 2026

PUNI's upgraded 6-layer `RULES.md` harness (`punibot-core/src/rules.rs`,
`agent.rs`, `context_condense.rs`, `punibot-app/src/rules_page.rs`; reworked on
December 22, 2026, see below: the `<system-reminder>` envelopes and the semantic
check by a model are gone) draws on these public design patterns. Only
ideas were taken; the code and wording are PUNI's own, no code was copied, and
none of their services is called.

| Source | What PUNI took up |
|---|---|
| Claude Code | `<system-reminder>` envelopes for dynamic rule re-anchoring and post-compaction re-injection |
| OpenAI Codex | explicit 5-level Instruction Hierarchy ordering owner rules, approved project rules, user requests, project instructions/skills, and external data |
| Cursor | `.mdc`-style glob-scoped rules (`Paths:` / `Đường dẫn:`) activated when matching files are touched |
| WorkBuddy / ZCode | structured harness envelopes separating active policy reminders and violation re-quotes from conversation history |
| Guardrails AI, NVIDIA NeMo Guardrails | deterministic, zero-LLM output validators (`Required:` / `Bắt buộc:`, `Format:` / `Định dạng:`) run before semantic checks |

## Tool calls, shell, loop and rules reworked on December 22, 2026

The tools, the choice of the shell, the turn loop, the reading of tool calls
from DeepSeek models and the enforcement of `RULES.md` were reworked after
reading the sources or the public documentation of the projects below. Only
ideas were taken; the code and the wording are PUNI's own, no code was copied,
and none of their services is called.

| Source | Licence | What PUNI took up |
|---|---|---|
| deepseek-ai/deepseek-harness, DeepSeek API documentation, the DeepSeek-V4.1-Flash model cards | MIT | what is absolute is code in front of a tool, not a model that judges; few plain tools; thoughts of earlier turns sent back; nothing changed that was sent once (context cache); the spelling of tool calls in the model's own markup |
| Claude Code (documentation of hooks, permissions and memory) | documentation only | the line between what is enforced and what is only told; a call refused with the way that is open |
| openai/codex | Apache-2.0 | a command judged as the shell will run it; partial results of a patch |
| google-gemini/gemini-cli, QwenLM/qwen-code, cline/cline | Apache-2.0 | arguments in the shape of other CLIs, edits that say what was found instead |
| earendil-works/pi | MIT | long scripts for Git Bash go through a file |
| anomalyco/opencode | MIT | `GIT_EDITOR` for commands nobody sits in front of |
| MoonshotAI/kimi-cli | Apache-2.0 | Git Bash as the default shell on Windows |
| SWE-agent/mini-swe-agent | MIT | how much a strong shell alone brings |
| ContextCov (arXiv:2603.00822), arXiv:2609.19969, arXiv:2612.05657, IFScale (arXiv:2507.11538) | papers | sentences of instruction files turned into checks in code, reminders that are only added at the end |

## PUNI Crew (December 21, 2026)

- **`y5ez3g/facadecode`** (https://github.com/y5ez3g/facadecode) — Licence: MIT License.
  Used as the underlying PTY engine runtime (release `v0.1.1`) powering PUNI Crew's parallel coding CLI sessions, live terminal viewer, and SSH remote nodes (`crates/punibot-core/src/crew.rs`, `crates/punibot-app/src/crew_page.rs`, `/crew` command). Runtime binaries are downloaded separately or placed alongside the app in `crew-runtime/` and are not vendored into this repository.
- **`talmetis-labs/aizen`** (https://github.com/talmetis-labs/aizen) — Licence: Apache License 2.0.
  First-class Aizen CLI integration inside PUNI Crew (Radar CLI detection, quick installer, and automatic registration). "Aizen" is a trademark of the Aizen authors; PUNI is not Aizen.

## PUNI Remote (December 27, 2026)

The server (`crates/punibot-core/src/remote/`) and the Android app
(`PUNI-Remote-<version>.apk` on the release page) are PUNI's own work. The app is
linked with AndroidX, Jetpack Compose and CameraX (The Android Open Source
Project), Kotlin, kotlinx.coroutines and kotlinx.serialization (JetBrains),
OkHttp and Okio (Square) and ZXing core, under the Apache License 2.0
(text: `THIRD_PARTY_LICENSES/aizen-Apache-2.0.txt`). CameraX contains libyuv
(The LibYuv Project Authors, BSD 3-Clause,
`THIRD_PARTY_LICENSES/libyuv-BSD-3-Clause.txt`), OkHttp contains data of the
Public Suffix List (https://publicsuffix.org/list/, MPL 2.0). The app carries the
Phosphor icon font (MIT, `THIRD_PARTY_LICENSES/phosphor-icons-MIT.txt`). The same
texts are inside the APK, in `assets/licenses/`.

The server uses the crates `rcgen` and `rustls-pki-types` (MIT OR Apache-2.0).

## Time zones (December 30, 2026)

The table of Windows time zone names in `island-daozai/src/mail.rs` follows the public mapping of Unicode CLDR (`windowsZones`, https://github.com/unicode-org/cldr, Unicode License v3). It was written by hand; no file was copied.

## nanobot

- Source: https://github.com/HKUDS/nanobot (MIT). The provider registry, tool
  schemas and the first prompt templates and skills come from it (see
  CLAUDE.md); prompts and most skills have been rewritten since.

## xiaotang-daozai (岛仔)

- Source: https://github.com/Renly1994/xiaotang-daozai (MIT), vendored and
  patched in `island-daozai/` (see its LICENSE).
