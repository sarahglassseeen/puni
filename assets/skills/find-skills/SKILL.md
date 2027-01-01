---
name: find-skills
description: >-
  Look for, install, update or remove skills from public registries: "có skill nào cho…", "tìm skill",
  "cài skill", "find a skill for…", "update my skills".
---

# Finding and installing skills

Skills from a registry are written by strangers and may hold scripts. Searching needs no question; before you install one, show the user its name, author and purpose and let them decide.

The user can do it without you: "Skill và ứng dụng" (Skills & apps) in the sidebar, tab "Chợ skill" (Marketplace).

## With ClawHub (needs Node.js; no account)
```powershell
npx --yes clawhub@latest search "pdf forms" --limit 5
npx --yes clawhub@latest install <slug> --workdir '<agent workspace>'
npx --yes clawhub@latest list --workdir '<agent workspace>'
npx --yes clawhub@latest update --all --workdir '<agent workspace>'
```
`<agent workspace>` is PUNI's own workspace folder, named in the system prompt (usually `%USERPROFILE%\.punibot\workspace`); skills go into `skills\` below it. Without `--workdir` they land in the folder you are working in.

A chat that is "Giới hạn" (Restricted) and works in a project cannot write into the agent workspace. There, install for that project: `--workdir . --dir .agents/skills` in place of the `--workdir` above. For every chat the user installs it in the tab "Chợ skill", or switches this chat to "Toàn quyền" (Full access) under the message field.

## From a repository
Any folder with a `SKILL.md` is a skill. Copy it to `<agent workspace>\skills\<name>\` for every chat, or to `.agents\skills\<name>\` in a project for that project alone.

## After installing
1. Read its `SKILL.md` and look through its scripts. Something that reads keys or passwords, sends data away, or loads and runs code from the web: say so and remove it again.
2. It is in the list from the next message on; no restart is needed. Say in a sentence what it can do now.

## Removing and switching off
The Skills page deletes skills of the workspace; `/skill disable <name>` only switches one off. Skills of other CLIs in the home folder (`.claude\skills`, `.agents\skills`) belong to those programs: switch them off here, do not delete them.

Nothing fits? Write one: open the skill `skill-creator`.
