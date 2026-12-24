---
name: debugging
description: >-
  Something fails, crashes or gives a wrong result and the cause is not plain: an error message, a red test,
  "bị lỗi", "không chạy", "sao nó lại…", "fix bug". Find the cause before changing anything.
---

# Debugging

Find the cause first, then change one thing. A repair for a cause you only suspect hides the fault or adds a second one.

## 1. See it fail
- Read the whole message: the first error, not the last; the file and line; the innermost frame that is the project's own code.
- Get one command that shows the fault every time (one test, one request, a short script with the input that fails). Run it and keep the exact output. Make it fast.
- It does not fail here? Compare version, input, user, folder, language, time zone and rights. Ask for the exact message or a screenshot instead of guessing.
- What changed last? `git` log and diff, a new package, an update, a setting.

## 2. Find the place
- Follow the wrong value back to where it was still right. Log what goes in and comes out at each step, all in one run, then halve the stretch.
- Compare with something similar that works. No difference is too small to count.
- Say the cause in one sentence: "X happens because line Y does Z." As long as you cannot name the line, go on looking.

## 3. Prove it, then repair it
- If the guess is right, what will you see? Test only that. One change at a time; take back what did not help.
- Repair it where the wrong value is made, not where it hurts. Search for the same mistake elsewhere.
- Run the command from step 1 again, then the tests around the change. A new test has to fail without the repair.
- Take out your log lines and scratch files.

## When it does not give way
- Two wrong guesses: write down what is known for certain, and read the source or the documentation of the part you trusted.
- Three repairs that did not hold: the design is the fault. Say so and propose what to change before you try a fourth.
- It comes and goes: think of order, timing, shared state, caches, leftovers of an earlier run. A sleep cures none of them.

## Traps on Windows
- The program that runs is not the one you built: `Get-Command name -All`, look at the file's time, end the old process.
- `exec` runs in Git Bash when it is installed, PowerShell syntax in PowerShell. PowerShell 5.1 reads a script without a byte order mark as ANSI, so accents break. For Python set `PYTHONUTF8=1`.
- "Being used by another process", "access denied": the program itself, an editor, OneDrive or the virus scanner holds the file.
- Paths with spaces and accents need quotes; over 260 characters many programs fail; a Linux server minds capitals, Windows does not.
- A port in use: `Get-NetTCPConnection -LocalPort 3000 -State Listen` shows the process.
- CRLF breaks shell scripts and some parsers.

## Tell in the end
The cause in a sentence, what was changed (`path:line`), how it was checked, and what else the same cause may touch.
