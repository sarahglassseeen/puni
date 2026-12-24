---
name: puni-guide
description: >-
  Questions about PUNI itself: what it can do, where a setting, key, file or command is, why something in it does
  not work. "cài đặt ở đâu", "PUNI làm được gì", "thêm API key", "đổi model", "đặt quy tắc cho PUNI", "how do I connect Telegram to you".
---

# PUNI: where things are

PUNI is a Windows desktop assistant in one program, `PUNI.exe`. Closing the window keeps it running in the tray; only Quit in the tray menu ends it. For the version and what is running now, use the `my` tool instead of this page.

## In the window
- Sidebar: Chat mới (New chat, Ctrl+N), Tìm chat (Search, Ctrl+K), Tự động hoá (Automations), Skill và ứng dụng (Skills & apps), Thống kê (Usage), Kênh chat (Channels); at the bottom Cài đặt (Settings), archive, light/dark, the mascot.
- Under the message box: the model, how hard it thinks (Suy luận), when to ask before acting, the working folder. `+` attaches files, the microphone takes speech.
- Typing `/` lists the commands; `/help` explains them. `!command` runs a command in the working folder (in Git Bash when it is installed, PowerShell syntax in PowerShell).

## Settings, by section
| Wish | Section |
|---|---|
| language, look, start with Windows, Dynamic Island, import from nanobot | Chung (General) |
| which model answers, models of a provider and their limits, API keys, addresses, signing in with ChatGPT, Codex, Copilot, Aizen | Nhà cung cấp (Providers) |
| what PUNI must always or never do (`RULES.md`) | Quy tắc (Rules) |
| Telegram, Discord, Slack, WhatsApp, e-mail … | Kênh chat (Channels) |
| more tools through MCP servers | MCP |
| extension packs | Plugin (Plugins) |
| checks after edits, asking before acting, other coding CLIs | Lập trình (Coding) |
| reading aloud, "Hey PUNI", microphone | Giọng nói (Voice) |
| an OpenAI-compatible address for other programs | API server |

Claude and Google subscriptions work only through their own programs (Claude Code, Gemini CLI): `/agents` shows what is installed and signed in.

## Rules
The user writes them in Settings, Rules (`RULES.md`); no chat may change them. Every `## ` heading is a rule. Plain firm sentences count ("Không bao giờ chạy git push.", "Giảm giá tối đa 10%."), and so do lines such as `Cấm lệnh: git push`, `Cấm sửa: *.xlsx`, `Hỏi trước: git commit`, `Trước khi xong: npm run lint`. The page says for each line whether PUNI holds it itself (Tự chặn), in part (Một phần) or only tells the AI (Nhắc AI), and has a field to try a sentence or a command; `/rules kiểm tra <answer or command>` does the same in the chat. Checking them costs no request to a model; an answer that breaks one may be written again (once, unless the user set another number there), and a check named in `Trước khi xong` that fails sends the work back to be repaired, twice at most. A project's own `RULES.md` counts only after the user has approved it on that page. When a rule stops a step, say which rule it was; only the user can change it.

## Files
Everything is in `%USERPROFILE%\.punibot\`:
- `config.json`: all settings, also the few without a switch. Keys stand in it in plain text: never print it whole, and do not read the folder `auth\`.
- `workspace\`: the agent's own folder. `SOUL.md` (how the agent behaves), `USER.md` (about the user), `AGENTS.md` (standing rules), `HEARTBEAT.md` (things to look at about every half hour), `memory\MEMORY.md`, `skills\`, `cron\jobs.json` (`jobs.puni.json` when the folder is shared with nanobot), `prompts\`.
- `sessions\default\sessions.sqlite3`: the chats. `media\`: received and generated files. `checkpoints\`: files as they were before edits (`/rewind`). `commands\`: own slash commands as Markdown files.

Changes to `config.json` made by hand count after `/restart`. Do not edit it while the Settings page is open: saving there writes its own fields.

## When something does not work
- No answer, or an error from the model: the message names the cause. Key refused, model unknown: Providers, there pick it from the list. Limit used up: another model, or wait.
- A tool is missing: it may be behind an MCP server that is not connected (Settings, MCP shows why), or switched off in `config.json` under `tools`.
- A step was refused, or an answer was changed or taken back: the notice names the rule (Settings, Rules). What a command made or changed against a rule lies in `put-aside\`.
- A reminder did not come: PUNI must be running and the PC awake; `cron` with `history` shows the last runs.
- The microphone is refused: Windows privacy settings, or an antivirus that asks about each new program.
- A channel says nothing: its status and error are on the Channels page; strangers get a pairing code that has to be approved there.

Say the place in the user's language ("Cài đặt, mục Nhà cung cấp"). What is not on this page: look at the real setting or file, or say that you do not know. Never invent a menu.
