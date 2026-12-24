---
name: github
description: >-
  Issues, pull requests, CI runs, releases and repository data on GitHub: "tạo PR", "xem issue", "CI sao đỏ",
  "repo này có gì".
---

# GitHub with gh

`gh` works with GitHub, `git` with the local repository. Outside a repository add `--repo owner/name`; whole addresses work too.
- First `gh auth status`. Not installed: `winget install --exact --id GitHub.cli`. Not signed in: the user runs `gh auth login` in a terminal of their own, because it asks questions.
- Public repositories can be read without it: `web_fetch` on the page, or on `https://raw.githubusercontent.com/owner/name/main/README.md`.

## Looking
```powershell
gh pr list --limit 20
gh pr view 55 --comments
gh pr diff 55
gh pr checks 55
gh issue list --search "login error" --state all
gh issue view 42 --comments
gh run list --limit 10
gh run view 123456789 --log-failed
gh release list
gh search repos "egui table" --sort stars --limit 10
```
`--json` with the fields you need keeps answers short, `--jq` picks from them. In PowerShell 5.1 (no Git Bash installed) double quotes inside an argument are dropped, so write filters without any:
```powershell
gh pr list --json number,title,author --jq '.[] | [.number, .author.login, .title] | @tsv'
gh api repos/owner/name --jq '[.stargazers_count, .license.spdx_id, .pushed_at] | @tsv'
```

## Writing
Opening, commenting, closing, merging, releasing and pushing are seen by others: only when the user asked for exactly that.
- Long texts go through a file: `write_file`, then `gh pr create --title 'Fix login on slow networks' --body-file pr.md` or `gh issue comment 42 --body-file reply.md`.
- Before a pull request: on a branch of its own, committed and pushed? What does the template in `.github` ask for?
- `gh pr merge` only when the checks are green and the user said so, the way this repository does it (`--squash`, `--merge` or `--rebase`).

## CI is red
1. `gh pr checks 55` gives the run; `gh run view <id> --log-failed` its log. Look for the first error, not the last.
2. Does it fail here too? Run the command from `.github/workflows`.
3. Repair, push, look again. To wait, start `gh run watch <id> --exit-status` with `exec` in the background; its end reports by itself.
4. Red for no reason in the code (network, a full runner): `gh run rerun <id> --failed`, once.
