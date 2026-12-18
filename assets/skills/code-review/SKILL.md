---
name: code-review
description: >-
  Review a diff, a commit, a pull request or a file for real faults before it goes in: "review code",
  "xem lại code", "kiểm tra giúp có lỗi gì không", "is this safe to merge".
---

# Code review

Look for what will go wrong, prove it in the code, leave out the rest.

1. Settle what is reviewed. Uncommitted work: `git` status, then diff, also with `staged`, and the new files. A branch: diff with `rev` "main...HEAD". A pull request: `gh pr view 12` and `gh pr diff 12`. Read what the change is for; otherwise you cannot see what is missing.
2. A change you made yourself, or a large one: let fresh eyes look as well. `spawn` with agent "review", the request and the range. Check what comes back before you pass it on.
3. Read the whole change once, then file by file with the code around it.
4. Ask of every piece:
   - Input that is empty, missing, huge, repeated or in another order; accents, paths with spaces?
   - An error half-way: what is written already, who is told, what stays open or locked?
   - Two at the same time, called twice, cancelled?
   - A changed signature, field, default, message or setting: is every place that uses it changed too? Search for it, also outside the diff.
   - What comes from outside and ends in SQL, a shell, HTML, a path or a log? Who may do this?
   - What exists already: old rows, old files, old settings?
   - Would the tests fail without the change?
5. Try to refute each finding: look for the check, the caller or the type that rules it out. Keep what survives with a case: "with X, Y happens".
6. Run the build and the tests of the changed part when you can.

## Not worth a line
Style, naming, formatting, what a linter says, old faults the change does not touch, "could be simpler" without a gain, missing tests nobody asked for.

## The answer
- First the verdict: good to go in, or what stands against it.
- Then the findings, the worst first: `path:line`, what goes wrong and when, the repair in a sentence. Three that count are worth more than twelve.
- Say how bad each is. Blocks: wrong result, lost data, a hole, a crash. Should be repaired: wrong in a case that will come. Minor: two at the most.
- What you did not check. Nothing found? Say so plainly, and what you looked at.

Change nothing unless asked. Asked for both: report first, then repair one finding after another, with the tests after each.
Write comments on GitHub only when the user wants them there.
