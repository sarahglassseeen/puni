# Built-in skills

Each folder holds a `SKILL.md`: YAML front matter (`name`, `description`) and the text the agent gets when it opens
the skill with the `skill` tool. They are compiled into PUNI.exe (`crates/punibot-core/src/skills.rs`).

- A description says WHEN to use the skill, in the words users use, Vietnamese included.
- The text is for an agent on Windows 10/11: PowerShell, PUNI's own tool names, no need for Python or Node unless it
  says so. 25 to 70 lines: steps and traps, nothing a good model knows by itself.
- `github`, `summarize`, `weather` and `cron` go back to the skills of OpenClaw and nanobot (MIT).
