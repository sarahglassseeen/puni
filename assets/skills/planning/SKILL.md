---
name: planning
description: >-
  Break a large or unclear job into steps before starting it, or write a plan to hand over: "lên kế hoạch",
  "chia việc ra", "nên làm thế nào", a change over many files, a project, a trip, an event.
---

# Planning

A plan is worth its time when the job goes over many files or days, when there are several ways, or when somebody else carries it out. A small change needs none: do it.

1. Look at what is there first: code, files, an earlier try. Then say in your own words what is wanted and what it is for.
2. Ask only what changes the plan and cannot be looked up: all questions in one message, each with your suggestion. For the rest choose, and write down that you chose.
3. Put two or three ways side by side, a line each: effort, risk, what becomes harder later. Recommend one.
4. Write the plan:
   - The goal in one sentence, and how one will see that it is reached.
   - What is left out on purpose.
   - The steps. Each leaves things working and ends with a check. For code: the files, what changes in them, names others depend on, the command to run and what it has to print. For other work: the result, who or what it waits for, how long it takes.
   - The riskiest step as early as it can be. What cannot be undone, and what to do instead.
   - The three to five cases most likely to break it.
5. Hold it against the request, sentence by sentence. Is every part in a step? Take out steps nobody asked for.
6. Carry it out: the steps go into `todo_write`, one at a time, its check before the next. When things turn out differently, change the plan and say so.

Long work: keep a file with "done", "decided, and why" and "next". After a break trust it and `git`, not your memory.

## Traps
- Steps like "handle errors" or "test everything": name the errors, name the tests.
- Files and functions in the plan that nobody has opened.
- A plan longer than the work. One page is plenty; code only where it decides something.
- Durations without a reason. Say what they depend on.

## Plans outside code
A trip, an exam, a wedding, a budget: the same order. Goal, limits (money, dates, people), steps with dates, what has to be booked or bought first, what to do when something falls through. Look up prices, opening hours and timetables instead of remembering them. Offer reminders with `cron`.
