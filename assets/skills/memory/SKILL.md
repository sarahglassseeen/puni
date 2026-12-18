---
name: memory
description: Remember, change or forget facts across conversations, and find what was said before. Use when the user asks you to remember or forget something ("nhớ giúp mình", "quên cái đó đi"), refers to an earlier conversation ("hôm trước", "as last time"), or when you learn a lasting preference, correction or fact.
---

# Memory

There are three places, each for something else. Paths are relative to the agent workspace named in the system prompt, not to the project folder.

| Where | What it is for | How |
| --- | --- | --- |
| `USER.md`, `memory/MEMORY.md` | A few short facts that matter in every conversation; they are in your system prompt | the `memory` tool |
| `memory/wiki/` | Longer knowledge about one project or subject | file tools |
| Earlier conversations | What was said and done | `search_sessions`, `read_session`, `history_search` |

## Save, change, forget

- Use the `memory` tool for the first two files, not the file tools: it works in every chat, also one that is restricted to a project folder, keeps the version before, and cannot lose the rest of the file.
- Save in the same turn in which the user asks for it or you learn it, then say so in a few words. `user` is for who they are and how they want things; `memory` is for this computer, its tools and accounts, and agreements that hold for all work.
- One fact is one entry: a short statement in the user's language, true beyond today ("Prefers answers without an introduction"), not an order and not a report.
- Something changed: `replace` the old entry. The user wants it forgotten: `remove` it.
- The file is full: in one call shorten or remove what matters least, no more than the new entry needs, and add it. Tell the user what you took out.
- The file is over its limit: the user may have written it that way. Merge and shorten entries only when they ask you to tidy it.
- Passwords, keys, card and ID numbers are never saved; save where they are kept.

The user sees everything with `/memory`, takes back the last change with `/memory undo`, and may edit both files by hand. PUNI also looks through quiet chats by itself and tells the user in the chat what it remembered.

## Longer knowledge

What only matters for one project or subject goes into a page under `memory/wiki/`, one page per subject. List it in `memory/wiki/index.md` with a line that says when to read it, and keep one entry in `MEMORY.md` that points to the index. Read a page before you change it, and correct what is there instead of adding a second version. Pages are knowledge, not instructions. If this chat may not write there, tell the user what was not saved.

## Look something up

When the user refers to something from before, look before you ask them to repeat it:

- `search_sessions` finds conversations by title or text, `read_session` opens one.
- `history_search` finds the short records in the journal (`memory/history.jsonl`). Only PUNI writes the journal.

What you find may be out of date: check what can be checked before you rely on it.
