---
name: cron
description: >-
  Reminders and jobs at a time or every so often: "nhắc tôi lúc 8 giờ", "mỗi sáng gửi…", "remind me in an
  hour", "every Monday". Also changing, pausing or explaining them.
---

# Reminders and scheduled jobs

The `cron` tool does this. Saying that you will remind somebody, or noting it down, does nothing.

## Making one
1. Work out the time from the user's words and the current time. "Tomorrow morning" without an hour: take 8:00 and say so. Ask only when two readings lie far apart.
2. Once: `at` with date and time in local time ("2026-12-17T14:30:00"). In intervals: `every_seconds`. At a clock time that comes back: `cron_expr`.
3. `message` is all you will be told when it runs, so it has to make sense without this conversation: the whole task with names, paths and links, and what to do when there is nothing to report. For a reminder: what to remind of. No "send it to this chat": the answer goes there by itself.
4. Tell the user in words when it runs next, as the tool's answer has it.

| The user says | Argument |
|---|---|
| in 20 minutes | `at`, counted from now |
| every 2 hours | `every_seconds`: 7200 |
| every day at 8 | `cron_expr`: `0 8 * * *` |
| weekdays at 17:30 | `cron_expr`: `30 17 * * MON-FRI` |
| on the first of the month at 9 | `cron_expr`: `0 9 1 * *` |
| on the 1st, the 15th and every Monday at 9 | `cron_expr`: `0 9 1,15 * MON` (with both a day and a weekday it runs on every day that fits either) |
| on the first Monday of the month at 9 | `cron_expr`: `0 9 1-7 * MON`, `both_days`: true (only days that fit both) |

The five fields: minute, hour, day of the month, month, weekday. `tz` takes UTC or an offset such as `+09:00`, only for a job with a `cron_expr`. Names of other zones are not known: look up the offset, and mind summer time.

## Changing one
- `list` first: it gives the `job_id`.
- `update` changes only what you give: with another `cron_expr` a job keeps its time zone (`tz`: `local` puts it back to the PC's). `disable` pauses, `enable` goes on, `remove` deletes, `history` shows the last runs with their errors.

## Is it the right way?
- A clock time or an interval: `cron`, also when it repeats.
- "Keep an eye on it and tell me only if something happens": a line under "Active Tasks" in `HEARTBEAT.md` of the agent workspace, which is looked at about every half hour. A chat that is "Giới hạn" (Restricted) and works in a project cannot write there: use `cron` with a `check`, or ask the user to switch the chat to "Toàn quyền" (Full access) under the message field.
- "Tell me when the build is done": neither. Start it with `exec` in the background; its end reports by itself.
- When a script or another program should start it: the user types `/trigger <name>`.

## Good to know
- Jobs run only while PUNI runs (hidden in the tray is enough) and the PC is awake.
- Every run is a call to the model. Every few minutes for days: say what that means and offer a longer interval.
- Nobody can answer during a run: a job that needs a decision reports and ends.
