---
name: skill-creator
description: >-
  Write a new skill or improve one: "tạo skill", "viết skill cho việc này", "nhớ cách làm này thành skill",
  "make a skill out of this", "why does this skill never start".
---

# Writing a skill

A skill is a folder with a `SKILL.md`. Only its name and description are always in view; the text is opened when a task fits. It is worth writing for work that comes back and that has steps, traps or house rules a good model would not guess. For one fact or preference use memory instead.

## Where
- For every chat: `<agent workspace>\skills\<name>\SKILL.md` (the agent workspace is named in the system prompt). A chat that is "Giới hạn" (Restricted) and works in a project cannot write there: write the skill for that project, or ask the user to switch the chat to "Toàn quyền" (Full access) under the message field.
- For one project: `<project>\.agents\skills\<name>\SKILL.md`, which other CLIs read too.
- The folder has the skill's name: small letters, digits, hyphens, under 64 characters, best a verb and a thing (`export-invoices`).

## The file
```markdown
---
name: export-invoices
description: >-
  Export the month's invoices from the shop database to Excel. Use for "xuất hoá đơn", "invoice export", "báo cáo tháng".
---

# Exporting invoices
1. …
```
Optional fields: `argument-hint: "[month]"` (then `$ARGUMENTS`, `$1` … are filled in when the user types `/export-invoices 2026-11`), `paths: ["*.sql"]` (the files it is about), `disable-model-invocation: true` (only the user starts it), `always: true` (the whole text in every chat: costs room each time, for a few lines at most).

## How to write it
1. Take it from real work. Look at how the task was done in this chat or in the files: the commands that worked, what went wrong first, what the user corrected. Ask only for what you cannot find.
2. The description decides whether the skill is ever opened: what it does and when, with the words the user would say, in their language.
3. The text tells another agent what it does not know: order of steps, exact commands and paths, limits, how to check the result. No praise, no background, no "be careful". 25 to 70 lines are usually enough.
4. Fixed steps as fixed commands; where judgement is needed, say what matters and leave the way open.
5. Long reference material goes into its own file next to `SKILL.md` (`references/fields.md`), named in the text with when to read it. A script goes into `scripts/` when the same code would be written again each time; run it once before you rely on it. `${SKILL_DIR}` stands for the folder.
6. No keys or passwords: say where they are kept.

## Check it
1. `skill` with its name: is the text whole, are the files listed?
2. Do the task once by the text alone, as if you knew nothing else; repair what was missing.
3. It is listed from the next message on. `/skill` shows all, `/skill disable <name>` switches one off.

Does a skill never start? Its description lacks the user's words. Does it start too often? Say in the description what it is not for. After real use, correct the text at the place that misled you instead of adding another rule at the end.
