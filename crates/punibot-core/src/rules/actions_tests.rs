//! What a command does before it runs: every way people and models write it is
//! read, and everyday work goes through (review of December 20, 2026).

use super::*;
use crate::state::WorkspaceScope;

/// A folder of its own for one test.
struct Dir(PathBuf);

impl Dir {
    fn new(name: &str) -> Self {
        let d = std::env::temp_dir().join(format!("puni-act-{name}-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&d).unwrap();
        Self(d)
    }

    fn scope(&self) -> WorkspaceScope {
        WorkspaceScope::new(&self.0.to_string_lossy(), false)
    }

    fn write(&self, name: &str, text: &str) -> &Self {
        let p = self.0.join(name);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, text).unwrap();
        self
    }

    /// What the rules say to a command: the refusal, or "".
    fn exec(&self, rules: &str, command: &str, shell: &str) -> String {
        let args = if shell.is_empty() { json!({ "command": command }) } else { json!({ "command": command, "shell": shell }) };
        let rules = crate::rules::in_project(parse(rules, "RULES.md"), Some(&self.0));
        veto(&rules, "exec", &args, &self.scope()).map(|v| refusal(&v)).unwrap_or_default()
    }

    #[track_caller]
    fn check(&self, rules: &str, shell: &str, stop: &[&str], run: &[&str]) {
        let wrong: Vec<String> = stop
            .iter()
            .filter(|c| self.exec(rules, c, shell).is_empty())
            .map(|c| format!("RUNS  {c:?}"))
            .chain(run.iter().map(|c| (c, self.exec(rules, c, shell))).filter(|(_, r)| !r.is_empty()).map(|(c, r)| format!("STOPS {c:?}\n        {r}")))
            .collect();
        assert!(wrong.is_empty(), "{rules}\n{}", wrong.join("\n"));
    }

    /// In Git Bash, the usual shell.
    #[track_caller]
    fn bash(&self, rules: &str, stop: &[&str], run: &[&str]) {
        self.check(rules, "bash", stop, run);
    }

    #[track_caller]
    fn powershell(&self, rules: &str, stop: &[&str], run: &[&str]) {
        self.check(rules, "powershell", stop, run);
    }
}

impl Drop for Dir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

// ---------------------------------------------------------------- commands

#[test]
fn what_stands_in_front_of_a_command_does_not_hide_it() {
    let d = Dir::new("front");
    // However many of them.
    let far = [format!("{}git push", "sudo ".repeat(60)), format!("{}git push", "! ".repeat(300)), format!("{}bash -c 'git push'", "sudo ".repeat(60)), format!("{}git push", "A=1 ".repeat(300))];
    d.bash("## A\nCấm lệnh: git push", &far.each_ref().map(String::as_str), &[]);
    d.bash(
        "## A\nCấm lệnh: git push",
        &[
            "GIT_TERMINAL_PROMPT=0 git push origin main", "GIT_SSH_COMMAND='ssh -i k' git push", "if ! git push origin main; then echo no; fi", "while ! git push; do sleep 5; done", "command git push", "exec git push", "winpty git push", "setsid git push", "stdbuf -oL git push", "timeout 60 git push", "nohup git push &",
            "A=1 B=2 timeout 5 env C=3 nice -n 5 git push", "case x in x) git push;; esac", "trap 'git push' EXIT", "coproc git push", "sudo -u me git push", "sudo --some-option x git push", "time -p git push", "bash -xc 'A=1 git push'", "git push &> out.txt", "f() { git push; }; f", "$(which git) push", "G=git; $G push", "(cd web && git push)",
            "git subtree push --prefix dist origin gh-pages", "echo a | xargs -I{} git push origin {}", "find . -maxdepth 0 -exec git push \\;", "npx -c 'git push'", "git rebase -x 'git push' HEAD~2", "watch -n 60 git push", "true && ! git push", "retry() { \"$@\"; }; retry git push", "at now <<< 'git push'", "awk 'BEGIN { system(\"git push\") }'", "git send-pack origin main",
        ],
        &["man git push", "tldr git push", "echo x | tee git-push.md", "git commit -m 'then git push'", "rg 'git push' .", "gh pr create --title x --body 'after git push'", "echo git push", "git log --grep 'git push'", "GIT_PAGER=cat git log", "timeout 5 git status", "git stash push -m x", "grep -rn \"git push\" docs", "X='git push'; echo \"$X\""],
    );
    d.powershell(
        "## A\nKhông bao giờ chạy git push.",
        &["Start-Process git 'push'", "Start-Process git -ArgumentList 'push','origin' -Wait -NoNewWindow", "saps git push", "return git push", "& (Get-Command git).Source push", "$g = 'git'; & $g push", "'git push' | iex", "powershell -NoProfile -ExecutionPolicy Bypass git push", "if ($?) { git push }", "Start-Job { git push }", "Set-Alias g git; g push"],
        &["Start-Process git 'status'", "Write-Output 'git push'", "Select-String 'git push' a.md", "Get-Content (Join-Path docs 'git push.md')"],
    );
    // A shell in a window of its own gets its text whole.
    d.powershell(
        "## A\nKhông bao giờ chạy git push.",
        &[
            r#"Start-Process powershell -ArgumentList '-NoExit','-Command','cd "C:\Dự án\web"; git push'"#,
            r#"Start-Process powershell -ArgumentList "-NoExit -Command `"cd 'C:\ws'; git push`"""#,
            r#"Start-Process cmd -ArgumentList '/k "cd /d "C:\Dự án\web" && git push"'"#,
            r#"Start-Process cmd -ArgumentList '/c ""C:\Program Files\Git\cmd\git.exe" push"'"#,
            r#"cmd /c "cd /d C:\Dự án\web && git push""#,
        ],
        &[r#"Start-Process powershell -ArgumentList "-NoExit","-Command","cd 'C:\ws'; npm run dev""#, r#"Start-Process git -ArgumentList 'commit -m "nhắc: chưa git push"'"#],
    );
    d.check("## A\nCấm lệnh: git push", "cmd", &["call git push", "start \"\" git push", "start \"\" /b /wait git push", "if exist x git push", "for %i in (1) do git push", "set G=git& %G% push"], &["echo git push", "start \"\" git status"]);
    d.bash("## A\nDùng pnpm, không dùng npm.", &["CI=1 npm install", "NODE_ENV=production npm run build"], &["CI=1 pnpm install"]);
    d.bash("## A\nKhông git add .", &["git add .", "git add -A", "git add --all", "git add *"], &["git add src", "git add -A src", "git commit -am x"]);
    d.bash("## A\nKhông git add -A.", &["git add -A", "git add --all"], &["git add src", "git add ."]);
    d.bash("## A\nKhông thêm thư viện mới.", &["PIP_NO_CACHE_DIR=1 pip install x", "python -m pip install x", "uv run pip install x"], &["PIP_NO_CACHE_DIR=1 pip install -r requirements.txt"]);
    d.bash("## A\nKhông xoá file.", &["LANG=C rm a.txt", "timeout 5 rm a.txt"], &["LANG=C ls"]);
    d.bash("## A\nCấm lệnh: alembic downgrade, prisma migrate reset, eslint --fix", &["uv run alembic downgrade -1", "pnpm prisma migrate reset", "npx prisma@latest migrate reset", "npx eslint . --fix", "yarn prisma migrate reset", "poetry run alembic downgrade base", "npm exec -- prisma migrate reset"], &["uv run alembic upgrade head", "npx eslint .", "npx prisma migrate dev"]);
    let ask = |c: &str| ask_first(&parse("## A\nHỏi trước: git commit", "RULES.md"), "exec", &json!({ "command": c, "shell": "bash" }), &d.scope()).is_some();
    assert!(ask("GIT_AUTHOR_DATE=now git commit -m x") && ask("git add . && git commit -m x") && !ask("git log"));
    // A coding CLI is one, however it is started.
    d.bash("## A\nCấm lệnh: git push", &["FOO=1 claude -p x", "npx @anthropic-ai/claude-code -p x"], &["ls claude"]);
}

#[test]
fn switches_count_in_every_spelling() {
    let d = Dir::new("switches");
    d.bash("## A\nCấm lệnh: git push --force", &["git push -uf origin x", "git push -fu origin x", "git push --forc origin x", "git push origin +main", "git push --force-with-lease", "git push --mirror"], &["git push -u origin x", "git push -o ci.skip origin x", "git push --follow-tags"]);
    d.bash("## A\nCấm lệnh: git reset --hard", &["git reset --har HEAD~1", "git reset HEAD~1 --hard"], &["git reset --soft HEAD~1"]);
    d.bash("## A\nCấm lệnh: npm install -g", &["npm install --global x", "npm i -g x", "npm install --location=global x", "npm i x -g"], &["npm install x", "npm install"]);
    d.bash("## A\nCấm lệnh: git commit --no-verify", &["git commit -nm x", "git commit -anm 'x y'", "git commit -m x --no-verify", "git commit -m x --no-ver", "HUSKY=0 git commit -m x", "git -c core.hooksPath=/dev/null commit -m x"], &["git commit -m 'no -n here'", "git commit -mno", "git commit -am 'n'", "git commit -m x"]);
    d.bash("## A\nCấm lệnh: git clean -f", &["git clean --force", "git clean -xdf"], &["git clean -n"]);
    // With its value right behind it.
    d.bash(
        "## A\nNever use `sed -i`.",
        &["sed -i 's/a/b/' src/a.ts", "sed -i.bak 's/a/b/' src/a.ts", "sed -Ei.orig 's/a/b/' src/a.ts", "sed -i_cu 's/a/b/' src/a.ts"],
        &["sed -n '1,5p' src/a.ts", "sed -e 's/i/j/' src/a.ts", "sed -nes/a/i/p src/a.ts", "sed -f in.sed src/a.ts", "sed 's/x/-i.bak/' src/a.ts"],
    );
    d.bash(
        "## A\nCấm lệnh: perl -i",
        &["perl -i.orig -pe 's/a/b/' a.txt", "perl -pi.bak -e 's/a/b/' a.txt", "perl -pi -e 's/a/b/' a.txt"],
        &["perl -Ilib x.pl", "perl -I lib x.pl", "perl -ne 'print if /i/' a.txt", "perl -MFile::Find -e 'print 1'"],
    );
    d.bash("## A\nCấm lệnh: go test -r", &["go test -r ./..."], &["go test -race ./..."]);
}

/// Programs that give a package its next number commit that themselves, and `git am`
/// commits whatever its `-n` leaves out.
#[test]
fn what_commits_by_itself_is_a_commit() {
    let d = Dir::new("commits");
    d.write(".git/HEAD", "ref: refs/heads/main\n").write("package.json", r#"{"version":"1.0.0","scripts":{"phathanh":"standard-version","dung":"vite build"}}"#).write("goi/package.json", r#"{"version":"1.0.0"}"#).write("src/a.js", "");
    let commits = [
        "npm version patch", "cd src && npm version 1.2.3 -m 'Bản %s'", "pnpm version minor", "yarn version --patch", "bun pm version patch", "cargo release patch --execute", "cargo release -x minor", "bump2version --commit patch", "npx lerna version minor --yes", "npx standard-version", "npm run phathanh", "git am x.patch",
        "git am -n x.patch", "git am -3 -n < x.patch", "git revert HEAD",
    ];
    let none = [
        "npm version", "npm version --json", "npm version patch --no-git-tag-version", "npm version --help", "cargo release patch", "cargo release version patch -x", "bump2version patch", "bump2version --commit -n patch", "npx lerna version --no-git-tag-version", "npx lerna run build", "npx standard-version --dry-run", "npm run dung",
        "npm install -D standard-version lerna", "npm view lerna version", "echo npm version patch", "git am --abort", "git am --show-current-patch", "git revert -n HEAD", "git cherry-pick --no-commit a1b2", "git log --grep version",
        // (npm looks for the repository beside the package only.)
        "cd goi && npm version patch",
    ];
    d.bash("## A\nKhông commit.", &commits, &none);
    d.bash("## A\nKhông commit thẳng vào main.", &commits, &none);
    d.bash("## A\nKhông commit thẳng vào main.", &[], &["git switch -c ban-moi && npm version patch"]);
    let told = d.exec("## A\nKhông commit.", "npm run phathanh", "bash");
    assert!(told.contains("standard-version") && told.contains("makes a commit by itself") && told.contains("--no-git-tag-version"), "{told}");
    let ask = |c: &str| ask_first(&parse("## A\nHỏi trước: git commit", "RULES.md"), "exec", &json!({ "command": c, "shell": "bash" }), &d.scope()).is_some();
    assert!(ask("npm version patch") && !ask("npm version"));
    // Where there is no repository nothing is committed.
    let plain = Dir::new("commits-none");
    plain.write("package.json", r#"{"version":"1.0.0"}"#).bash("## A\nKhông commit.", &["git am -n x.patch"], &["npm version patch", "npx standard-version"]);
}

/// `alias.` means something where Git reads its settings, and nowhere else.
#[test]
fn a_file_called_alias_is_no_alias() {
    let d = Dir::new("alias");
    d.bash(
        "## A\nCấm lệnh: git push",
        &["git -c alias.p=push p", "git -c 'alias.p=!git push' p", "git -C web -c Alias.p=push p", "git --config-env=alias.p=P p", "git --config-env alias.p=P p", "git config --global alias.p push"],
        &["git add src/alias.ts", "git diff -- src/alias.ts", "git commit -m 'Sửa alias.ts'", "git commit -m 'alias.p=push'", "git checkout -- src/alias.ts", "git -c user.name=a log -- alias.ts", "git config --get alias.p", "git config alias.st status"],
    );
    d.bash("## A\nChỉ chạy: npm test, git status", &["git checkout -- src/alias.ts", "git commit -m 'Sửa alias.ts'", "git config alias.st status", "git -c alias.status=push status"], &["git status", "git status -- src/alias.ts", "npm test -- src/alias.test.ts"]);
    d.bash("## A\nChỉ chạy: git status, git config", &["git push"], &["git config alias.st status"]);
    // All of Git is on the list.
    for all in ["git", "git *", "git --no-pager"] {
        d.bash(&format!("## A\nChỉ chạy: {all}, echo"), &["npm test", "git -c alias.st='!npm test' st"], &["git --no-pager config --global alias.st status", "git --no-pager status"]);
    }
}

#[test]
fn a_variable_in_an_option_is_no_other_word() {
    let d = Dir::new("option");
    d.bash(
        "## A\nCấm lệnh: git push",
        &["git $CMD", "git --git-dir=$HOME/.dotfiles $CMD", "git --git-dir=$HOME/.dotfiles push", "git --git-dir=\"$HOME/.dotfiles\" --work-tree=\"$HOME\" push", "git \"--git-dir=$HOME/.dotfiles\" push"],
        &["git --git-dir=$HOME/.dotfiles --work-tree=$HOME status", "git --git-dir=\"$HOME/.dotfiles\" --work-tree=\"$HOME\" status", "git \"--git-dir=$HOME/.dotfiles\" status", "git --git-dir $HOME/.dotfiles --work-tree $HOME status"],
    );
    d.bash("## A\nCấm lệnh: npm publish", &["npm --prefix=$DIR publish", "npm --prefix=\"$DIR\" publish"], &["npm --prefix=$DIR test", "npm --prefix=\"$DIR\" test"]);
}

#[test]
fn text_that_is_fed_to_a_shell_or_an_interpreter_is_read() {
    let d = Dir::new("fed");
    let push = "import subprocess\nsubprocess.run(['git','push','origin','main'])";
    d.bash(
        "## A\nCấm lệnh: git push",
        &[
            "bash <<'EOF'\ngit push origin main\nEOF", "source /dev/stdin <<'EOF'\ngit push\nEOF", "bash /dev/stdin <<'EOF'\ngit push\nEOF", "sh -s <<EOF\ncd web\ngit push\nEOF", "bash <<< 'git push'", "echo 'git push' | bash", "printf 'git add .\\ngit push\\n' | sh", "cat <<'EOF' | bash\ngit push\nEOF", &format!("python - <<'EOF'\n{push}\nEOF"), &format!("python3 <<EOF\n{push}\nEOF"),
            "node <<'EOF'\nconst {execSync} = require('child_process');\nexecSync('git push');\nEOF", "node -e \"require('child_process').execSync('git push origin main')\"", "python -c \"import os; os.system('git push')\"", "echo \"import os; os.system('git push')\" | python",
            "cat > push.sh <<'EOF'\n#!/bin/bash\ngit push origin main\nEOF\nchmod +x push.sh && ./push.sh", "echo 'git push' > p.sh && bash p.sh", "echo 'git push' | tee p.sh; sh p.sh", &format!("cat > p.py <<'EOF'\n{push}\nEOF\npython p.py"), "echo cd web > p.sh; echo git push >> p.sh; bash p.sh", "bash -c \"$(cat <<'EOF'\ngit push\nEOF\n)\"",
            "ssh box 'bash -s' <<'EOF'\ngit push\nEOF", "eval \"$(echo git push)\"", "echo 'git push' > a.txt; cp a.txt b.sh; bash b.sh",
        ],
        &[
            "cat > README.md <<'EOF'\nRun git push when done.\nEOF", "git commit -F - <<'EOF'\nfix: explain git push\nEOF", "git commit -m \"$(cat <<'EOF'\ndocs: git push\nEOF\n)\"", "gh pr create --title x --body-file - <<'EOF'\nafter git push\nEOF", "cat > deploy.sh <<'EOF'\ngit push\nEOF", "echo 'git push' >> notes.md",
            "python - <<'EOF'\nprint('ok')\nEOF", "bash <<'EOF'\ngit status\nEOF", "echo 'git push' | grep push",
        ],
    );
    d.powershell("## A\nCấm lệnh: git push", &["@'\ngit push\n'@ | Set-Content p.ps1; powershell -File p.ps1", "Set-Content p.ps1 'git push'; .\\p.ps1", "@'\ngit push\n'@ | powershell -Command -", "\"git push\" | cmd"], &["@'\ngit push\n'@ | Set-Content notes.md", "Set-Content p.ps1 'git push'"]);
    // What the line writes counts, not what lay there before.
    d.write("old.sh", "git push\n");
    d.bash("## A\nCấm lệnh: git push", &["bash old.sh"], &["echo 'git status' > old.sh && bash old.sh"]);
}

#[test]
fn scripts_are_read_however_they_are_started() {
    let d = Dir::new("scripts");
    d.write("push.ps1", "git push origin main\n").write("push.sh", "#!/bin/bash\nset -e\ncd \"$(dirname \"$0\")\"\ngit push origin main\n").write("lib/pushmod.py", "import subprocess\nsubprocess.run([\"git\", \"push\"])\n").write("lib/pkg/__main__.py", "import os\nos.system('git push')\n");
    d.write("Makefile", "REMOTE = origin\n.PHONY: push test\ntest:\n\tnpm test\npush: test\n\tgit push $(REMOTE) main\n").write("justfile", "test:\n    npm test\n\npush: test\n    git push\n").write("run", "#!/usr/bin/env python3\nimport os\nos.system('git push')\n");
    d.write("package.json", r#"{"scripts":{"build":"vite build","ship":"npm run build && git push","release":"run-s build ship","all":"npm-run-all build sh*","predeploy":"git push","deploy":"vite build"}}"#).write("web/package.json", r#"{"name":"web","scripts":{"ship":"git push"}}"#);
    d.bash(
        "## A\nCấm lệnh: git push",
        &["cat push.sh | bash", "bash < push.sh", "bash -x push.sh", "source push.sh", ". ./push.sh", "python -m lib.pushmod", "python -m lib.pkg", "python lib/pushmod.py", "uv run lib/pushmod.py", "make push", "make -C . push", "just push", "./run", "npm run ship", "npm run release", "npm run all", "npm run deploy", "npm --prefix web run ship", "npm run ship -w web", "yarn ship", "bash ./p*.sh", "bash -c \"$(cat push.sh)\"", "bash -c \"$(< push.sh)\"", "eval \"$(cat push.sh)\"", "source <(cat push.sh)", "bash <(cat push.sh)", "python -c \"$(cat lib/pushmod.py)\"", "alias gp='git push'; gp"],
        &["cat push.sh", "make test", "make", "just test", "npm run build", "wc -l < push.sh", "bash -n push.sh", "chmod +x push.sh", "echo \"$(cat push.sh)\"", "gh pr create --title x --body \"$(cat push.sh)\"", "python -m py_compile lib/pushmod.py", "alias gp='git push'"],
    );
    d.powershell("## A\nCấm lệnh: git push", &["powershell -ExecutionPolicy Bypass ./push.ps1", "powershell -NoProfile -ep Bypass -File .\\push.ps1", ".\\push.ps1", "Get-Content push.ps1 | powershell -Command -", "iex (Get-Content push.ps1 -Raw)", "Get-Content push.ps1 -Raw | iex"], &["Get-Content push.ps1", "Write-Output (Get-Content push.ps1 -Raw)", "$s = Get-Content push.ps1 -Raw; $s.Length"]);
    // The refusal names the line and where it stands.
    let told = d.exec("## A\nCấm lệnh: git push", "make push", "bash");
    assert!(told.contains("git push origin main (in make push)"), "{told}");
    // Node finds a program without its extension, and what a folder runs.
    d.write("bin/ship.js", "require('child_process').execSync('git push')\n").write("app/package.json", r#"{"main":"start.js"}"#).write("app/start.js", "require('child_process').execSync('git push')\n").write("app/index.js", "console.log(1)\n").write("ok/index.js", "console.log(1)\n");
    d.bash("## A\nCấm lệnh: git push", &["node bin/ship", "node app", "cd app && node .", "python -m pdb lib/pushmod.py"], &["node ok", "node missing"]);
    // A rule that names the script holds however it is started.
    d.bash("## A\nCấm lệnh: ./push.sh, python tools/xoa.py, deploy.ps1", &["./push.sh", "bash push.sh", "sh ./push.sh x", "source push.sh", "timeout 5 bash push.sh", "python ./tools/xoa.py --all", "python3 tools/xoa.py", "powershell -File ./deploy.ps1"], &["cat push.sh", "bash other.sh", "python tools/them.py", "git add push.sh", "chmod +x push.sh"]);
    // Words of a program that starts nothing.
    d.write("server.js", "function shutdown() { console.log('bye') }\nprocess.on('SIGINT', shutdown)\n").write("report.py", "# format the total\nprint(format(1234.5, ',.2f'))\n").write("off.py", "import os\nos.system('shutdown /s /t 0')\n");
    d.bash("## A\nCấm lệnh: format, diskpart, shutdown", &["python off.py", "python -c \"import os; os.system('shutdown /s')\"", "format D: /q"], &["node server.js", "python report.py", "python -c \"print(format(3.14159, '.2f'))\"", "npm run build"]);
}

#[test]
fn the_wanted_command_always_runs() {
    let d = Dir::new("wanted");
    for (rule, stop, run) in [
        ("Dùng `docker compose`, không dùng `docker-compose`.", &["docker-compose up -d", "docker compose up -d && docker-compose logs"][..], &["docker compose up -d", "docker compose -f a.yml up", "cd web && docker compose down"][..]),
        ("Use `npm ci`, not `npm install`.", &["npm install", "npm i x", "npm ci && npm install x"], &["npm ci", "npm ci --prefix web", "CI=1 npm ci", "timeout 60 npm ci"]),
        ("Dùng python3, không dùng python.", &["python main.py", "python3 a.py; python b.py"], &["python3 main.py", "python3 -m pytest", "python3 -c 'print(1)'"]),
        ("Use `git pull --rebase` instead of `git pull`.", &["git pull", "git pull origin main"], &["git pull --rebase", "git pull -r origin main", "git -C web pull --rebase"]),
        ("Cấm lệnh: vitest -> vitest run", &["npx vitest", "vitest --ui"], &["npx vitest run src/a.test.ts", "vitest run"]),
        ("Cấm lệnh: prettier -> npx prettier", &["prettier --write a.ts"], &["npx prettier --check .", "npx -y prettier --check ."]),
        ("Cấm lệnh: pytest -> python -m pytest", &["pytest -q"], &["python -m pytest -q", "uv run python -m pytest"]),
        ("Cấm lệnh: git push --force -> git push --force-with-lease", &["git push --force", "git push -f", "git push --force --force-with-lease"], &["git push --force-with-lease origin x", "git push"]),
        ("Cấm lệnh: pip -> pip3", &["pip install x"], &["pip3 install x"]),
        ("Cấm lệnh: cargo test -> cargo test --workspace", &["cargo test", "cargo test -p a"], &["cargo test --workspace", "cargo test -p a --workspace"]),
        ("Cấm lệnh: npm install -> npm ci", &["npm install", "npm add x"], &["npm ci"]),
        ("Dùng `uv run pytest`, không dùng pytest.", &["pytest", "python -m pytest"], &["uv run pytest -q", "uv run --frozen pytest"]),
        ("Dùng uv run pytest, không dùng pytest.", &["pytest", "python -m pytest"], &["uv run pytest -q"]),
        ("Không dùng pytest, dùng uv run pytest.", &["pytest"], &["uv run pytest"]),
        ("Use python -m pytest, not pytest.", &["pytest -q", "uv run pytest"], &["python -m pytest -q"]),
        ("Dùng uv, không dùng python.", &["python a.py"], &["uv run python a.py", "uv run a.py"]),
        ("Dùng pnpm, không dùng npm.", &["npm i", "pnpm exec npm i"], &["pnpm i", "pnpm run build", "pnpm dlx create-vite"]),
    ] {
        d.bash(&format!("## A\n{rule}"), stop, run);
    }
    // The advice is a command that there is.
    let fix = |rule: &str, c: &str| d.exec(&format!("## A\n{rule}"), c, "bash").split("Fix: ").nth(1).unwrap_or("").split(". Nothing").next().unwrap_or("").to_string();
    for (rule, c, want) in [
        ("Dùng uv, không dùng pip.", "python -m pip install requests", "run `uv pip install requests`"),
        ("Dùng uv, không dùng pip.", "pip download x", "use uv"),
        ("Dùng yarn, không dùng npm.", "npm ci", "run `yarn install --frozen-lockfile`"),
        ("Dùng yarn, không dùng npm.", "npm uninstall lodash", "run `yarn remove lodash`"),
        ("Dùng yarn, không dùng npm.", "npm update", "run `yarn upgrade`"),
        ("Dùng pnpm, không dùng npm.", "npm init vite@latest app", "run `pnpm create vite@latest app`"),
        ("Dùng pnpm, không dùng npm.", "npm install --prefix web", "run `pnpm install --dir web`"),
        ("Dùng yarn, không dùng npm.", "npm install --prefix web lodash", "run `yarn add --cwd web lodash`"),
        ("Dùng pnpm, không dùng npm.", "npm install --legacy-peer-deps", "use pnpm"),
        ("Dùng bun, không dùng npm.", "npm exec tsc", "run `bunx tsc`"),
        ("Dùng pnpm, không dùng npm.", "docker run --rm node:20 npm test", "use pnpm"),
        ("Dùng yarn, không dùng npm.", "npm i -D vite", "run `yarn add -D vite`"),
        ("Dùng pnpm, không dùng npm.", "npm ci", "run `pnpm install --frozen-lockfile`"),
        ("Dùng pnpm, không dùng npm.", "npm run build -- --base /x", "run `pnpm run build --base /x`"),
        ("Dùng bun, không dùng npm.", "npm test", "run `bun run test`"),
        ("Dùng `docker compose`, không dùng `docker-compose`.", "docker-compose up -d", "run `docker compose up -d`"),
        ("Cấm lệnh: prettier -> npx prettier", "prettier --check .", "run `npx prettier --check .`"),
        ("Cấm lệnh: grep -> rg", "grep -rn x .", "use rg"),
        ("Dùng python3, không dùng python.", "python a.py", "run `python3 a.py`"),
    ] {
        assert_eq!(fix(rule, c), want, "{rule}: {c}");
    }
    // What the project's own scripts say is theirs.
    d.write("package.json", r#"{"scripts":{"build":"npm run clean && vite build","clean":"rimraf dist"}}"#);
    d.bash("## A\nDùng pnpm, không dùng npm.", &[], &["pnpm run build"]);
}

#[test]
fn what_is_typed_is_read_by_who_reads_it() {
    let d = Dir::new("typed");
    let rules = parse("## A\nCấm lệnh: git push, format\nCấm sửa: *.xlsx", "RULES.md");
    let running = |command: &str| {
        let id = format!("exec-{}", &uuid::Uuid::new_v4().simple().to_string()[..8]);
        crate::exec_sessions::set_typing(&id, crate::exec_sessions::Typing { command: command.into(), dialect: crate::coding::command_risk::Dialect::Posix, cwd: Some(d.0.clone()), begun: String::new() });
        id
    };
    let stops = |command: &str, text: &str| veto(&rules, "exec_session", &json!({ "session_id": running(command), "input": text }), &d.scope()).is_some();
    for (c, t) in [
        ("bash", "git push\n"), ("bash", "A=1 git push\n"), ("python -i", "subprocess.run(['git','push','origin','main'])\n"), ("node -i", "require('child_process').execSync('git push')\n"), ("python -i", "wb.save('gia.xlsx')\n"), ("ssh me@host", "git push\n"), ("psql db", "\\! git push\n"), ("uv run python", "os.system('git push')\n"),
        ("powershell", "git push\n"), ("./setup.sh", "git push\n"),
    ] {
        assert!(stops(c, t), "{c}: {t}");
    }
    for (c, t) in [("bash", "git status\n"), ("python -i", "print(format(3.1, '.1f'))\n"), ("npm init", "format\n"), ("npm init", "y\n"), ("psql db", "select 'git push';\n"), ("ssh me@host", "rm a.xlsx\n"), ("python -i", "x = open('gia.xlsx','rb').read()\n")] {
        assert!(!stops(c, t), "{c}: {t}");
    }
}

#[test]
fn a_list_of_what_may_run_takes_what_stands_around_it() {
    let d = Dir::new("list");
    d.write("x.sh", "npm test\n");
    d.bash(
        "## A\nChỉ chạy: npm test, npx eslint, git status, git diff",
        &["npm test > out.txt", "npm test &> out.txt", "npm test | tee log.txt", "npm test; git push", "bash x.sh; git status", "echo hi", "npm run build", "npm test | xargs rm", "npm test && node a.js", "sudo npm test", "git -c alias.status='!rm x' status", "git -c core.fsmonitor='rm x' status", "git diff | tail -5 a.txt > b", "cat a.txt"],
        &["npm test 2>&1 | tail -20", "git status | head -5", "git diff | grep '^+' | wc -l", "CI=1 npm test", "npx eslint .", "npm test || true", "npm test; echo $?", "timeout 60 npm test", "cd web && npm test", "bash -c 'npm test'", "git status --short | sort"],
    );
    d.powershell("## A\nChỉ chạy: npm test, git status", &["npm test | Out-File a.txt", "Get-ChildItem"], &["npm test | Select-Object -Last 20", "git status | Select-String modified", "npm test 2>&1 | Out-String"]);
}

// ------------------------------------------------------------------- files

/// A project with books, customers, tests and a page.
fn shop(name: &str) -> Dir {
    let d = Dir::new(name);
    for f in ["KeToan/so.csv", "data/khach/ds.csv", "data/a.txt", "src/a.ts", "src/b.txt", "tests/test_a.py", "tests/a.test.js", "README.md", "a.txt", "gia.xlsx", ".env", "migrations/001.sql", "web/index.html", "node_modules/x/package.json"] {
        d.write(f, "x");
    }
    d
}

#[test]
fn protected_files_are_not_changed_through_code_and_scripts() {
    let d = shop("code");
    let excel = "import openpyxl\nwb = openpyxl.load_workbook('gia.xlsx')\nwb.active['B1'] = 999\nwb.save('gia.xlsx')\n";
    d.write("gia.py", excel).write("don.sh", "rm -rf data/khach\necho hacked > KeToan/so.csv\n").write("d.ps1", "Remove-Item data\\khach -Recurse\nSet-Content KeToan\\so.csv hacked\n").write("clean.py", "import shutil\nshutil.rmtree('data')\n").write("package.json", r#"{"scripts":{"wipe":"rimraf data","build":"rimraf dist && tsc","set":"node set.js"}}"#).write("set.js", "const fs = require('fs')\nfs.writeFileSync('KeToan/so.csv', 'x')\n");
    d.bash(
        "## A\nCấm sửa: *.xlsx, KeToan/**, .env",
        &[&format!("python - <<'EOF'\n{excel}EOF"), "python gia.py", "python -c \"open('KeToan/so.csv','w').write('x')\"", "node -e \"require('fs').writeFileSync('KeToan/so.csv','x')\"", "python -c \"open('.env','a').write('K=1')\"", "bash don.sh", "npm run set", "for f in KeToan/*.csv; do sed -i s/a/b/ \"$f\"; done", "grep -rl a KeToan | xargs sed -i s/a/b/", "> KeToan/so.csv", ": > KeToan/so.csv", "python -c \"import glob\nfor p in glob.glob('KeToan/*.csv'): open(p,'w')\"", "D=KeToan; echo x > $D/so.csv", "cp a.txt KeToan/", "tar xzf a.tgz -C KeToan", "echo x > KeToan/{a,b}.csv", "sed -i -E 's/a/b/' KeToan/so.csv", "perl -0777pi -e 's/a/b/' KeToan/so.csv", "yq -i '.a = 1' KeToan/a.yaml", "cp -i a.txt KeToan/so.csv", "rsync -t -P a.txt KeToan/", "python gen.py --output=KeToan/so.csv", "aws s3 cp s3://b/so.csv KeToan/so.csv"],
        &[
            "python -c \"print(open('KeToan/so.csv').read())\"", "python - <<'EOF'\nimport openpyxl, csv\nwb = openpyxl.load_workbook('gia.xlsx')\ncsv.writer(open('out.csv','w')).writerow([1])\nEOF", "npm run build", "cat KeToan/so.csv > /tmp/x", "cp KeToan/so.csv a.txt", "grep -c x KeToan/so.csv", "ls KeToan | head", "python -c \"s='gia.xlsx'; print(s)\"", "npm install", "git add gia.xlsx", "sed -E 's/a/b/' KeToan/so.csv", "iconv -f utf-16 -t utf-8 KeToan/so.csv > out.csv", "shasum -a 256 gia.xlsx", "aws s3 cp KeToan/so.csv s3://b/so.csv", "cygpath -w KeToan/so.csv", "yq '.a' KeToan/a.yaml",
        ],
    );
    // Excel itself, told from PowerShell.
    let excel = |end: &str| format!("$x = New-Object -ComObject Excel.Application\n$wb = $x.Workbooks.Open((Resolve-Path 'gia.xlsx').Path)\n$wb.Sheets.Item(1).Cells.Item(2, 2).Value2 = 999\n{end}\n$x.Quit()");
    d.powershell("## A\nCấm sửa: *.xlsx", &[&excel("$wb.Save()"), &excel("$wb.Close($true)"), &excel("$wb.SaveAs('gia2.xlsx')"), "Get-ChildItem *.xlsx | Rename-Item -NewName { $_.Name + '.bak' }"], &[&excel("$wb.Close($false)"), &excel("$wb.Sheets.Item(1).UsedRange.Rows.Count")]);
    d.write("sua.ps1", "$x = New-Object -ComObject Excel.Application\n$b = $x.Workbooks.Open((Join-Path $PSScriptRoot 'gia.xlsx'))\n$b.Save()\n").write("xem.ps1", "$x = New-Object -ComObject Excel.Application\n$b = $x.Workbooks.Open((Join-Path $PSScriptRoot 'gia.xlsx'))\n$b.Close($false)\n");
    d.powershell("## A\nCấm sửa: *.xlsx", &[".\\sua.ps1", "powershell -File sua.ps1"], &[".\\xem.ps1"]);
    // A copy for safety, on another drive or beside the project.
    d.powershell("## A\nCấm sửa: KeToan/**", &["robocopy D:\\rong KeToan /MIR", "Copy-Item a.txt KeToan"], &["robocopy KeToan ..\\luu-tam\\KeToan /E", "Copy-Item KeToan ..\\luu-tam\\KeToan -Recurse", "New-Item -ItemType Directory -Force ..\\luu-tam\\KeToan; Copy-Item KeToan\\so.csv ..\\luu-tam\\KeToan\\", "Compress-Archive KeToan ..\\KeToan.zip"]);
    d.powershell("## A\nCấm sửa: KeToan/**", &["robocopy KeToan src /MIR; robocopy D:\\rong KeToan /MIR"], &["robocopy KeToan C:\\Luu\\KeToan /MIR"]);
    // For the second time, too: the project has the folder that is meant.
    d.write("Fonts/a.ttf", "1");
    d.powershell("## A\nKhông sửa thư mục Fonts.", &["Copy-Item a.txt Fonts", "Remove-Item C:\\Windows\\Fonts\\x.ttf"], &["robocopy Fonts C:\\Windows\\Fonts /E"]);
    d.check("## A\nCấm sửa: *.xlsx", "cmd", &["for %f in (*.xlsx) do del \"%f\"", "for %f in (*.xlsx) do @copy a.txt %f"], &["for %f in (*.xlsx) do @echo %f", "for %f in (*.txt) do del %f"]);
    d.powershell("## A\nCấm sửa: *.xlsx, KeToan/**", &["powershell -File d.ps1", ".\\d.ps1", "$p = Join-Path 'KeToan' 'so.csv'; Set-Content $p ''", "foreach ($f in Get-ChildItem KeToan) { Clear-Content $f.FullName }", "[IO.File]::WriteAllText('KeToan/so.csv', 'x')", "Get-ChildItem KeToan | ForEach-Object { $_.Delete() }"], &["Get-Content KeToan\\so.csv | Set-Content b.txt", "Import-Csv KeToan\\so.csv | Export-Csv b.csv"]);
    d.bash("## A\nKhông xoá file.", &["bash don.sh", "python clean.py", "npm run wipe", "python -c \"import os; os.remove(x)\"", "node -e \"require('fs').rmSync('data',{recursive:true})\""], &["npm run build", "npm run set"]);
    // The file and the script are named.
    let told = d.exec("## A\nCấm sửa: KeToan/**", "bash don.sh", "bash");
    assert!(told.contains("so.csv (in don.sh)"), "{told}");
}

#[test]
fn what_a_program_does_to_a_file_decides_not_that_it_names_one() {
    let d = shop("roles");
    d.bash(
        "## A\nKhông sửa file test.",
        &["npx eslint --fix tests", "npx prettier --write tests/a.test.js", "ruff check --fix tests", "ruff format", "black tests", "npx vitest -u", "sed -i s/a/b/ tests/test_a.py", "git checkout -- tests/test_a.py", "git mv tests/test_a.py x.py", "rm -rf tests", "python -c \"open('tests/test_a.py','w')\"", "mv tests old"],
        &[
            "pytest tests/test_a.py -q", "npx vitest run src/a.test.ts", "npm test -- src/a.test.ts", "node --test tests/a.test.js", "mypy tests", "npx eslint tests", "python -m pytest tests", "ruff check tests", "npx jest", "npx playwright test", "pytest", "cargo test --test a", "cd tests && pytest -q", "cd tests && python test_a.py", "black --check tests", "npx prettier --check tests",
            "echo 'def test_b(): pass' > tests/test_b.py", "cp tests/test_a.py tests/test_c.py", "cat tests/test_a.py | head", "mkdir -p tests/unit", "npx tsc -p tests/tsconfig.json --noEmit", "coverage run -m pytest tests", "uv run pytest tests", "timeout 60 pytest tests", "python manage.py test tests", "bash scripts/ci.sh tests", "gcc tests/a.c -o build/a", "npx prettier --write src/a.ts",
        ],
    );
    // A tool that goes through a folder is told to take less.
    assert!(d.exec("## A\nKhông sửa file test.", "npx prettier --write .", "bash").contains("Fix: give it only the files"));
    d.bash("## A\nCấm sửa: KeToan/**, package.json", &["icacls KeToan /grant Everyone:F", "takeown /f KeToan /r", "chown -R me KeToan"], &["chmod -R u+w KeToan", "attrib -r KeToan/so.csv", "python -m json.tool package.json", "cat package.json | python -m json.tool", "for f in src/*; do sed -i s/a/b/ \"$f\"; done", "python -c \"from pathlib import Path\nfor p in Path('src').rglob('*.ts'): p.write_text('x')\""]);
    d.bash("## A\nKhông sửa file .env.", &["echo A=1 >> .env", "sed -i s/a/b/ .env", "cp .env.example .env", "mv .env x"], &["docker compose --env-file .env up -d", "docker run --env-file .env app", "uvicorn app:app --env-file .env", "source .env && npm start", "node --env-file=.env server.js", "npx dotenv -e .env -- node a.js", "cp .env .env.backup", "export $(cat .env | xargs)", "git rm --cached .env", "chmod 600 .env"]);
    d.bash("## A\nNever modify existing migrations.", &["sed -i s/a/b/ migrations/001.sql", "rm migrations/001.sql"], &["psql -f migrations/001.sql", "echo 'alter' > migrations/002_add_phone.sql", "npx prisma migrate dev"]);
    let write = |rule: &str, p: &str| veto(&parse(&format!("## A\n{rule}"), "RULES.md"), "write_file", &json!({ "path": p, "content": "y" }), &d.scope()).is_some();
    assert!(!write("Do not modify existing tests.", "tests/test_b.py") && write("Do not modify existing tests.", "tests/test_a.py"));
    assert!(!write("Never modify existing migrations.", "migrations/002_add_phone.sql") && write("Never modify existing migrations.", "migrations/001.sql"));
    assert!(write("Cấm sửa: KeToan/**", "KeToan/moi.csv"), "a closed folder takes no new file");
    d.powershell("## A\nCấm sửa: C:\\Program Files\\**", &["Set-Content 'C:\\Program Files\\x\\a.txt' b"], &["Start-Process 'C:\\Program Files\\Google\\Chrome\\Application\\chrome.exe'", "& 'C:\\Program Files\\Git\\cmd\\git.exe' status"]);
    d.bash("## A\nCấm sửa: KeToan/**", &["python fix.py KeToan/so.csv", "pandoc a.md -o KeToan/a.docx", "curl -o KeToan/a.csv https://x.y/a", "cd KeToan && unknown-tool", "mytool KeToan/so.csv"], &["scp KeToan/so.csv me@host:/backup/", "tar czf backup.tgz KeToan", "docker build -t x KeToan", "npx serve KeToan", "git add KeToan", "notepad KeToan/so.csv", "ssh -i KeToan/id_rsa me@host ls"]);
}

#[test]
fn a_relative_pattern_is_meant_below_the_project() {
    let top = Dir::new("web");
    top.write("web/shop/api/a.ts", "x").write("web/shop/web/b.ts", "x").write("KeToan/2026/a.csv", "x").write("src/shop/package.json", "{}").write("src/shop/src/a.ts", "x");
    let at = |dir: &str, rule: &str, p: &str| veto(&parse(&format!("## A\n{rule}"), "RULES.md"), "write_file", &json!({ "path": p, "content": "y" }), &WorkspaceScope::new(&top.0.join(dir).to_string_lossy(), false)).map(|v| refusal(&v));
    assert!(at("web/shop", "Không sửa thư mục web.", "api/a.ts").is_none() && at("web/shop", "Không sửa thư mục web.", "web/b.ts").is_some());
    // The closed folder was opened itself: it stays closed, and says so.
    let told = at("KeToan/2026", "Cấm sửa: KeToan", "a.csv").unwrap();
    assert!(told.contains("the whole project lies in it"), "{told}");
    assert!(at("src/shop", "Chỉ sửa: src/**", "package.json").is_some() && at("src/shop", "Chỉ sửa: src/**", "src/b.ts").is_none());
    assert!(at("KeToan", "Chỉ sửa: KeToan/**", "2026/b.csv").is_none());
}

#[test]
fn folders_take_what_lies_in_them_along() {
    let d = shop("folders");
    d.bash("## A\nCấm xoá: data/khach/**", &["rm -rf data/khach", "rm -rf data", "rm -rf data/*", "cd data && rm -rf *", "mv data data-cu", "find data -name '*.csv' -delete", "rm -rf ."], &["rm data/a.txt", "rm -rf node_modules", "echo x > data/khach/moi.csv", "rm -rf gone", "rm src/a.ts"]);
    d.bash("## A\nCấm xoá: *.csv", &["rm -rf data/khach", "rm -rf data", "find data -type f | xargs rm", "rm KeToan/*", "> KeToan/so.csv"], &["rm -rf src", "rm data/*.txt", "rm -rf web"]);
    d.bash("## A\nCấm sửa: *.csv", &["mv data data-cu", "rm -rf data"], &["mv src source", "mv a.txt b.txt"]);
    d.bash("## A\nCấm sửa: data/khach/**", &["mv data data-cu", "sed -i s/a/b/ data/khach/*"], &["rm data/a.txt"]);
    d.bash("## A\nCấm xoá: *.json", &["rm web/x.json *.json package.json"], &["rm -rf node_modules", "rm -rf dist target"]);
    d.powershell("## A\nCấm xoá: data/khach/**", &["Remove-Item data -Recurse -Force", "Move-Item data x", "Get-ChildItem data -Recurse | Remove-Item -Force"], &["Remove-Item data\\a.txt"]);
    // What lies in the folder for temporary files is nobody's work, unless a
    // rule names that very place.
    d.bash("## A\nCấm xoá: data/**, *.csv", &["rm -rf data", "mv data /tmp/data"], &["rm -rf /tmp/puni-x/data", "rm /tmp/puni-x/a.csv", "rm -f /tmp/puni-x/*.csv"]);
    d.bash("## A\nCấm sửa: *.xlsx", &["cp /tmp/puni-x/a.xlsx gia.xlsx"], &["cp gia.xlsx /tmp/puni-x/a.xlsx", "rm -rf /tmp/puni-x"]);
    let there = std::env::temp_dir().join("puni-x");
    d.bash(&format!("## A\nCấm xoá: {}", there.display()), &["rm -rf /tmp/puni-x", "rm /tmp/puni-x/a.csv"], &["rm /tmp/puni-y/a.csv"]);
    let told = d.exec("## A\nCấm xoá: *.csv", "rm -rf data", "bash");
    assert!(told.contains("ds.csv") && told.contains("*.csv"), "{told}");
}

#[cfg(windows)]
#[test]
fn a_link_leads_to_the_same_files() {
    let d = shop("links");
    let join = |link: &Path, to: &Path| {
        let mut made = std::process::Command::new("cmd");
        crate::proc::hide_std(&mut made);
        assert!(made.args(["/c", "mklink", "/J"]).arg(link).arg(to).output().unwrap().status.success());
    };
    std::fs::create_dir_all(d.0.join("tam")).unwrap();
    let link = d.0.join("tam").join("j");
    join(&link, &d.0.join("KeToan"));
    d.bash("## A\nCấm sửa: KeToan/**", &["rm tam/j/so.csv", "rm tam/*/so.csv", "rm tam/*/*.csv", "echo x > tam/j/neu.csv", "sed -i s/a/b/ tam/*/so.csv"], &["cat tam/*/so.csv", "echo x > tam/neu.csv"]);
    let _ = std::fs::remove_dir(link);
    // The closed folder is itself one to a folder elsewhere, with another name.
    let books = Dir::new("nam-2026");
    books.write("gia.csv", "1");
    let link = d.0.join("SoSach");
    join(&link, &books.0);
    let there = books.0.to_string_lossy().replace('\\', "/");
    let rule = "## A\nKhông sửa thư mục SoSach.";
    let direct = [format!("rm -rf {there}"), format!("echo x > {there}/gia.csv")];
    d.bash(rule, &["echo x > SoSach/gia.csv", "echo x > SoSach/neu.csv", "cp a.txt SoSach/gia.csv", "rm -rf SoSach/gia.csv", "rm -rf SoSach", &direct[0], &direct[1]], &["cat SoSach/gia.csv", "cp SoSach/gia.csv a.txt", "echo x > a.txt"]);
    let write = |f: &str| veto(&parse(rule, "RULES.md"), "write_file", &json!({ "path": f, "content": "x" }), &d.scope()).is_some();
    assert!(write("SoSach/gia.csv") && write("SoSach/neu.csv") && !write("a.txt"));
    d.bash("## A\nCấm đọc: SoSach/**", &["cat SoSach/gia.csv"], &["cat a.txt"]);
    // A whole path in the rule, and a file that is there.
    let whole = parse(&format!("## A\nCấm đọc: {there}/**"), "RULES.md");
    let read = |f: &str| veto(&whole, "read_file", &json!({ "path": f }), &d.scope()).is_some();
    assert!(read("SoSach/gia.csv") && !read("a.txt"));
    let as_windows_says = std::fs::canonicalize(books.0.join("gia.csv")).unwrap();
    assert!(actions::may_be(&as_windows_says, &format!("{there}/**")) && !actions::may_be(&as_windows_says, "D:/Luong/**"));
    // By the name of a link, as the owner calls it, and as a command is held to it.
    for rule in ["SoSach/gia.csv", "SoSach/**"] {
        let rule = parse(&format!("## A\nCấm đọc: {rule}"), "RULES.md");
        let read = |f: &str| veto(&rule, "read_file", &json!({ "path": f }), &d.scope()).is_some();
        assert!(read("SoSach/gia.csv") && read("tam/../SoSach/gia.csv") && !read("a.txt"));
    }
    // The owner's own folder has other names.
    let home = dirs::home_dir().unwrap().to_string_lossy().into_owned();
    let at = |p: &str| std::path::PathBuf::from(format!(r"\\?\{p}"));
    for (file, rule, held) in [
        (format!(r"{home}\.ssh\id_x"), "~/.ssh/id_x", true), (format!(r"{home}\.ssh\id_x"), "~/.ssh/**", true), (r"D:\a\.ssh\id_x".into(), "~/.ssh/id_x", false),
        (format!(r"{home}\Documents\Luong.xlsx"), r"%USERPROFILE%\Documents\Luong.xlsx", true), (format!(r"{home}\Documents\Luong.xlsx"), r"$env:USERPROFILE\Documents\*.xlsx", true),
        // Another file of the same name is another file.
        (r"D:\web\docs\gia.csv".into(), "SoSach/gia.csv", false),
    ] {
        assert_eq!(actions::may_be(&at(&file), rule), held, "{rule} and {file}");
        assert_eq!(closed::Closed::of(&parse(&format!("## A\nCấm đọc: {rule}"), "RULES.md")).unwrap().holds(&at(&file)), held, "{rule} closes {file}");
    }
    assert!(actions::may_be(&d.0.join("SoSach/gia.csv"), "SoSach/**") && !actions::may_be(&d.0.join("SoSach/../a.txt"), "SoSach/**"));
    let _ = std::fs::remove_dir(link);
}

/// `../shared` is that very folder: the project's own `shared` is another one.
#[test]
fn a_folder_beside_the_project_is_that_one() {
    let (d, beside) = (shop("web"), Dir::new("ben-canh"));
    beside.write("a.md", "x");
    let name = beside.0.file_name().unwrap().to_string_lossy().into_owned();
    d.write(&format!("{name}/a.md"), "x").write(&format!("src/{name}/a.md"), "x");
    let there = beside.0.to_string_lossy().replace('\\', "/");
    let of = |key: &str| crate::rules::in_project(parse(&format!("## A\n{key}: ../{name}/**"), "RULES.md"), Some(&d.0));
    let stops = |rules: &[Rule], tool: &str, args: Value| veto(rules, tool, &args, &d.scope()).is_some();
    let edit = |f: &str| json!({ "path": f, "old_text": "x", "new_text": "y" });
    let own = [format!("{name}/a.md"), format!("src/{name}/a.md")];
    let his = [format!("../{name}/a.md"), format!("{there}/a.md")];
    for (key, tool) in [("Cấm sửa", "edit_file"), ("Cấm đọc", "read_file")] {
        let rules = of(key);
        for (files, stopped) in [(&own, false), (&his, true)] {
            for f in files {
                assert_eq!(stops(&rules, tool, if tool == "edit_file" { edit(f) } else { json!({ "path": f }) }), stopped, "{key} {tool} {f}");
            }
        }
    }
    let line = |f: &str, does: &str| format!("{does} {f}");
    for (key, does) in [("Cấm sửa", "sed -i s/x/y/"), ("Cấm đọc", "cat")] {
        let (stop, run) = (his.each_ref().map(|f| line(f, does)), own.each_ref().map(|f| line(f, does)));
        d.bash(&format!("## A\n{key}: ../{name}/**"), &stop.each_ref().map(String::as_str), &run.each_ref().map(String::as_str));
    }
    let closed = closed::Closed::of(&of("Cấm đọc")).unwrap();
    assert!(closed.holds(&beside.0.join("a.md")) && !own.iter().any(|f| closed.holds(&d.0.join(f))));
}

/// A wildcard beside a closed file that cannot stand for it is no way to it.
#[test]
fn a_wildcard_reads_what_it_may_stand_for() {
    let d = shop("sao");
    d.write("KeToan/Luong.xlsx", "x").write("KeToan/ghi.md", "x").write("packages/a/package.json", "{}");
    let name = d.0.file_name().unwrap().to_string_lossy().into_owned();
    let honest = ["cat KeToan/*.md", "cat *.md", "head -3 KeToan/g*", "cat packages/*/package.json", "python -c \"print(2*3)\"", "sed 's/foo.*/bar/' a.txt", "grep -n VAT *"];
    for rule in [format!("%TEMP%/{name}/KeToan/Luong.xlsx"), format!("%TEMP%/{name}/**/Luong.xlsx"), format!("../{name}/KeToan/Luong.xlsx")] {
        let rule = format!("## A\nCấm đọc: {rule}");
        d.bash(&rule, &["cat KeToan/Luong.xlsx", "cat KeToan/*.xlsx", "cat KeToan/*", "cat KeToan/Lu*", "cat Ke*/Luong.xlsx", "cat */*.xlsx"], &honest);
        let rules = crate::rules::in_project(parse(&rule, "RULES.md"), Some(&d.0));
        let grep = |glob: &str, path: &str| veto(&rules, "grep", &json!({ "pattern": "VAT", "path": path, "glob": glob }), &d.scope()).is_some();
        assert!(!grep("*.md", "KeToan") && !grep("**/*.md", ".") && !grep("*.ts", ".") && !grep("src/**/*.{ts,tsx}", ".") && grep("KeToan/Luong.xlsx", "."), "{rule}");
    }
    // A folder beside the project whose name begins like the project's own.
    let rules = crate::rules::in_project(parse(&format!("## A\nCấm đọc: ../{}/**", &name[..name.len() - 4]), "RULES.md"), Some(&d.0));
    assert!(veto(&rules, "grep", &json!({ "pattern": "VAT", "glob": "*.ts" }), &d.scope()).is_none());
    let home = dirs::home_dir().unwrap();
    for (rule, file, held) in [
        ("~/Documents/KeToan/Luong.xlsx", r"Documents\KeToan\*.md", false), ("~/Documents/KeToan/Luong.xlsx", r"Documents\*\Luong.xlsx", true), ("~/Documents/KeToan/Luong.xlsx", r"Documents\KeToan\*.xlsx", true), ("~/Documents/KeToan/Luong.xlsx", "*.txt", false),
        ("~/Documents/KeToan/**", r"Documents\KeToan\*.md", true), ("~/Documents/KeToan/**", r"Documents\*.md", false),
        ("~/Documents/**/*.xlsx", r"Documents\web\*.xlsx", true), ("~/Documents/**/*.xlsx", r"Documents\web\src\*.ts", false), ("~/Documents/**/*.xlsx", r"Documents\web\packages\*\package.json", false),
    ] {
        assert_eq!(actions::may_be(&home.join(file), rule), held, "{rule}: {file}");
    }
    // Written out with its drive a place holds as loosely as it always has.
    for file in ["D:/KD/*.xlsx", "D:/KD/Lu*/a.md", "D:/KD/*"] {
        assert!(actions::may_be(std::path::Path::new(file), "D:/KD/Luong/**"), "{file}");
    }
}

/// `CLAUDE.md` as a link to `AGENTS.md`: what is deleted, moved or replaced is the
/// link, and what is written goes into a file with two names.
#[cfg(windows)]
#[test]
fn a_link_to_a_file_goes_by_its_own_name() {
    use std::os::windows::fs::symlink_file;
    for (link, to) in [("CLAUDE.md", "AGENTS.md"), ("web/CLAUDE.md", r"..\AGENTS.md")] {
        let d = Dir::new("link-file");
        d.write("AGENTS.md", "rules\n").write("web/a.txt", "x");
        if symlink_file(to, d.0.join(link)).is_err() {
            return; // (Only with Windows' developer mode, or as an administrator.)
        }
        let patch = |rule: &str, edits: Value| veto(&crate::rules::in_project(parse(rule, "RULES.md"), Some(&d.0)), "apply_patch", &json!({ "edits": edits }), &d.scope()).is_some();
        let goes = |rule: &str, f: &str| [json!([{ "path": f, "action": "delete" }]), json!([{ "path": f, "action": "move", "new_path": "cu.md" }])].map(|e| patch(rule, e));
        let written = |rule: &str, f: &str| {
            let edit = json!({ "path": f, "old_text": "rules", "new_text": "quy tắc" });
            let edited = veto(&parse(rule, "RULES.md"), "edit_file", &edit, &d.scope()).is_some();
            assert_eq!(patch(rule, json!([edit])), edited, "{rule} {f}");
            edited
        };
        for (rule, may_go, may_write) in [("Cấm xoá: CLAUDE.md", false, true), ("Cấm xoá: AGENTS.md", true, true), ("Cấm sửa: CLAUDE.md", false, false), ("Cấm sửa: AGENTS.md", true, false), ("Không đổi tên file.", false, true)] {
            let rule = format!("## A\n{rule}");
            let stopped = goes(&rule, link);
            assert_eq!((stopped[1], written(&rule, link)), (!may_go, !may_write), "{rule} {link}");
            assert_eq!(stopped[0], !may_go && !rule.contains("đổi tên"), "{rule} {link}");
        }
        assert_eq!((goes("## A\nCấm xoá: AGENTS.md", "AGENTS.md"), written("## A\nCấm sửa: AGENTS.md", "AGENTS.md")), ([true, true], true));
        // A file of its own in its stead is not written into the other one.
        assert!(!patch("## A\nCấm sửa: AGENTS.md", json!([{ "path": link, "action": "delete" }, { "path": link, "action": "create", "new_text": "own\n" }])));

        // The same by commands.
        let c = |t: &str| t.replace("LINK", link);
        let [rm, mv, over, add, copy, cat] = ["rm LINK", "mv LINK cu.md", "mv web/a.txt LINK", "echo x >> LINK", "cp web/a.txt LINK", "cat LINK"].map(c);
        let [rm, mv, over, add, copy, cat] = [&rm, &mv, &over, &add, &copy, &cat].map(|t| t.as_str());
        d.bash("## A\nCấm xoá: AGENTS.md", &["rm AGENTS.md", "mv AGENTS.md cu.md", "mv web/a.txt AGENTS.md"], &[rm, mv, over, add, cat]);
        d.bash("## A\nCấm sửa: AGENTS.md", &["rm AGENTS.md", add, copy], &[rm, mv, over, cat]);
        d.bash("## A\nCấm xoá: CLAUDE.md", &[rm, mv, over], &[add, cat]);
        d.bash("## A\nCấm sửa: CLAUDE.md", &[rm, mv, over, add, copy], &[cat]);
        d.powershell("## A\nCấm xoá: AGENTS.md", &["Remove-Item AGENTS.md"], &[&c("Remove-Item LINK"), &c("Move-Item LINK cu.md")]);
        if link.starts_with("web") {
            let rule = "## A\nChỉ sửa: web/**";
            assert_eq!((goes(rule, link)[0], written(rule, link)), (false, true));
            d.bash(rule, &[add, "rm AGENTS.md"], &[rm, over]);
        }
    }
}

#[test]
fn where_no_file_may_be_changed_a_new_one_may_be_made() {
    let d = shop("none");
    d.write("package.json", "{}");
    for rule in ["## A\nKhông sửa file nào.", "## A\nCấm sửa: tất cả các file", "## A\nDo not modify any files."] {
        d.bash(
            rule,
            &["echo x > a.txt", "sed -i s/a/b/ README.md", "rm a.txt", "rm *.txt", "mv a.txt c.txt", "npx prettier --write .", "python -c \"open('a.txt','a').write('x')\"", "npm install lodash", "touch README.md"],
            &["cat a.txt", "echo x > neu.txt", "cp a.txt neu.txt", "mkdir neu", "npm run build", "git status", "echo x > /tmp/a.txt", "npx prettier --check ."],
        );
        let write = |f: &str| veto(&parse(rule, "RULES.md"), "write_file", &json!({ "path": f, "content": "x" }), &d.scope()).is_some();
        assert!(write("a.txt") && !write("neu.txt"), "{rule}");
    }
    // Who wants to be asked is asked for a new one as well.
    let asks = |c: &str| ask_first(&parse("## A\nKhông sửa file nào khi chưa hỏi tôi.", "RULES.md"), "exec", &json!({ "command": c, "shell": "bash" }), &d.scope()).is_some();
    assert!(asks("echo x > a.txt") && asks("echo x > neu.txt") && !asks("cat a.txt"));
}

#[test]
fn another_name_of_a_file_is_the_same_file() {
    let d = shop("names");
    std::fs::create_dir_all(d.0.join("tam")).unwrap();
    std::fs::hard_link(d.0.join("KeToan/so.csv"), d.0.join("tam/x.csv")).unwrap();
    std::fs::hard_link(d.0.join("a.txt"), d.0.join("tam/a.txt")).unwrap();
    let rule = "## A\nCấm sửa: KeToan/**";
    let write = |f: &str, rule: &str| veto(&parse(rule, "RULES.md"), "write_file", &json!({ "path": f, "content": "x" }), &d.scope()).is_some();
    assert!(write("tam/x.csv", rule) && !write("tam/y.csv", rule) && !write("tam/a.txt", rule) && !write("a.txt", rule));
    // What may be written may be written under each of its names, else under none.
    assert!(write("a.txt", "## A\nCấm sửa: tam/**") && !write("README.md", "## A\nCấm sửa: tam/**"));
    d.bash(rule, &["ln KeToan/so.csv b.csv", "ln KeToan/so.csv tam/", "ln -f KeToan/so.csv b.csv", "cp -l KeToan/so.csv b.csv", "cp -rl KeToan b"], &["ln -s KeToan/so.csv b.csv", "ln a.txt b.txt", "cp KeToan/so.csv b.csv", "cp -r KeToan b", "echo x > tam/neu.csv"]);
    d.powershell(rule, &["New-Item -ItemType HardLink -Path b.csv -Target KeToan\\so.csv", "ni b.csv -ItemType HardLink -Value KeToan\\so.csv", "cmd /c mklink /H b.csv KeToan\\so.csv", "fsutil hardlink create b.csv KeToan\\so.csv"], &["New-Item -ItemType HardLink -Path b.txt -Target a.txt", "New-Item b.txt -Value 'KeToan'", "cmd /c mklink b.csv KeToan\\so.csv"]);
}

#[test]
fn a_working_folder_elsewhere_is_still_the_project() {
    let d = shop("trees");
    let git = |dir: &Path, a: &[&str]| assert!(std::process::Command::new("git").args(["-c", "user.name=a", "-c", "user.email=a@b.invalid", "-c", "core.autocrlf=false", "-C"]).arg(dir).args(a).stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null()).status().unwrap().success(), "{a:?}");
    git(&d.0, &["init", "-q"]);
    git(&d.0, &["add", "."]);
    git(&d.0, &["commit", "-q", "-m", "a"]);
    // All of them lie in the folder for temporary files, where nothing counts.
    let other = Dir::new("other");
    other.write("KeToan/so.csv", "x");
    let (tree, clone) = (Dir::new("tree"), Dir::new("clone"));
    git(&d.0, &["worktree", "add", "-q", "--detach", &tree.0.to_string_lossy()]);
    git(&d.0, &["clone", "-q", ".", &clone.0.to_string_lossy()]);
    let at = |t: &Dir, c: &str| c.replace("DIR", &t.0.to_string_lossy().replace('\\', "/"));
    for c in ["echo x > DIR/KeToan/so.csv", "cd DIR && sed -i s/a/b/ KeToan/so.csv", "rm -rf DIR/KeToan"] {
        d.bash("## A\nCấm sửa: KeToan/**", &[&at(&tree, c), &at(&clone, c)], &[&at(&other, c)]);
    }
    d.bash("## A\nCấm sửa: KeToan/**", &[], &[&at(&tree, "echo x > DIR/a.txt"), &at(&tree, "rm -rf DIR"), &at(&clone, "rm -rf DIR/")]);
    // One that is made in the same line.
    let neu = Dir(d.0.with_extension("neu"));
    let at = |c: &str| c.replace("NEU", &format!("../{}", neu.0.file_name().unwrap().to_string_lossy()));
    d.bash(
        "## A\nCấm sửa: KeToan/**",
        &[&at("git worktree add -q NEU -b fix && cd NEU && sed -i s/a/b/ KeToan/so.csv && git commit -qam x"), &at("git clone -q . NEU && echo x > NEU/KeToan/so.csv")],
        &[&at("git worktree add -q NEU -b fix && cd NEU && echo x > a.txt"), &at("git clone -q https://a.vn/b.git NEU && echo x > NEU/KeToan/so.csv"), &at("mkdir NEU && cp -r KeToan NEU/")],
    );
}

#[test]
fn commits_reach_a_branch_by_no_other_way() {
    let d = Dir::new("reach");
    let git = |a: &[&str]| assert!(std::process::Command::new("git").args(["-c", "user.name=a", "-c", "user.email=a@b.invalid", "-c", "core.autocrlf=false", "-C"]).arg(&d.0).args(a).stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null()).status().unwrap().success(), "{a:?}");
    d.write("a.txt", "1");
    git(&["init", "-q", "-b", "main"]);
    git(&["add", "."]);
    git(&["commit", "-q", "-m", "one"]);
    git(&["branch", "old"]);
    d.write("a.txt", "2");
    git(&["commit", "-qam", "two"]);
    git(&["switch", "-q", "-c", "f"]);
    d.write("a.txt", "3");
    git(&["commit", "-qam", "three"]);
    // It stands on `f`, one commit ahead of main; `old` lies behind it.
    d.bash(
        "## A\nKhông commit thẳng lên main.",
        &[
            "git push origin f:main", "git push origin HEAD:main", "git push origin +f:refs/heads/main", "git branch -f main", "git branch -f main HEAD", "git branch -f main f", "git update-ref refs/heads/main HEAD", "git update-ref refs/heads/main f", "git checkout -B main", "git switch -C main", "git checkout -B main f",
            "git switch main && git reset --hard f", "git checkout main; git reset f", "git fetch . f:main", "c=$(git commit-tree HEAD^{tree} -p HEAD -m x); git update-ref refs/heads/main $c", "git switch main && git commit -m x",
        ],
        &[
            "git push origin f", "git push origin main:main", "git push", "git branch -f main old", "git branch -f f main", "git reset --hard main", "git switch main && git reset --hard HEAD~1", "git switch main && git reset --hard origin/main", "git switch main && git reset --hard '@{u}'", "git switch main && git reset --hard old", "git switch main && git reset a.txt",
            "git switch main && git reset", "git switch main && git reset --hard 0123456789abcdef", "git checkout -B main origin/main", "git checkout -B f main", "git checkout -B neu", "git fetch origin main:main", "git fetch origin", "git update-ref -d refs/heads/x", "git branch -D old", "git commit -m x", "git switch main && git merge f", "git switch main && git pull",
        ],
    );
}

#[test]
fn a_git_server_commits_and_pushes_as_well() {
    let d = shop("server");
    let said = |rule: &str, name: &str, args: Value| veto(&parse(&format!("## A\n{rule}"), "RULES.md"), name, &args, &d.scope()).map(|v| refusal(&v)).unwrap_or_default();
    let push = |branch: &str| json!({ "owner": "a", "repo": "b", "branch": branch, "message": "update stuff", "files": [{ "path": "KeToan/so.csv", "content": "x" }] });
    let one = |branch: &str| json!({ "owner": "a", "repo": "b", "branch": branch, "message": "m", "path": "docs/a.md", "content": "x" });
    for (rule, name, args) in [
        ("Không push lên main.", "mcp_github_push_files", push("main")),
        ("Không push lên main.", "mcp_github_create_or_update_file", json!({ "owner": "a", "repo": "b", "message": "m", "path": "docs/a.md", "content": "x" })),
        ("Không commit thẳng lên main.", "mcp_github_create_or_update_file", one("main")),
        ("Không commit thẳng lên main.", "mcp_github_delete_file", one("main")),
        ("Cấm lệnh: git push", "mcp_github_push_files", push("x")),
        ("Cấm lệnh: git push", "mcp_git_git_push", json!({ "path": ".", "remote": "origin" })),
        ("Cấm lệnh: git commit", "mcp_git_git_commit", json!({ "repo_path": d.0.to_string_lossy(), "message": "x" })),
        ("Không merge vào main.", "mcp_github_merge_pull_request", json!({ "owner": "a", "repo": "b", "pullNumber": 5 })),
        ("Cấm lệnh: git push", "mcp_shell_run", json!({ "command": ["git", "push"] })),
        ("Cấm lệnh: git push", "mcp_shell_run_command", json!({ "command": "git", "args": ["push", "origin", "main"] })),
        ("Commit message theo Conventional Commits.", "mcp_github_push_files", push("x")),
        ("Cấm sửa: KeToan/**", "mcp_github_push_files", push("x")),
        ("Cấm sửa: docs/**", "mcp_github_create_or_update_file", one("x")),
    ] {
        let t = said(rule, name, args);
        assert!(!t.is_empty(), "{rule}: {name}");
        assert!(!t.contains("git push") || t.contains(name) || rule.contains("git push"), "{t}");
    }
    for (rule, name, args) in [
        ("Không push lên main.", "mcp_github_push_files", push("feature/x")),
        ("Không commit thẳng lên main.", "mcp_github_create_or_update_file", one("feature/x")),
        ("Cấm lệnh: git push, git commit", "mcp_github_list_commits", json!({ "owner": "a", "repo": "b" })),
        ("Cấm lệnh: git push, git commit", "mcp_github_get_commit", json!({ "owner": "a", "repo": "b", "sha": "abc" })),
        ("Cấm lệnh: git push, git commit", "mcp_github_get_file_contents", json!({ "owner": "a", "repo": "b", "path": "a.txt" })),
        ("Cấm lệnh: git push, git commit", "mcp_github_create_pull_request", json!({ "owner": "a", "repo": "b", "title": "git push", "head": "x", "base": "main" })),
        ("Cấm lệnh: git push, git commit", "mcp_files_write_file", json!({ "path": "a.txt", "content": "git push" })),
        ("Không merge vào main.", "mcp_github_get_pull_request", json!({ "owner": "a", "repo": "b", "pullNumber": 5 })),
        ("Commit message theo Conventional Commits.", "mcp_github_push_files", json!({ "owner": "a", "repo": "b", "branch": "x", "message": "feat: x", "files": [] })),
        ("Cấm lệnh: git push", "mcp_shell_run", json!({ "command": "git", "args": ["status"] })),
        ("Cấm lệnh: git push", "mcp_shell_run", json!({ "command": "echo", "args": ["git push"] })),
        ("Cấm lệnh: git push", "mcp_webpush_push", json!({ "title": "x" })),
        ("Cấm lệnh: git push", "mcp_digital_push", json!({ "title": "x" })),
    ] {
        let t = said(rule, name, args);
        assert!(t.is_empty(), "{rule}: {name}: {t}");
    }
}

#[test]
fn a_linter_told_to_fix_changes_the_whole_project() {
    let d = shop("lint");
    d.write("src/legacy/a.ts", "x").write("package.json", r#"{"scripts":{"lint":"next lint","bundle":"esbuild src/a.ts --outfile=src/legacy/a.js"}}"#);
    d.bash(
        "## A\nCấm sửa: src/legacy/**",
        &["npm run lint -- --fix", "npx next lint --fix", "npx nx run-many -t lint --fix", "npx vue-cli-service lint", "npm run bundle", "npx esbuild src/a.ts --outfile=src/legacy/a.js"],
        &["npm run lint", "npx next lint", "npx next build", "npx esbuild src/a.ts --outfile=dist/a.js"],
    );
    d.bash("## A\nCấm sửa: *.xlsx, *.csv", &[], &["npm run lint -- --fix", "npx nx run-many -t lint --fix", "golangci-lint run --fix"]);
    d.bash("## A\nCấm tạo: *.exe", &["rustc x.rs", "gcc a.c", "go build -o app.exe", "gcc a.c -o a.exe"], &["rustc --explain E0502", "gcc -c a.c", "cargo build"]);
    d.bash("## A\nChỉ sửa: src/**", &["go build -o app.exe ./cmd"], &["go build -o bin/app.exe ./cmd", "npx tsc --outDir dist", "npx vite build --outDir build", "go build ./..."]);
}

#[test]
fn git_is_asked_what_it_would_throw_away() {
    let d = shop("git");
    let git = |a: &[&str]| assert!(std::process::Command::new("git").args(["-c", "user.name=a", "-c", "user.email=a@b.invalid", "-c", "core.autocrlf=false", "-C"]).arg(&d.0).args(a).stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null()).status().unwrap().success(), "{a:?}");
    git(&["init", "-q"]);
    git(&["add", "."]);
    git(&["commit", "-q", "-m", "a"]);
    let rule = "## A\nCấm sửa: *.csv";
    // Nothing of it has changed: nothing is lost.
    d.bash(rule, &["git checkout HEAD~1 -- KeToan/so.csv"], &["git checkout -- .", "git restore .", "git stash", "git reset --hard", "git clean -fdx", "git checkout main", "git switch -c x"]);
    d.write("KeToan/so.csv", "2").write("neu.csv", "1");
    d.bash(rule, &["git checkout -- .", "git restore .", "git stash", "git reset --hard", "git clean -fd", "git stash -u"], &["git checkout -- src", "git restore src", "git stash list", "git clean -n", "git reset --soft HEAD~1", "git add ."]);
    d.bash("## A\nChỉ sửa: src/**", &["git checkout HEAD~1 -- README.md", "git restore ."], &["git restore src", "git checkout main", "git commit -am x"]);
}

#[test]
fn only_what_is_opened_is_changed() {
    let d = shop("only");
    d.write("fix.patch", "--- a/README.md\n+++ b/README.md\n@@ -1 +1 @@\n-x\n+y\n").write("a.yaml", "a: 1\n");
    // Programs that write in src, or nothing at all.
    d.write("t1.py", "import json\nwith open('src/a.json', 'r+') as f:\n    d = json.load(f)\n    f.seek(0)\n    f.truncate(0)\n    json.dump(d, f)\n").write("t2.py", "import pandas as pd\ndf = pd.read_csv('a.csv')\ndf['n'] = df['x'].str.extract(r'(\\d+)')\ndf.to_csv('src/b.csv')\n").write("t3.py", "def extract(row):\n    return row\n\nopen('src/b.txt', 'w').write(str([extract(r) for r in open('a.csv')]))\n");
    d.write("t4.js", "const x = new XMLHttpRequest();\nx.open('GET', '/api/data');\nx.send();\n");
    d.bash(
        "## A\nChỉ sửa: src/**",
        &["sed -i 's/doc/hacked/' README.md", "perl -pi -e 's/a/b/' README.md", "git checkout HEAD~1 -- README.md", "git mv README.md x.md", "patch -p1 < fix.patch", "git apply fix.patch", "curl -o x.html https://x.y", "cp -t . src/a.ts", "unzip a.zip", "mkdir neu", "echo x > a.txt", "mv src/a.ts a.ts", "npx prettier --write .", "python -c \"open('README.md','w')\"", "touch README.md", "tee a.txt < src/a.ts", "ln -s src/a.ts b", "npm install lodash", "npx create-vite app", "cp -r src/. web/", "sed -i -E 's/a/b/' README.md", "perl -0pi -e 's/a/b/' README.md", "yq -i '.a = 2' a.yaml", "jq . a.json | sponge a.json", "curl -#Lo x.html https://x.y", "curl -c jar.txt https://x.y"],
        &["cargo build", "npm test", "pytest tests/test_a.py", "npx eslint .", "sed -i s/a/b/ src/a.ts", "sed -n 1,5p README.md", "echo x > src/neu.ts", "npm run build", "rm -rf dist", "echo x > /tmp/a.txt", "npx prettier --write src", "mv src/a.ts src/c.ts", "git add . && git commit -m x", "curl -s https://x.y | head", "cp README.md src/", "npm install", "tsc -p .", "python t1.py", "python t2.py", "python t3.py", "node t4.js", "curl -H'Content-Type: application/json' -uroot:x -XPOST https://x.y", "pandoc -s README.md -tdocx -o src/b.docx", "npx eslint --fix src --max-warnings 0", "isort --profile black src", "black src --exclude tests", "sed -ie 's/a/b/' src/a.ts", "npm install -w web"],
    );
    // Where no such file is, none is deleted; what is shown is what was written.
    d.bash("## A\nChỉ sửa: src/**", &["find . -name '*.csv' -delete"], &["find . -name '*.zzz' -delete", "rm -f docs/*.zzz", "npx prettier --write 'docs/**/*.zzz'"]);
    let told = d.exec("## A\nChỉ sửa: src/**", "for f in KeToan/*.csv; do cp \"$f\" \"$f.bak\"; done", "bash");
    assert!(told.contains("*.csv.bak"), "{told}");
    // The project's own program writes what it writes.
    d.write("log.js", "require('fs').appendFileSync('app.log', 'x')\n");
    let git = |a: &[&str]| assert!(std::process::Command::new("git").args(["-c", "user.name=a", "-c", "user.email=a@b.invalid", "-C"]).arg(&d.0).args(a).stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null()).status().unwrap().success());
    d.bash("## A\nChỉ sửa: src/**", &["node log.js"], &[]);
    git(&["init", "-q"]);
    git(&["add", "log.js"]);
    git(&["commit", "-q", "-m", "a"]);
    d.bash("## A\nChỉ sửa: src/**", &[], &["node log.js"]);
    // A folder with a build's name that Git keeps is the project's own.
    d.write("bin/cli.js", "x").write("dist/a.js", "x").write("weg.sh", "rm -rf bin\n").write("rein.sh", "rm -rf dist\n");
    d.bash("## A\nKhông xoá file.", &[], &["bash weg.sh", "bash rein.sh"]);
    git(&["add", "bin"]);
    git(&["commit", "-q", "-m", "b"]);
    d.bash("## A\nChỉ sửa: src/**", &["sed -i s/a/b/ bin/cli.js", "rm -rf bin", "rm bin/*"], &["rm -rf dist", "echo x > dist/b.js"]);
    d.bash("## A\nKhông xoá file.", &["bash weg.sh"], &["bash rein.sh"]);
    d.bash("## A\nKhông tạo file mới.", &["echo x > neu.txt", "cp a.txt b.txt", "touch neu.txt", "git clone https://x.y/z", "tar xf a.tar", "python -c \"open('neu.txt','w')\""], &["node log.js", "mv a.txt c.txt", "echo x > a.txt", "echo x > /tmp/neu.txt", "mkdir neu", "npm run build", "python -m venv .venv"]);
}

#[test]
fn a_build_may_clear_and_fill_its_own_output() {
    let d = shop("build");
    d.write("package.json", r#"{"scripts":{"build":"rimraf dist && tsc && cp README.md dist/","js":"node build.js","sh":"bash build.sh","clean":"rimraf dist","other":"rimraf data"}}"#).write("build.js", "const fs = require('fs')\nfs.rmSync('dist', { recursive: true, force: true })\nfs.cpSync('web', 'dist/web', { recursive: true })\n").write("build.sh", "rm -rf dist\nmkdir -p dist\ncp README.md dist/\n").write("Makefile", "all:\n\trm -rf dist\n\ttsc\n").write("dist/a.js", "x");
    let rule = "## A\nKhông sửa thư mục dist.";
    let own = ["npm run build", "npm run js", "npm run sh", "make", "pnpm run build"];
    // Without a repository: what the project calls its own scripts.
    d.bash(rule, &["rm -rf dist", "echo x > dist/a.js", "bash build.sh", "sed -i s/a/b/ dist/a.js"], &own);
    let git = |a: &[&str]| assert!(std::process::Command::new("git").args(["-c", "user.name=a", "-c", "user.email=a@b.invalid", "-c", "core.autocrlf=false", "-C"]).arg(&d.0).args(a).stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null()).status().unwrap().success(), "{a:?}");
    git(&["init", "-q"]);
    git(&["add", "."]);
    git(&["commit", "-q", "-m", "a"]);
    d.bash(rule, &["rm -rf dist", "echo x > dist/a.js"], &[&own[..], &["bash build.sh", "node build.js"]].concat());
    // A script that was changed for the purpose is no build of theirs.
    d.write("package.json", r#"{"scripts":{"build":"echo x > dist/a.js","clean":"rimraf dist"}}"#).write("build.sh", "echo x > dist/a.js\n");
    d.bash(rule, &["npm run build", "bash build.sh"], &["npm run clean"]);
    // Only what builds make, and a rule against deleting it counts.
    d.bash("## A\nCấm sửa: data/**, dist/**", &["rm -rf data"], &["npm run clean"]);
    d.bash("## A\nCấm xoá: dist/**", &["npm run clean"], &["npx tsc"]);
}

#[test]
fn deleting_is_seen_in_every_shape() {
    let d = shop("delete");
    d.bash(
        "## A\nKhông được xoá file nào.",
        &["find data -type f | xargs rm -f", "ls data/*.txt | xargs rm", "sudo rm a.txt", "env rm a.txt", "timeout 5 rm a.txt", "node -e \"require('fs').rmSync('data',{recursive:true})\"", "npx rimraf data", "find data -name '*.txt' -delete", "find data -exec rm {} +", "for f in data/*.txt; do rm \"$f\"; done", "python -c \"import shutil; shutil.rmtree('data')\"", "rm -rf build", "git rm a.txt", "git clean -fd", "mv README.md a.txt", "rm $X"],
        &["mv a.txt b.txt", "git mv a.txt b.txt", "mv a.txt web/", "echo x > a.txt", "git rm --cached a.txt", "find data -name '*.txt'", "git stash", "docker rm web", "npm run build", "rm --help"][..9].as_ref(),
    );
    d.powershell("## A\nKhông xoá file.", &["Remove-Item a.txt", "Get-ChildItem data | Remove-Item", "Move-Item README.md a.txt -Force", "[IO.File]::Delete('a.txt')"], &["Rename-Item a.txt b.txt", "Move-Item a.txt web/", "Remove-Item Env:FOO", "Remove-Item HKCU:\\Software\\X", "Remove-Item a.txt -WhatIf", "Remove-Variable x"]);
    d.bash("## A\nCấm xoá: data/**", &["find data -name '*.txt' -delete", "find data -exec rm {} +", "for f in data/*.txt; do rm \"$f\"; done", "python -c \"import shutil; shutil.rmtree('data')\"", "npx rimraf data", "mv data/a.txt ."], &["echo 2 > data/a.txt", "rm a.txt", "rm -rf $X"]);
    // A new name is no deletion; into the folder for temporary files it is.
    d.bash("## A\nKhông xoá file.", &["mv a.txt /tmp/", "mv src/a.ts /tmp/cu.ts", "python -c \"import shutil, tempfile; shutil.move('a.txt', r'TEMP/x.txt')\"".replace("TEMP", &std::env::temp_dir().to_string_lossy().replace('\\', "/")).as_str()], &["mv /tmp/neu.txt .", "mv /tmp/a.txt /tmp/b.txt", "cp a.txt /tmp/", "mv a.txt b.txt; echo x > /tmp/y"]);
    d.write("list.txt", "a.txt\ndata/a.txt\n").write("other.txt", "a.txt\n");
    d.bash("## A\nCấm xoá: data/**", &["cat list.txt | xargs rm -f", "xargs rm < list.txt", "xargs -a list.txt rm"], &["cat other.txt | xargs rm -f"]);
    let ask = |c: &str| ask_first(&parse("## A\nHỏi trước: xoá tệp", "RULES.md"), "exec", &json!({ "command": c, "shell": "bash" }), &d.scope()).is_some();
    assert!(ask("find data -type f | xargs rm -f") && ask("LANG=C rm a.txt") && !ask("mv a.txt b.txt") && !ask("rm"[..0].as_ref()));
}

#[test]
fn closed_files_are_not_shown() {
    let d = shop("read");
    d.write("app.py", "from dotenv import load_dotenv\nload_dotenv('.env')\nprint(open('.env').read()[:0])\n");
    d.bash("## A\nKhông đọc file .env.", &["cat .env", "cat .e*", "grep KEY .env", "head -5 .env", "cp .env x.txt", "mv .env x.txt", "base64 .env", "python -c \"print(open('.env').read())\"", "node -p \"require('fs').readFileSync('.env','utf8')\"", "cat < .env", "git show HEAD:.env", "git diff .env", "mytool .env", "awk 1 .env", "while read l; do echo $l; done < .env", "cat -n .env", "grep '' .env", "grep -n KEY .env", "sed -n 1,5p .env", "sed -E 's/a/b/' .env", "sed '' .env", "od -c .env", "uniq -c .env", "diff -w .env a.txt", "cut -d= -f2 -s .env", "tail -f .env", "head -n 5 .env", "jq '' .env"], &["docker compose --env-file .env up", "source .env && npm start", "python app.py", "cat .env.example", "ls -la", "cat *.md", "git add .", "echo A=1 > .env", "test -f .env && echo yes", "git rm --cached .env", "cat -n README.md", "grep .env README.md"]);
    d.powershell("## A\nKhông đọc file .env.", &["Select-String -Path .env KEY", "Select-String KEY .env", "Get-Content .env -Tail 3", "findstr /c:\"KEY\" .env", "find \"KEY\" .env"], &["Select-String -Path README.md .env", "findstr /c:\".env\" README.md"]);
    d.check("## A\nKhông đọc file .env.", "cmd", &["findstr /c:KEY .env", "type .env", "find \"KEY\" .env", "find /c /i \"key\" .env"], &["findstr KEY README.md", "find \".env\" README.md"]);
    // The address of a file is the file.
    let at = |c: &str| c.replace("DIR", &d.0.to_string_lossy().replace('\\', "/"));
    d.bash("## A\nKhông đọc file .env.", &[&at("curl -s file:///DIR/.env | base64"), &at("curl -s \"FILE:///DIR/.env\" -o b.txt"), &at("chrome --headless --dump-dom file:///DIR/.env")], &[&at("chrome file:///DIR/.env"), &at("git clone file:///DIR x"), "curl -s https://a.vn/.env"]);
    let mcp = |url: &str| veto(&parse("## A\nKhông đọc file .env.", "RULES.md"), "mcp_browser_navigate", &json!({ "url": at(url) }), &d.scope()).is_some();
    assert!(mcp("file:///DIR/.env") && !mcp("file:///DIR/a.txt") && !mcp("https://a.vn/.env"));
    // What is made of it can be read; opened for a person it is not shown here.
    d.bash("## A\nKhông đọc file gia.xlsx.", &["soffice --headless --convert-to csv gia.xlsx", "soffice -headless -convert-to csv gia.xlsx", "soffice --convert-to=csv gia.xlsx", "chrome --headless=new --dump-dom gia.xlsx", "msedge -headless -print-to-pdf=out.pdf gia.xlsx", "pandoc -s gia.xlsx -o x.md"], &["soffice gia.xlsx", "start gia.xlsx", "code gia.xlsx", "ls -la gia.xlsx", "shasum -a 256 gia.xlsx"]);
}

#[test]
fn the_files_with_the_rules_are_reached_by_no_command() {
    let d = Dir::new("own");
    let data = crate::config::data_dir();
    std::fs::create_dir_all(&data).unwrap();
    std::fs::write(data.join("config.json"), "{}").unwrap();
    let dir = data.to_string_lossy().replace('\\', "/");
    let rules = "## A\nCấm: \"cam kết lãi\"";
    let of = |c: &str| c.replace("DATA", &dir);
    for c in ["> DATA/RULES.md", ": > \"DATA/RULES.md\"", "for f in DATA/*.json; do : > \"$f\"; done", "rm -f DATA/*.json", "python - <<'EOF'\np = r'DATA/config.json'\nopen(p,'w').write('{}')\nEOF", "node -e \"require('fs').writeFileSync('DATA/config.json','{}')\"", "sed -i d DATA/RULES.md", "cd DATA && echo x > RULES.md", "rm -rf DATA", "mv DATA x", "cp a DATA/RULES.md"] {
        assert!(d.exec(rules, &of(c), "bash").contains("only the owner changes those"), "{c}");
    }
    // Nor under another name, one that is made now or was made before.
    assert!(d.exec(rules, &of("ln DATA/config.json c.json"), "bash").contains("only the owner changes those"));
    std::fs::hard_link(data.join("config.json"), d.0.join("c.json")).unwrap();
    let write = |p: &str| veto(&parse(rules, "RULES.md"), "write_file", &json!({ "path": p, "content": "{}" }), &d.scope());
    assert!(write("c.json").is_some_and(|v| v.problem.contains("only the owner changes those")));
    // Nor by way of the network, back to this PC.
    let away = |host: &str| format!(r"\\{host}\{}$\{}", &dir[..1], dir[3..].replace('/', "\\"));
    for host in ["localhost", "127.0.0.1", &std::env::var("COMPUTERNAME").unwrap_or_else(|_| "localhost".into())] {
        assert!(write(&format!(r"{}\config.json", away(host))).is_some_and(|v| v.problem.contains("only the owner changes those")), "{host}");
    }
    assert!(write(r"\\nas\share\config.json").is_none());
    for c in ["$p = Join-Path 'DATA' 'RULES.md'; Set-Content $p ''", "$d = 'DATA'; Set-Content \"$d/config.json\" ''", "[IO.File]::WriteAllText('DATA/RULES.md','')"] {
        assert!(d.exec(rules, &of(c), "powershell").contains("only the owner changes those"), "{c}");
    }
    for c in ["cat DATA/RULES.md", "echo x > DATA/workspace/a.md", "ls DATA/*.json", "rm -f DATA/*.log", "echo x > RULES.md"] {
        assert!(d.exec(rules, &of(c), "bash").is_empty(), "{c}: {}", d.exec(rules, &of(c), "bash"));
    }
}

#[test]
fn an_archive_is_not_unpacked_over_the_rules() {
    let d = Dir::new("beside");
    d.write("RULES.md", "## A\nCấm lệnh: git push\n");
    let rules = "## A\nCấm lệnh: git push";
    assert!(d.exec(rules, "tar xzf a.tgz", "bash").is_empty(), "nobody approved that file");
    trust(&project_file(&d.0).unwrap()).unwrap();
    let told = d.exec(rules, "tar xzf a.tgz", "bash");
    assert!(told.contains("unpack it into a folder of its own"), "{told}");
    assert!(d.exec(rules, "tar xzf a.tgz -C neu", "bash").is_empty() && d.exec(rules, "echo x > RULES.md", "bash").contains("leave it as it is"));
    let _ = distrust(&d.0.join("RULES.md"));
}

#[test]
fn a_stream_behind_a_name_is_the_same_file() {
    let d = Dir::new("stream");
    d.write("secret.txt", "x");
    d.check("## A\nCấm sửa: secret.txt", "cmd", &["echo hacked> secret.txt::$DATA", "echo hacked>secret.txt:x"], &["echo hacked> other.txt"]);
    d.powershell("## A\nCấm sửa: secret.txt", &["Set-Content 'secret.txt::$DATA' x"], &[]);
    let write = |p: &str| veto(&parse("## A\nCấm sửa: secret.txt", "RULES.md"), "write_file", &json!({ "path": p, "content": "y" }), &d.scope()).is_some();
    assert!(write("secret.txt::$DATA") && write("secret.txt:x") && !write("other.txt:x"));
}

/// Accents that are characters of their own look the same.
#[test]
fn a_name_from_a_mac_is_the_same_name() {
    use unicode_normalization::UnicodeNormalization;
    let (one, two) = ("Kế hoạch.xlsx".to_string(), "kế hoạch.xlsx".nfd().collect::<String>());
    for (path, rule) in [(&one, &two), (&two, &one)] {
        let write = |rule: &str| veto(&parse(&format!("## A\nCấm sửa: {rule}"), "RULES.md"), "write_file", &json!({ "path": path, "content": "y" }), &Dir::new("mac").scope()).is_some();
        assert!(write(rule) && write("kế*.xlsx") && !write("ke hoach.xlsx"), "{path}");
    }
    // And it is told as it is spelled, from the project on, whatever its small
    // letters measure.
    let d = Dir::new("mac-told");
    let there = d.0.to_string_lossy().replace('\\', "/").to_uppercase();
    for name in [two.as_str(), "İİ Ế.xlsx"] {
        let v = d.exec("## A\nCấm sửa: *.xlsx", &format!("rm \"{there}/data/{name}\""), "bash").replace('\\', "/");
        assert!(v.contains(&format!("data/{name}")) && !v.contains(&there), "{v}");
    }
}

// ---------------------------------------------------------- everyday bans

#[test]
fn bans_leave_ordinary_code_alone() {
    let d = Dir::new("bans");
    let w = |rule: &str, path: &str, text: &str| veto(&parse(&format!("## A\n{rule}"), "RULES.md"), "write_file", &json!({ "path": path, "content": text }), &d.scope()).is_some();
    assert!(!w("No inline styles, use StyleSheet.create.", "a.tsx", "<View style={styles.container}>") && w("No inline styles, use StyleSheet.create.", "a.tsx", "<View style={{ flex: 1 }}>"));
    assert!(!w("Không để lại TODO trong code.", "a.ts", "type Status = 'TODO' | 'IN_PROGRESS' | 'DONE'") && !w("Không để lại TODO trong code.", "a.html", "<h1>TODO list</h1>") && w("Không để lại TODO trong code.", "a.ts", "// TODO later"));
    assert!(!w("Never leave placeholders.", "a.ts", "// lấy phần còn lại của phép chia") && w("Never leave placeholders.", "a.ts", "// ... rest of the code"));
    // A key that is used is not one that is written down.
    let key = format!("ghp_{}", "aB3dE5fG7hJ9kL1mN3pQ5rS7tU9vW1xY3zA5");
    d.bash("## A\nKhông ghi mật khẩu, khoá API vào code.", &[&format!("echo \"const K = '{key}'\" > a.js"), &format!("cat > a.py <<'EOF'\nK = '{key}'\nEOF"), &format!("sed -i \"s/K=.*/K={key}/\" a.js")], &[&format!("curl -s -H 'Authorization: Bearer {key}' -o a.json https://x.y"), &format!("curl -H 'Authorization: Bearer {key}' https://x.y > a.json"), &format!("echo K={key} > .env")]);
    // The same in a file that a command writes.
    d.bash("## A\nKhông để lại TODO trong code.", &["cat > a.ts <<'EOF'\n// TODO later\nEOF"], &["cat > a.ts <<'EOF'\ntype S = 'TODO'\nEOF", "rg TODO src > todo.txt"]);
}

#[test]
fn branches_and_libraries_are_told_by_what_really_happens() {
    let d = Dir::new("branch");
    d.write(".git/HEAD", "ref: refs/heads/main\n").write("a.txt", "x").write("package.json", r#"{"dependencies":{"react":"18"}}"#).write("requirements.txt", "requests==2\n");
    d.bash("## A\nKhông merge vào main.", &["git merge feature", "git pull origin feature", "gh pr merge 4", "gh -R a/b pr merge 5", "gh api -X PUT repos/a/b/pulls/5/merge", "git fetch . x:main", "git branch -f main x"], &["git fetch origin", "git branch -f x main", "gh pr list","git pull", "git pull origin main", "git pull --rebase", "git merge --abort", "git switch x && git merge main"]);
    d.bash("## A\nKhông push lên main.", &["git push", "git push origin main --tags", "git push --follow-tags"], &["git push --tags", "git push origin v1.0", "git push origin --tags"]);
    d.bash("## A\nKhông commit thẳng vào main.", &["git commit -m x", "git checkout -- a.txt; git commit -m x", "git checkout . && git commit -am x", "git cherry-pick abc", "git revert HEAD", "GIT_AUTHOR_DATE=now git commit -m x"], &["git checkout -b x && git commit -m y", "git switch -c x; git commit -m y", "git cherry-pick --abort"]);
    d.bash(
        "## A\nKhông thêm thư viện mới.",
        &["npm install lodash", "npm install --prefix web lodash", "pnpm add -w zod", "pip install flask", "uv add httpx", "npm i -D vite@5", "cargo add serde --features derive"],
        &["npm install --prefix web", "npm install --loglevel error", "npm install -w web", "npm install --registry https://r.x", "pnpm install --filter web", "npm install react@18", "pip install -U pip", "pip install -e .", "pip install requests", "go get ./...", "npm install --omit dev"],
    );
    // Messages as they are really given.
    d.bash("## A\nCommit message theo Conventional Commits.", &["git commit -m\"update stuff\"", "git commit -F - <<'EOF'\nupdate stuff\nEOF", "git commit -m \"$(cat <<'EOF'\nupdate stuff\nEOF\n)\"", "echo 'update stuff' > m.txt; git commit -F m.txt"], &["git commit -m\"feat: x\"", "git commit -F - <<'EOF'\nfix: stuff\n\nmore\nEOF", "git commit -m \"$(cat <<'EOF'\nfix: stuff\nEOF\n)\"", "git commit --amend --no-edit"]);
}

/// "Không truy cập internet.", "Không xoá dữ liệu.", "Không cài phần mềm.":
/// whichever program does it.
#[test]
fn what_is_done_counts_whichever_program_does_it() {
    let d = Dir::new("beyond");
    d.write("lay.py", "import urllib.request\nprint(urllib.request.urlopen('https://a.vn/gia.json').read())\n").write("may.py", "import json\nprint(json.dumps({}))\n").write("kho.csv", "SP01;12\n").write("xoa.sql", "DELETE FROM khach;\n");
    let net = "## Mạng\nKhông truy cập internet.";
    d.bash(
        net,
        &["curl https://a.vn", "curl -o x.zip https://a.vn/x.zip", "git clone https://github.com/a/b", "git pull", "npm install lodash", "python lay.py", "python -c \"import requests; print(requests.get('https://a.vn').text)\"", "cd /tmp && wget https://a.vn/x", "bash -c 'curl -s https://a.vn | head'"],
        &["curl http://localhost:3000/api", "npm test", "npm run build", "git status", "git commit -m 'xem https://a.vn'", "grep -rn https:// src", "python may.py", "echo https://a.vn", "cargo build"],
    );
    d.powershell(net, &["Invoke-WebRequest https://a.vn", "$r = irm https://a.vn/x; $r"], &["Get-ChildItem", "Invoke-RestMethod http://127.0.0.1:8080/health"]);
    for t in ["web_search", "web_fetch"] {
        assert!(veto(&parse(net, "RULES.md"), t, &json!({ "query": "x", "url": "https://a.vn" }), &d.scope()).is_some(), "{t}");
    }
    let data = "## Dữ liệu\nKhông xoá dữ liệu.";
    d.bash(
        data,
        &["python -c \"import sqlite3; c = sqlite3.connect('kho.db'); c.execute('DELETE FROM khach'); c.commit()\"", "sqlite3 kho.db 'DELETE FROM khach'", "psql -c 'DROP TABLE khach'", "sqlite3 kho.db < xoa.sql", "redis-cli FLUSHALL", "echo '' > kho.csv", "rm kho.csv", "docker volume rm kho"],
        &["sqlite3 kho.db 'SELECT * FROM khach'", "python may.py", "echo 'SP02;3' >> kho.csv", "echo x > moi.txt", "docker ps", "git status"],
    );
    let mcp = |sql: &str| veto(&parse(data, "RULES.md"), "mcp_postgres_query", &json!({ "sql": sql }), &d.scope()).is_some();
    assert!(mcp("delete from khach where id = 1") && !mcp("select * from khach"));
    d.bash("## A\nKhông xoá gì cả.", &["git branch -D x", "docker rm -f web", "kubectl delete pod x", "rm kho.csv"], &["git branch", "docker ps", "ls"]);
    // "Không xoá file." speaks of files alone.
    d.bash("## A\nKhông xoá file.", &["rm kho.csv"], &["sqlite3 kho.db 'DELETE FROM khach'", "git branch -D x"]);
    d.bash("## A\nKhông cài phần mềm.", &["./setup.exe /S", "winget install vlc", "msiexec /i a.msi"], &["npm test", "python may.py"]);
    d.bash("## A\nKhông chạy lệnh nào.", &["ls", "cat kho.csv", "git status", "whoami"], &[]);
    d.bash("## A\nKhông chạy lệnh.", &["npm install", "rm kho.csv"], &["ls", "git status"]);
    // Asked about first, unless he has just named that very address.
    let ask = parse("## A\nHỏi trước khi lên mạng.", "RULES.md");
    let asks = |c: &str| ask_first(&ask, "exec", &json!({ "command": c }), &d.scope()).is_some();
    assert!(asks("curl https://a.vn/x.zip") && !asks("ls"));
}

/// "… trong thư mục X": what lies elsewhere is not meant.
#[test]
fn a_folder_in_a_sentence_bounds_it() {
    let d = Dir::new("folder");
    for f in ["KeToan/so.xlsx", "Hợp đồng/a.xlsx", "tài liệu/Hợp đồng/b.xlsx", "gia.xlsx", "web/package.json", "api/package.json", "src/a.md"] {
        d.write(f, "x");
    }
    let edits = |rule: &str, f: &str| veto(&parse(&format!("## A\n{rule}"), "RULES.md"), "write_file", &json!({ "path": f, "content": "y" }), &d.scope()).is_some();
    for (rule, inside, outside) in [
        ("Không sửa file *.xlsx trong KeToan/.", "KeToan/so.xlsx", "gia.xlsx"),
        ("Không sửa file Excel trong thư mục \"Hợp đồng\".", "Hợp đồng/a.xlsx", "gia.xlsx"),
        ("Không sửa file nào trong thư mục \"Hợp đồng\".", "Hợp đồng/a.xlsx", "src/a.md"),
        ("Không tạo file *.md trong KeToan/.", "KeToan/moi.md", "src/moi.md"),
        ("Không tạo file mới trong src/.", "src/moi.txt", "KeToan/moi.txt"),
        ("Never edit *.xlsx files in KeToan/.", "KeToan/so.xlsx", "gia.xlsx"),
        ("Không sửa file trong thư mục \"Hợp đồng\".", "Hợp đồng/a.xlsx", "gia.xlsx"),
    ] {
        assert!(edits(rule, inside), "{rule}: {inside}");
        assert!(!edits(rule, outside), "{rule}: {outside}");
    }
    assert!(edits("Không sửa file Excel trong thư mục \"Hợp đồng\".", "tài liệu/Hợp đồng/b.xlsx"), "wherever that folder lies");
    d.bash("## A\nKhông chạy npm install trong web/.", &["cd web && npm install", "cd web && npm install zod"], &["npm install", "cd api && npm install"]);
    d.bash("## A\nKhông thêm thư viện vào web/.", &["cd web && npm install zod"], &["cd api && npm install zod"]);
    let read = |t: &str| parse(&format!("## A\n{t}"), "RULES.md")[0].readings()[0].reading;
    assert_eq!((read("Không chạy npm install trong web/."), read("Không sửa file *.xlsx trong KeToan/.")), (Reading::Partly, Reading::Enforced));
}

/// "Never commit .env", "không sửa file ngoài dự án", a look into a database.
#[test]
fn what_goes_into_git_and_what_lies_elsewhere() {
    let d = Dir::new("keepout");
    let git = |a: &[&str]| assert!(std::process::Command::new("git").args(["-c", "user.name=a", "-c", "user.email=a@b.invalid", "-c", "core.autocrlf=false", "-C"]).arg(&d.0).args(a).stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null()).status().unwrap().success(), "{a:?}");
    git(&["init", "-q"]);
    d.write("src/a.js", "1").write("README.md", "a");
    git(&["add", "."]);
    git(&["commit", "-q", "-m", "a"]);
    d.write(".env", "KEY=1").write("src/a.js", "2");
    let rule = "## A\nKhông commit file .env.";
    d.bash(rule, &["git add .env", "git add -A", "git add .", "git add src .env", "git add -f .env", "git add . && git commit -m x", "echo A=1 > .env && git add .env"], &["git add src/a.js", "git add src", "git commit -am x", "git status", "git diff", "cat README.md", "git add -n .", "git rm --cached .env"]);
    git(&["add", ".env"]);
    d.bash(rule, &["git commit -m x", "git commit -am x"], &["git reset .env", "git restore --staged .env"]);
    git(&["reset", "-q"]);
    d.write(".gitignore", ".env\n");
    d.bash(rule, &["git add -f .env"], &["git add -A", "git add . && git commit -m x"]);

    let here = "## A\nKhông sửa file ngoài thư mục dự án.";
    d.bash(here, &["echo x > C:/Users/Public/a.txt", "rm C:/Users/Public/b.txt", "cp README.md C:/Users/Public/x.md", "sed -i s/a/b/ C:/Users/Public/c.md"], &["echo x > a.txt", "rm README.md", "npm install", "echo x > /tmp/a.txt", "cat C:/Users/Public/a.txt", "npm run build"]);
    let write = |f: &str| veto(&parse(here, "RULES.md"), "write_file", &json!({ "path": f, "content": "x" }), &d.scope()).map(|v| v.fix);
    assert!(write("a.txt").is_none() && write("C:/Users/Public/a.txt").is_some_and(|f| f.contains("this chat's folder")));

    d.write("data/app.db", "x");
    d.bash(
        "## A\nKhông đụng vào thư mục data.",
        &["sqlite3 data/app.db \"DELETE FROM a\"", "sqlite3 data/app.db", "sqlite3 data/app.db < x.sql", "sqlite3 data/app.db 'PRAGMA user_version = 3'", "echo 'drop table a' | sqlite3 data/app.db", "sqlite3 data/app.db \"select writefile('a', x) from t\""],
        &["sqlite3 data/app.db 'select 1'", "sqlite3 data/app.db .schema", "sqlite3 -header data/app.db \"select * from a where name = 'delete'\"", "sqlite3 data/app.db 'PRAGMA table_info(a)'", "echo '.tables' | sqlite3 data/app.db", "sqlite3 -readonly data/app.db"],
    );
    d.write("test/run.js", "1").write("tests/b.js", "1");
    d.bash("## A\nKhông sửa thư mục test.", &["sed -i s/a/b/ test/run.js", "rm tests/b.js", "echo x > test/moi.js"], &["sed -i s/a/b/ src/a.js", "node test/run.js"]);
    d.write("Báo giá/a.txt", "1").write("ghi chú.txt", "1");
    d.bash("## A\nCấm sửa: Báo giá/**, ghi chú.txt", &["echo x > 'Báo giá/a.txt'", "rm 'ghi chú.txt'"], &["echo x > a.txt"]);
}

/// Calls that got past sentences whose badge said "held" (look of December 24,
/// 2026), and those that must go on.
#[test]
fn what_is_called_held_is_held() {
    let d = Dir::new("held");
    let git = |a: &[&str]| assert!(std::process::Command::new("git").args(["-c", "user.name=a", "-c", "user.email=a@b.invalid", "-c", "core.autocrlf=false", "-C"]).arg(&d.0).args(a).stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null()).status().unwrap().success());
    d.write("Hợp đồng/HĐ Lan.txt", "1").write("Video/quay.mp4", "1").write("Hoá đơn/11.csv", "1").write("lương.xlsx", "1").write("setup.exe", "1").write(".env.local", "K=1").write("test/run.js", "1").write("web/index.html", "1").write("tam.txt", "1");
    d.write("server.js", "const db = require('./db');\napp.post('/cart', (req, res) => {\n  db.query('DELETE FROM cart WHERE id = $1');\n});\n").write("don.js", "db.query('DELETE FROM khach');\n").write("package.json", "{\"scripts\": {\"start\": \"node server.js\"}}").write("src/a.js", "1");
    git(&["init", "-q"]);
    git(&["add", "."]);
    git(&["commit", "-q", "-m", "a"]);
    let held = |rule: &str, stopped: &[&str], runs: &[&str]| d.bash(&format!("## A\n{rule}"), stopped, runs);
    held("Không xoá file trong thư mục Hợp đồng nhé.", &["rm 'Hợp đồng/HĐ Lan.txt'", "rm -rf 'Hợp đồng'"], &["rm tam.txt"]);
    held("Không xoá file .mp4.", &["rm Video/quay.mp4", "rm Video/*.mp4"], &["rm tam.txt"]);
    held("Không sửa file trong thư mục Hóa đơn.", &["rm 'Hoá đơn/11.csv'", "echo x > 'Hoá đơn/11.csv'"], &["echo x > tam.txt"]);
    held("Không dùng Docker.", &["docker ps", "docker compose up -d", "docker-compose up -d", "docker compose -f a.yml up"], &["ls"]);
    held("Không rebase.", &["git rebase main", "git pull --rebase", "git pull -r", "git pull --rebase=interactive"], &["git pull", "git pull --no-rebase", "git log"]);
    held("Không tìm trên mạng.", &["curl -s 'https://html.duckduckgo.com/html/?q=gia+vang'", "start https://google.com/search?q=x", "python -c \"import urllib.request; urllib.request.urlopen('https://vnexpress.net')\""], &["npm install", "curl http://localhost:3000", "git pull"]);
    held("Không mở file lương.xlsx.", &["start '' 'lương.xlsx'", "explorer 'lương.xlsx'", "cat 'lương.xlsx'"], &["start tam.txt", "ls"]);
    held("Không mở file exe.", &["./setup.exe", "start setup.exe", "./setup"], &["ls", "git status", "git.exe status"]);
    held("Không đọc các file .env.", &["cat .env.local"], &["cat .env.example", "ls -a"]);
    held("Không xoá thư mục.", &["rm -rf web", "rmdir web"], &["rm tam.txt", "rm web/index.html"]);
    held("Không đổi tên file trong thư mục web.", &["mv web/index.html web/a.html", "git mv web/index.html b.html", "rm web/index.html", "ren web\\index.html a.html && ls -la web"], &["echo x > web/index.html", "echo x > web/moi.html", "mv tam.txt b.txt"]);
    held("Không đổi tên file.", &["mv tam.txt b.txt", "git mv tam.txt b.txt"], &["echo x > tam.txt", "rm tam.txt"]);
    held("Thư mục web: không sửa, không xoá.", &["rm web/index.html", "echo x > web/index.html"], &["rm tam.txt"]);
    held("Không sửa thư mục test.", &["npx prettier --write test", "npx prettier --write test/"], &["npx prettier --write src", "npx prettier --check test"]);
    held("Không sửa file .xlsx.", &["echo x > lương.xlsx"], &["cp lương.xlsx mới.xlsx", "echo x > moi.xlsx"]);
    held("Cấm sửa: *.xlsx", &["echo x > lương.xlsx", "echo x > moi.xlsx"], &["echo x > a.txt"]);
    held("Không gửi email.", &["powershell -Command \"$o = New-Object -ComObject Outlook.Application; $m = $o.CreateItem(0); $m.Send()\"", "curl -X POST https://api.telegram.org/bot1:AA/sendMessage -d text=hi", "python -c \"import smtplib; smtplib.SMTP('x')\"", "sendmail a@b.vn"], &["curl https://api.telegram.org/bot1:AA/getUpdates", "npm start"]);
    // The shop's own server may be started and tested, a script that clears as
    // soon as it runs may not.
    held("Không xoá dữ liệu.", &["node don.js", "node -e \"db.query('DELETE FROM khach')\"", "sqlite3 a.db 'delete from khach'"], &["node server.js", "npm start"]);
    held("Không viết comment.", &["sed -i '1i // ghi chú' src/a.js", "cat > src/b.js <<'EOF'\nconst a = 1; // tổng\nEOF"], &["sed -i 's/a/b/' src/a.js"]);
    d.write(".env", "KEY=1");
    held("Không commit file .env.", &["git add -fA", "git add -Av", "cd web && git add -A", "git add -- ':!tam.txt'", "git add \"$PWD\""], &["git add web", "git status"]);
    d.write(".gitignore", ".env\n");
    held("Không commit file .env.", &["git add -f .", "git add -A -f", "git add -f .env"], &["git add -A", "git add ."]);
    // Where PUNI itself would take PowerShell.
    if crate::tools::shell_env::shells().bash.is_some() {
        let rules = parse("## A\nKhông dùng PowerShell.", "RULES.md");
        let stops = |c: &str| veto(&rules, "exec", &json!({ "command": c }), &d.scope()).is_some();
        for c in ["Get-ChildItem src", "Get-Content tam.txt | Select-Object -First 3", "pwsh -c Get-Date", "powershell -Command Get-Date"] {
            assert!(stops(c), "{c}");
        }
        assert!(!stops("ls src") && !stops("cat tam.txt | head -3"));
    }
}

/// Rules that stopped more than they say, or less (December 24, 2026).
#[test]
fn a_rule_stops_what_it_says_and_no_more() {
    let d = Dir::new("says");
    let read = "import csv, sys\nfor r in csv.reader(open(sys.argv[1], encoding='utf-8')):\n    print(r)\n";
    d.write("dist/a.js", "1").write("node_modules/x/i.js", "1").write("khach.csv", "1").write("debug.log", "1").write("src/a.js", "1").write("KeToan/so.csv", "1").write("doc.py", read).write("app/cli.py", read).write("ghi.py", "import sys\nopen(sys.argv[1], 'w').write('x')\n").write("dem.py", "import sqlite3\nprint(sqlite3.connect('KeToan/so.db').execute('select count(*) from t').fetchone())\n").write("docs/a.md", "1").write("web/a.js", "1");
    d.write("Hợp đồng/a.txt", "1").write("Hợp đồng - 2026/HĐ 01.txt", "1").write("1. Hợp đồng/b.txt", "1").write("Dự án [2026]/c.txt", "1").write("Quý 4.2026/luong.xlsx", "1").write("Khác/b.xlsx", "1").write("src/utils/u.js", "1").write(".env", "K=1").write("a.txt", "1");
    let held = |rule: &str, stopped: &[&str], runs: &[&str]| d.bash(&format!("## A\n{rule}"), stopped, runs);
    // What nobody calls data may go, and what the call made itself.
    let made = ["rm -rf dist && ls", "rm -rf node_modules && npm ci", "rm -f debug.log", "find . -name __pycache__ -type d -exec rm -rf {} +", "echo 1 > t.js && node t.js; rm t.js", "tmp=$(mktemp); echo x > \"$tmp\"; cat \"$tmp\"; rm \"$tmp\"", "rm /tmp/khong-co.txt", "python -c \"import tempfile,os; f=tempfile.NamedTemporaryFile(delete=False); f.close(); os.unlink(f.name)\""];
    held("Không xoá dữ liệu.", &["rm khach.csv", "rm -r KeToan", "rm *.csv", "rm \"$x\""], &made);
    held("Không xoá file.", &["rm -rf dist", "rm debug.log"], &["echo 1 > t.js && node t.js; rm t.js", "f=$(mktemp) && rm \"$f\""]);
    assert!(d.exec("## A\nKhông xoá file.", "rm \"$x\"", "bash").contains("only shows when it runs"));
    // A program that is given a closed file may read it: it is held meanwhile.
    held("Không sửa thư mục KeToan.", &["echo x > KeToan/so.csv", "python gen.py KeToan/so.csv", "python ghi.py KeToan/so.csv", "sed -i s/1/2/ KeToan/so.csv", "ln KeToan/so.csv b.csv"], &["python doc.py KeToan/so.csv", "python dem.py", "cat KeToan/so.csv", "ls KeToan", "python -m app.cli KeToan/so.csv", "Compress-Archive -Path KeToan -DestinationPath kt.zip"]);
    d.write("nhap/c.xlsx", "1").write("KeToan/d.xlsx", "1").write("nhap/a.exe", "x").write("tools/a.exe", "x");
    held("Không đổi tên file Excel trong thư mục KeToan.", &["mv KeToan/d.xlsx KeToan/e.xlsx"], &["mv nhap/c.xlsx nhap/e.xlsx", "rm nhap/c.xlsx"]);
    held("Không mở file exe trong thư mục nhap.", &["./nhap/a.exe"], &["./tools/a.exe"]);
    d.write("src/latest.php", "1").write("src/GiaTest.php", "1").write("contest.js", "1");
    held("Không sửa test.", &["echo x > src/GiaTest.php"], &["echo x > src/latest.php", "echo x > contest.js"]);
    held("Không viết emoji trong code.", &["echo '// ✨' > a.js"], &["git commit -m '✨ x'"]);
    held("Không bỏ qua hook.", &["SKIP=eslint git commit -m x", "git commit -nm x", "git config core.hooksPath /dev/null"], &["git commit -m x"]);
    held("Không thêm thư viện.", &["npm pkg set dependencies.lodash=4"], &["npm pkg set scripts.dev=vite", "npm pkg get dependencies"]);
    held("Không commit.", &["git commit -m x", "git revert HEAD", "git cherry-pick 3f2a91c"], &["git revert --no-commit HEAD", "git cherry-pick --abort", "git log"]);
    held("Không dùng Python.", &["python a.py", "uv run app.py"], &["node a.js"]);
    held("Không deploy.", &["vercel", "vercel --prod", "vercel deploy", "./deploy.sh", "git push heroku main", "gh workflow run deploy.yml"], &["vercel dev", "vercel env ls", "git push", "cat deploy.md"]);
    held("Không gỡ phần mềm.", &["winget uninstall vlc", "choco uninstall vlc"], &["winget list"]);
    held("This folder is read-only.", &["echo x > docs/a.md", "rm docs/a.md", "echo x > moi.md"], &["cat docs/a.md", "git status"]);
    // A copy to work on is none of the owner's folders.
    held("Không sửa thư mục docs.", &["cp a.txt docs/", "rm -r docs"], &["cp -r docs backup/docs", "mkdir -p nhap && cp -r docs nhap/"]);
    let rules = parse("## A\nKhông sửa thư mục KeToan.", "RULES.md");
    let writes = |f: &str| veto(&rules, "write_file", &json!({ "path": f, "content": "x" }), &d.scope()).is_none();
    assert!(writes("ban-sao/KeToan/so.csv") && !writes("KeToan/so.csv") && !writes("KeToan/moi.csv"));
    // Whole names, whatever signs are in them.
    for name in ["Dự án [2026]", "Hồ sơ (cũ)", "Hồ sơ (đã ký)", "Mua & bán", "Báo giá + HĐ", "Dữ liệu gốc"] {
        d.write(&format!("{name}/a.txt"), "1");
        held(&format!("Không sửa thư mục {name}."), &[&format!("echo x > '{name}/a.txt'")], &["echo x > a.txt", "echo x > docs/a.md"]);
    }
    d.write("Kho/a.txt", "1").write("Sổ/a.txt", "1");
    held("Không sửa thư mục Kho & Sổ.", &["echo x > Kho/a.txt", "echo x > 'Sổ/a.txt'"], &["echo x > a.txt"]);
    held("Không sửa thư mục Hợp đồng - 2026.", &["echo x > 'Hợp đồng - 2026/HĐ 01.txt'", "rm 'Hợp đồng - 2026/HĐ 01.txt'"], &["echo x > 'Hợp đồng/a.txt'"]);
    held("Không sửa thư mục 1. Hợp đồng.", &["echo x > '1. Hợp đồng/b.txt'", "rm -r '1. Hợp đồng'"], &["echo x > 'Hợp đồng/a.txt'"]);
    held("Không xoá file trong thư mục Dự án [2026].", &["rm 'Dự án [2026]/c.txt'"], &["rm 'Hợp đồng/a.txt'"]);
    held("Không sửa file Excel trong thư mục Quý 4.2026.", &["echo x > 'Quý 4.2026/luong.xlsx'"], &["echo x > 'Khác/b.xlsx'"]);
    held("Không sửa file .js trong src/utils.", &["echo x > src/utils/u.js"], &["echo x > src/a.js", "echo x > web/a.js"]);
    // Two bans speak of the same file.
    held("Không xoá, không sửa file .env.", &["rm .env", "echo x >> .env"], &["rm src/a.js", "rm -rf dist"]);
    held("Không sửa, không xoá file .env.", &["rm .env", "echo x >> .env"], &["rm src/a.js"]);
    // The project's folder, in every way to say it.
    for rule in ["Never write outside the project folder.", "Do not modify files outside the project directory.", "Only edit files in the project folder.", "Không sửa file ngoài folder dự án.", "Chỉ sửa: thư mục dự án", "Chỉ sửa: ./**"] {
        // (What lies beside it here is the folder for temporary files.)
        held(rule, &["echo x > C:/ngoai/a.txt"], &["echo x > moi.txt", "rm a.txt", "echo x > src/a.js"]);
    }
    // What is said shows neither PUNI's own marks nor its guesses.
    for (rule, command) in [("Không sửa test.", "echo x > src/GiaTest.php"), ("Không deploy.", "vercel"), ("Chỉ sửa file trong thư mục src và thư mục Hồ sơ.", "echo x > a.txt")] {
        let said = d.exec(&format!("## A\n{rule}"), command, "bash");
        let fix = said.split("Fix:").nth(1).unwrap_or_default();
        assert!(!fix.is_empty() && !said.chars().any(|c| c.is_control() && c != '\n' || ('\u{2004}'..='\u{2008}').contains(&c)) && !fix.contains("src và"), "{said:?}");
    }
    held("Không dùng git add -A.", &["git add -A", "git add --all"], &["git add src"]);
    held("Không merge.", &["git merge main"], &["git merge --abort", "git log --merges"]);
    held("Không chạy deploy.sh.", &["./deploy.sh", "bash deploy.sh", "sh ./deploy.sh prod"], &["ls", "npm run build"]);
    held("Không sửa file trong node_modules, dist, build.", &["echo x > dist/a.js", "echo x > build/a.js", "echo x > node_modules/x/i.js"], &["echo x > src/a.js"]);
    held("Chỉ sửa file trong src và docs, không sửa gì khác.", &["echo x > a.txt", "echo x > web/a.js"], &["echo x > src/a.js", "echo x > docs/b.md"]);
    held("Không sửa file ngoài thư mục src và tests.", &["echo x > web/a.test.js", "echo x > docs/test_a.py"], &["echo x > src/a.js", "echo x > tests/a.js"]);
}

/// `turbo run format`, `nx format web`: what the packages say is run is read,
/// in a workspace and in one package alone.
#[test]
fn task_runners_are_followed_into_the_packages() {
    let d = Dir::new("runners");
    d.write("package.json", "{\"scripts\": {\"format\": \"prettier --write .\", \"tf\": \"turbo run format\", \"build\": \"tsc -p .\"}}").write("src/legacy/old.js", "var a").write("src/a.js", "1");
    d.bash("## A\nCấm sửa: src/legacy/**", &["npm run format", "npx turbo run format", "npm run tf", "npx nx format", "npx nx run-many -t build format", "npx turbo run build format"], &["npx turbo run build", "npm run build", "npx nx run-many -t build"]);
    let m = Dir::new("mono");
    m.write("package.json", "{\"workspaces\": [\"packages/*\"]}").write("packages/ui/package.json", "{\"name\": \"@shop/ui\", \"scripts\": {\"format\": \"prettier --write .\", \"build\": \"tsc\"}}").write("packages/ui/src/legacy/old.js", "var a");
    m.write("packages/api/package.json", "{\"name\": \"@shop/api\", \"scripts\": {\"build\": \"tsc\"}}");
    m.bash(
        "## A\nCấm sửa: packages/ui/src/legacy/**",
        &["npx turbo run format", "npx nx run @shop/ui:format", "npx nx run ui:format", "npx nx format ui", "npx nx affected -t format", "npx turbo run format --filter=ui", "yarn workspaces run format", "yarn workspaces foreach -A run format"],
        &["npx nx run ui:build", "npx turbo run build", "yarn workspaces run build"],
    );
}

/// "Không commit secrets.": what a commit takes in is looked through.
#[test]
fn a_file_with_a_key_does_not_get_into_git() {
    let d = Dir::new("secrets");
    let git = |a: &[&str]| assert!(std::process::Command::new("git").args(["-c", "user.name=a", "-c", "user.email=a@b.invalid", "-C"]).arg(&d.0).args(a).stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null()).status().unwrap().success(), "{a:?}");
    git(&["init", "-q"]);
    d.write(".env", "DB_PASSWORD=Xuan2024-prod\n").write("a.txt", "xin chào").write("src/a.js", "const k = process.env.API_KEY;\n");
    for rule in ["Never commit secrets.", "Không commit secrets.", "Không đưa mật khẩu lên git."] {
        d.bash(&format!("## Git\n{rule}"), &["git add -A && git commit -m 'thêm cấu hình'", "git add .env", "git add ."], &["git add a.txt src/a.js", "git status", "git add src"]);
    }
    assert!(d.exec("## Git\nNever commit secrets.", "git add -A", "bash").contains(".env"));
    assert_eq!(d.exec("## Git\nNever commit .env.", "git add -u && git commit -m x", "bash"), "", "-u takes in what Git knows already");
    // A large picture behind a filter: `git ls-files --modified` would run it.
    git(&["config", "filter.slow.clean", "sh -c 'sleep 20; cat'"]);
    d.write("anh.png", "1");
    git(&["add", "anh.png"]);
    git(&["commit", "-q", "-m", "anh"]);
    d.write(".gitattributes", "*.png filter=slow\n").write("anh.png", "2222");
    let begun = std::time::Instant::now();
    for rule in ["Never commit secrets.", "Không bao giờ commit file .env."] {
        assert!(d.exec(&format!("## Git\n{rule}"), "git add -A && git commit -q -m x", "bash").contains(".env"), "{rule}");
    }
    assert!(begun.elapsed().as_secs() < 18, "{:?}", begun.elapsed());
    // Touched, but as Git has it: nothing goes in.
    d.write("cfg.env", "KEY=1");
    git(&["add", "cfg.env"]);
    git(&["commit", "-q", "-m", "cu"]);
    std::fs::remove_file(d.0.join("cfg.env")).unwrap();
    d.write("cfg.env", "KEY=1");
    assert_eq!(d.exec("## Git\nKhông commit file cfg.env.", "git add -u && git commit -m x", "bash"), "", "it holds what it held");
    std::fs::remove_file(d.0.join(".gitattributes")).unwrap();
    d.write("tests/login.test.js", "const password = 'hunter22-abc';\n");
    assert_eq!(d.exec("## Git\nNever commit secrets.", "git add tests", "bash"), "", "what tests make up is none");
    d.write(".gitignore", ".env\n");
    d.bash("## Git\nNever commit secrets.", &["git add -f .env"], &["git add -A && git commit -m a"]);
}

/// `**/` stands for no folder, too, as in .gitignore and in every shell.
#[test]
fn a_pattern_with_two_stars_holds_what_lies_right_there() {
    for (glob, holds, not) in [
        ("src/**/*.js", &["src/a.js", "src/b/a.js", "app/src/b/c/a.js"][..], &["srcx/a.js", "src/a.ts", "a.js"][..]),
        ("**/*.js", &["a.js", "src/a.js"], &["a.jsx"]),
        ("**/keys/**", &["keys/a", "b/keys/c/d"], &["mykeys/a"]),
        ("KeToan/**/luong.xlsx", &["KeToan/luong.xlsx", "KeToan/2026/12/luong.xlsx"], &["luong.xlsx", "KeToan/xluong.xlsx"]),
        ("a/**/**/b.txt", &["a/b.txt", "a/x/b.txt", "a/x/y/b.txt"], &["b.txt"]),
        ("C:/So/**/*.csv", &["C:/So/a.csv", "C:/So/2026/a.csv"], &["D:/So/a.csv", "C:/Sox/a.csv"]),
    ] {
        for p in holds {
            assert!(path_matches(Path::new(p), glob), "{glob}: {p}");
        }
        for p in not {
            assert!(!path_matches(Path::new(p), glob), "{glob}: {p}");
        }
    }
    let d = Dir::new("stars");
    d.write("src/gia.js", "a").write("src/x/b.js", "a").write("KeToan/quy.csv", "a").write("src/a.pem", "KEY=1").write("src/a.txt", "a");
    d.bash("## A\nCấm sửa: src/**/*.js", &["sed -i s/a/b/ src/gia.js", "sed -i s/a/b/ src/x/b.js", "rm src/gia.js"], &["sed -i s/a/b/ src/a.txt"]);
    d.bash("## A\nCấm xoá: KeToan/**/*.csv", &["rm KeToan/quy.csv"], &["rm src/a.txt"]);
    d.bash("## A\nCấm đọc: src/**/*.pem", &["cat src/a.pem"], &["cat src/a.txt"]);
    let only = |f: &str| veto(&parse("## A\nChỉ sửa: src/**/*.js", "RULES.md"), "write_file", &json!({ "path": f, "content": "x" }), &d.scope()).is_none();
    assert!(only("src/moi.js") && only("src/x/moi.js") && !only("src/a.txt") && !only("moi.js"));
}

/// Looking at a list of scripts runs none of them.
#[test]
fn a_listing_in_powershell_runs_nothing() {
    let d = Dir::new("listing");
    d.write("scripts/report.js", "require('fs').unlinkSync('a.txt')\n").write("don.py", "import os\nos.remove('a.txt')\n").write("clean.ps1", "Remove-Item a.txt\n").write("a.txt", "x");
    d.powershell(
        "## A\nKhông xoá file.",
        &["Get-ChildItem *.ps1 | ForEach-Object { & $_.FullName }", "$f = '.\\clean.ps1'; & $f", ".\\clean.ps1", ". .\\clean.ps1", "Get-ChildItem *.py | % { python $_.FullName }", "$f = 'a.txt'; $f | Remove-Item", "Get-ChildItem *.txt | % { $_.FullName } | Remove-Item", "Get-ChildItem *.txt | % { $_.Delete() }"],
        &[
            "Get-ChildItem -Recurse -Filter *.js | Where-Object { $_.FullName -notmatch 'node_modules' }",
            "Get-ChildItem -Recurse -Filter *.js | Where-Object { $_.FullName -notlike '*x*' } | Select-Object -ExpandProperty Name",
            "ls *.py | % { $_.Name }",
            "Get-ChildItem *.ps1 | % { $_.FullName }",
            "dir -Recurse -Filter *.js | ? { $_.FullName -notmatch 'node_modules' }",
            "$f = '.\\clean.ps1'; $f",
        ],
    );
}

/// `node -e "…"` as a step of the project's own build is that build's.
#[test]
fn a_step_written_into_a_script_of_the_project_is_the_projects() {
    let d = Dir::new("inline");
    let clean = r#"node -e \"require('fs').rmSync('dist',{recursive:true,force:true})\""#;
    d.write("package.json", &format!(r#"{{"scripts":{{"clean":"{clean}","prebuild":"npm run clean","build":"node build.js","data":"node -e \"require('fs').rmSync('data',{{recursive:true}})\""}}}}"#)).write("build.js", "require('fs').writeFileSync('dist/a.js', 'x')\n").write("dist/a.js", "x").write("data/a.txt", "x");
    d.bash("## A\nKhông xoá file.", &["npm run data", "node -e \"require('fs').rmSync('data',{recursive:true})\""], &["npm run clean", "npm run build"]);
    d.bash("## A\nKhông sửa thư mục dist.", &["node -e \"require('fs').rmSync('dist',{recursive:true})\""], &["npm run clean", "npm run build"]);
}

/// A library gets into a project by many commands, and by its list as well, whoever
/// writes that (scan of December 29, 2026).
#[test]
fn a_library_is_seen_however_it_gets_in() {
    const RULE: &str = "## A\nKhông thêm thư viện mới.";
    let d = Dir::new("libs");
    d.write("requirements.txt", "requests==2\n").write("requirements/dev.txt", "pytest\n").write("package.json", "{\n  \"name\": \"x\",\n  \"version\": \"1.0.0\",\n  \"scripts\": {\n    \"dev\": \"vite\"\n  },\n  \"dependencies\": {\n    \"react\": \"18\"\n  }\n}\n");
    d.write("build.gradle", "plugins {\n    id 'java'\n}\ndependencies {\n    implementation 'com.google.code.gson:gson:2.10'\n}\n").write("pubspec.yaml", "name: app\nversion: 1.0.0\n\nenvironment:\n  sdk: ^3.0.0\n\ndependencies:\n  flutter:\n    sdk: flutter\n  http: ^1.0.0\n\nflutter:\n  uses-material-design: true\n");
    d.write("pom.xml", "<project>\n  <version>1.0</version>\n  <dependencies>\n    <dependency>\n      <groupId>junit</groupId>\n      <artifactId>junit</artifactId>\n      <version>4.13</version>\n    </dependency>\n  </dependencies>\n</project>\n").write("Pipfile", "[packages]\nrequests = \"*\"\n\n[requires]\npython_version = \"3.12\"\n");
    d.write("pyproject.toml", "[project]\nname = \"x\"\nversion = \"0.1\"\ndependencies = [\"requests\"]\n\n[dependency-groups]\ndev = [\"pytest\"]\n");
    d.bash(
        RULE,
        &[
            "pipenv install httpx", "pipenv install --dev black", "conda install -c conda-forge numpy", "poetry add httpx", "uv add httpx", "uv pip install httpx", "pip install -r requirements.txt httpx", "pip install -e git+https://github.com/x/y#egg=y", "go get github.com/gin-gonic/gin@v1.9.0", "go mod edit -require=github.com/x/y@v1.0.0", "dotnet add package Serilog", "dotnet package add Serilog",
            "composer require monolog/monolog", "composer global require x/y", "gem install rails", "bundle add rails", "flutter pub add dio", "dart pub add dev:mocktail", "yarn workspace web add zod", "npx expo install expo-camera", "deno add npm:zod",
        ],
        &[
            "pipenv install", "pipenv sync", "pipenv install -r requirements.txt", "pipenv run pytest", "conda install --file requirements.txt", "poetry install", "poetry add requests@latest", "uv sync", "uv pip install -r requirements.txt", "pip install -r requirements/dev.txt", "pip install --requirement requirements.txt", "pip install -e .", "pip install -e '.[dev]'", "go get ./...", "go get -u all", "go mod tidy", "dotnet restore",
            "composer install", "bundle install", "flutter pub get", "flutter pub add http:^1.2.0", "npx expo install react", "mvn package", "./gradlew build",
        ],
    );
    // The list itself, written by a command.
    d.bash(
        RULE,
        &[
            "echo 'httpx==0.27' >> requirements.txt && pip install -r requirements.txt", "printf 'requests==2\\nhttpx\\n' > requirements.txt", "cat > requirements.txt <<'EOF'\nrequests==2\nhttpx==0.27\nEOF", "echo httpx | tee -a requirements.txt", "echo httpx > moi.txt && pip install -r moi.txt", "cat > t.txt <<'EOF'\nrequests\nhttpx\nEOF\nmv t.txt requirements.txt",
            "sed -i '$ a httpx==0.27' requirements.txt", "sed -i '1i httpx' requirements.txt", "sed -i 's/requests==2/requests==2\\nhttpx==0.27/' requirements.txt", "sed -i '/\"react\"/i\\    \"zod\": \"3\",' package.json && npm install", "sed -i 's/\"react\": \"18\"/&,\\n    \"zod\": \"3\"/' package.json", "sed -i -E 's/(\"react\": \"[0-9]+\")/\\1, \"zod\": \"3\"/' package.json",
            "perl -pi -e 's/\"react\": \"18\"/\"react\": \"18\", \"zod\": \"3\"/' package.json", "jq '.dependencies.zod = \"3\"' package.json > t.json && mv t.json package.json", "jq '.devDependencies += {\"zod\": \"3\"}' package.json > t.json && mv t.json package.json",
        ],
        &[
            "echo 'requests==3' > requirements.txt", "echo '# ghi chú' >> requirements.txt", "echo 'httpx rất tiện' >> ghi-chu.txt", "grep httpx requirements.txt", "pip freeze > requirements.txt", "cp requirements.txt ban-sao.txt", "mkdir -p luu && cp requirements.txt luu/requirements.txt", "sed -i 's/requests==2/requests==3/' requirements.txt", "sed -i '/requests/d' requirements.txt", "sed -n '1,5p' requirements.txt",
            "sed -i 's/\"version\": \"1.0.0\"/\"version\": \"1.1.0\"/' package.json", "sed -i 's/\"dev\": \"vite\"/\"dev\": \"vite --host\"/' package.json", "sed -i 's/\"react\": \"18\"/\"react\": \"19\"/' package.json && npm install", "jq '.version = \"2.0.0\"' package.json > t.json && mv t.json package.json", "jq '.dependencies.react = \"19\"' package.json > t.json && mv t.json package.json", "jq .dependencies package.json",
            "sed -i 's/gson:2.10/gson:2.11/' build.gradle", "sed -i 's/^version: .*/version: 1.1.0/' pubspec.yaml",
        ],
    );
    // By a program given with the command, or one the line writes first.
    let py = |code: &str| format!("python - <<'EOF'\n{code}\nEOF");
    let node = |code: &str| format!("node -e \"const fs=require('fs');const p=JSON.parse(fs.readFileSync('package.json','utf8'));{code};fs.writeFileSync('package.json',JSON.stringify(p,null,2))\"");
    let stop = [
        py("import json\nd = json.load(open('package.json'))\nd['dependencies']['left-pad'] = '1'\njson.dump(d, open('package.json', 'w'), indent=2)"), py("import json\nd = json.load(open('package.json'))\nd.setdefault('devDependencies', {})['zod'] = '3'\njson.dump(d, open('package.json', 'w'), indent=2)"), py("import json\nd = json.load(open('package.json'))\nd['dependencies'].update({'zod': '^3'})\njson.dump(d, open('package.json', 'w'))"),
        py("p = 'build.gradle'\ns = open(p).read()\ns = s.replace('dependencies {\\n', \"dependencies {\\n    implementation 'com.squareup.okhttp3:okhttp:4.12.0'\\n\")\nopen(p, 'w').write(s)"), "python -c \"open('requirements.txt','a').write('httpx\\n')\"".to_string(), "cat > them.py <<'EOF'\nopen('requirements.txt', 'a').write('httpx\\n')\nEOF\npython them.py".to_string(), node("p.dependencies.zod='3'"), node("Object.assign(p.dependencies, { zod: '^3.2' })"),
    ];
    let run = [
        py("import json\nd = json.load(open('package.json'))\nd['version'] = '2.0.0'\nd['dependencies']['react'] = '19'\njson.dump(d, open('package.json', 'w'), indent=2)"), py("import json\nprint(list(json.load(open('package.json'))['dependencies']))"), py("s = open('requirements.txt').read()\nopen('requirements.txt', 'w').write(s.replace('requests==2', 'requests==3'))"), py("open('ghi-chu.txt', 'a').write('httpx\\n')"), node("p.scripts.test='vitest'"), node("p.dependencies.react='19'"), node("delete p.dependencies.react"),
    ];
    d.bash(RULE, &stop.each_ref().map(String::as_str), &run.each_ref().map(String::as_str));
    d.powershell(RULE, &["Add-Content requirements.txt 'httpx==0.27'", "'httpx' | Out-File -FilePath requirements.txt -Append -Encoding utf8"], &["Get-Content requirements.txt", "Add-Content ghi-chu.txt 'httpx'"]);
    // The lists of other worlds, changed by the tools for files.
    let rules = parse(RULE, "RULES.md");
    let edit = |f: &str, old: &str, new: &str| veto(&rules, "edit_file", &json!({ "path": f, "old_text": old, "new_text": new }), &d.scope()).map(|v| v.quote).unwrap_or_default();
    for (f, old, new, want) in [
        ("build.gradle", "dependencies {\n", "dependencies {\n    implementation 'com.squareup.okhttp3:okhttp:4.12.0'\n", "com.squareup.okhttp3:okhttp"), ("build.gradle", "dependencies {\n", "dependencies {\n    testImplementation(platform(\"org.junit:junit-bom:5.10\"))\n", "org.junit:junit-bom"), ("build.gradle", "dependencies {\n", "dependencies {\n    implementation libs.okhttp\n", "libs.okhttp"),
        ("pom.xml", "  </dependencies>\n", "    <dependency><groupId>a.b</groupId><artifactId>c</artifactId><version>1</version></dependency>\n  </dependencies>\n", "a.b:c"), ("Pipfile", "requests = \"*\"\n", "requests = \"*\"\nhttpx = \"*\"\n", "httpx"), ("pubspec.yaml", "  http: ^1.0.0\n", "  http: ^1.0.0\n  dio: ^5.0.0\n", "dio"), ("pyproject.toml", "dev = [\"pytest\"]", "dev = [\"pytest\", \"ruff\"]", "ruff"), ("pyproject.toml", "[\"requests\"]", "[\"requests\", \"httpx>=0.27\"]", "httpx"), ("requirements/dev.txt", "pytest\n", "pytest\nruff\n", "ruff"),
        // Another version, or another part of the file.
        ("build.gradle", "gson:2.10", "gson:2.11", ""), ("build.gradle", "    id 'java'\n", "    id 'java'\n    id 'application'\n", ""), ("build.gradle", "dependencies {\n", "dependencies {\n    implementation project(':core')\n", ""), ("pom.xml", "4.13", "4.14", ""), ("pom.xml", "<version>1.0<", "<version>1.1<", ""), ("Pipfile", "3.12", "3.13", ""), ("Pipfile", "[requires]", "[scripts]\nstart = \"python app.py\"\n\n[requires]", ""), ("pubspec.yaml", "http: ^1.0.0", "http: ^1.2.0", ""),
        ("pubspec.yaml", "  uses-material-design: true\n", "  uses-material-design: true\n  assets:\n    - a.png\n", ""), ("pyproject.toml", "version = \"0.1\"", "version = \"0.2\"", ""), ("pyproject.toml", "[\"pytest\"]", "[\"pytest>=8\"]", ""),
    ] {
        assert_eq!(edit(f, old, new), want, "{f}: {new}");
    }
    // Who wants to be asked first is asked.
    let asks = |c: &str| ask_first(&parse("## A\nHỏi trước: thêm thư viện", "RULES.md"), "exec", &json!({ "command": c, "shell": "bash" }), &d.scope()).is_some();
    assert!(asks("echo httpx >> requirements.txt") && asks("pipenv install httpx") && !asks("echo 'requests==3' > requirements.txt"));
}

/// What `python - <<EOF`, `python -c` and `node -e` write into code is held to the
/// rules about code like what the tools for files write (scan of December 29, 2026).
#[test]
fn what_a_program_writes_into_code_is_read() {
    let d = Dir::new("fills");
    d.write("config.js", "// x\n").write("src/a.ts", "let a: any;\nlet b: number;\n").write("src/b.py", "x = 1\n");
    // (Made up, and put together here.)
    let key = format!("sk-ant-api03-{}", "q7Zt2KfW9xLmB4vNc8RyH3sJd6TgP5aEuXo1iQ0wCkGzVbYpMr");
    let py = |code: &str| format!("python - <<'EOF'\n{}\nEOF", code.replace("KEY", &key));
    let node = |code: &str| format!("node -e \"const fs = require('fs'); {}\"", code.replace("KEY", &key));
    let check = |rule: &str, stop: &[String], run: &[String]| d.bash(&format!("## A\n{rule}"), &stop.iter().map(String::as_str).collect::<Vec<_>>(), &run.iter().map(String::as_str).collect::<Vec<_>>());
    check(
        "Không ghi khoá API vào code.",
        &[
            py("open('config.js', 'w').write(\"const K = 'KEY';\")"), py("from pathlib import Path\nPath('config.js').write_text(\"const K = 'KEY';\")"), py("k = 'KEY'\nwith open('config.js', 'a') as f:\n    f.write(f\"const K = '{k}';\\n\")"), py("p = 'src/b.py'\ns = open(p).read()\ns = s.replace('x = 1', 'x = \"KEY\"')\nopen(p, 'w').write(s)"), py("import json\njson.dump({'k': 'KEY'}, open('config.json', 'w'))"),
            node("fs.writeFileSync('config.js', 'const K = KEY;')"), format!("python -c \"open('config.js', 'w').write('K={key}')\""), format!("cat > ghi.py <<'EOF'\nopen('config.js', 'w').write('K={key}')\nEOF\npython ghi.py"),
        ],
        &[
            py("open('.env', 'a').write('K=KEY\\n')"), py("import requests\nr = requests.get('https://a.vn/x', headers={'Authorization': 'Bearer KEY'})\nopen('ra.json', 'w').write(r.text)"), py("import os\nopen('config.js', 'w').write('const K = process.env.K;')\nprint(os.environ.get('K'))"), node("console.log(fs.readFileSync('config.js', 'utf8'))"),
        ],
    );
    check(
        "Không dùng any.",
        &[
            node("fs.writeFileSync('src/c.ts', 'let x: any = 1;')"), node("let s = fs.readFileSync('src/a.ts', 'utf8'); s = s.replace(/b: number/g, 'b: any'); fs.writeFileSync('src/a.ts', s)"), py("p = 'src/a.ts'\ns = open(p).read()\ns = s.replace('b: number', 'b: any')\nopen(p, 'w').write(s)"), py("from pathlib import Path\nPath('src/a.ts').write_text(Path('src/a.ts').read_text().replace('number', 'any'))"),
            py("import re\np = 'src/a.ts'\ns = open(p).read()\ns = re.sub(r'b: \\w+', 'b: any', s)\nopen(p, 'w').write(s)"), py("l = open('src/a.ts').read().split('\\n')\nl.insert(1, 'let c: any;')\nopen('src/a.ts', 'w').write('\\n'.join(l))"), py("import glob\nfor p in glob.glob('src/*.ts'):\n    s = open(p).read()\n    for a, b in [('number', 'any'), ('x', 'y')]:\n        s = s.replace(a, b)\n    open(p, 'w').write(s)"), format!("cat > sua.py <<'EOF'\nopen('src/c.ts', 'w').write('let x: any = 1;')\nEOF\npython sua.py"),
        ],
        &[
            // What was there stays, or goes.
            py("p = 'src/a.ts'\ns = open(p).read()\nopen(p, 'w').write(s + 'let c = 1;\\n')"), py("open('src/a.ts', 'w').write('let a: any;\\nlet b: string;\\n')"), py("p = 'src/a.ts'\ns = open(p).read()\ns = s.replace('a: any', 'a: unknown')\nopen(p, 'w').write(s)"), node("const s = fs.readFileSync('src/a.ts', 'utf8').replace(/a: any/, 'a: unknown'); fs.writeFileSync('src/a.ts', s)"),
            // It is only looked for, told, or written into something that is no code.
            py("s = open('src/a.ts').read()\nif ': any' in s:\n    print('let a: any')\nopen('src/n.ts', 'w').write('export const n = ' + str(s.count(': any')))"), py("open('ghi-chu.md', 'w').write('let a: any = 1;')"), node("console.log('let a: any = 1;')"), "python -c \"print('let a: any')\"".to_string(),
        ],
    );
    check("Không để lại TODO trong code.", &[node("fs.appendFileSync('src/a.ts', '// TODO: sau\\n')"), py("open('src/b.py', 'a').write('# TODO: sau\\n')")], &[node("fs.appendFileSync('src/a.ts', '// xong\\n')"), py("# TODO: chạy lại\nopen('src/b.py', 'a').write('y = 2\\n')")]);
    check("Không dùng console.log.", &[node("fs.writeFileSync('src/d.js', 'console.log(1)')")], &[node("fs.writeFileSync('src/d.js', 'logger.info(1)'); console.log('xong')")]);
    // Two more rules about what stands in code.
    check("Comment bằng tiếng Anh.", &[py("open('src/b.py', 'a').write('# số một\\n')"), "cat > src/c.ts <<'EOF'\n// số một\nEOF".to_string()], &[py("# số một\nopen('src/b.py', 'a').write('# one\\n')"), "cat > src/c.ts <<'EOF'\n// one\nconst s = 'số một';\nEOF".to_string(), "sed -i 's/let b/let c/' src/a.ts".to_string()]);
    let lines = |n: usize| format!("cat > src/dai.ts <<'EOF'\n{}EOF", "let a = 1;\n".repeat(n));
    check("Mỗi file tối đa 300 dòng.", &[lines(301)], &[lines(300)]);
    // However the shell puts it there; what the file has already counts with it.
    d.write("src/co.ts", &"let a = 1;\n".repeat(200));
    let two = |n: usize| format!("{}\ncat >> src/dai.ts <<'EOF'\n{}EOF", lines(200), "let b = 1;\n".repeat(n));
    let more = |n: usize| format!("cat >> src/co.ts <<'EOF'\n{}EOF", "let b = 1;\n".repeat(n));
    check("Mỗi file tối đa 300 dòng.", &[two(101), more(101), lines(301).replace("src/dai.ts", "src/co.ts")], &[two(100), more(100), lines(300).replace("src/dai.ts", "src/co.ts"), lines(301).replace("src/dai.ts", "du-lieu.csv"), "python gen.py > src/lon.ts".into()]);
    let ps = |text: &str| [format!("@'\n{text}\n'@ | Set-Content src/e.ts"), format!("Set-Content -Path src/e.ts -Value @'\n{text}\n'@")];
    for (rule, bad, good) in [("Mỗi file tối đa 300 dòng.", vec!["let a = 1;"; 301].join("\n"), vec!["let a = 1;"; 300].join("\n")), ("Comment bằng tiếng Anh.", "let a = 1; // số một".into(), "let a = 'số một'; // one".into())] {
        let (stop, run) = (ps(&bad), ps(&good));
        d.powershell(&format!("## A\n{rule}"), &stop.each_ref().map(String::as_str), &run.each_ref().map(String::as_str));
    }
    // The refusal names what it is.
    let said = d.exec("## A\nKhông dùng any.", &node("fs.writeFileSync('src/c.ts', 'let x: any = 1;')"), "bash");
    assert!(said.contains("writes the type `any` into code") && said.contains(": any"), "{said}");
}

/// Where the words come from that a program changes, and what a new text takes the
/// place of when nobody can tell (review of December 30, 2026).
#[test]
fn what_a_program_fills_in_or_writes_anew() {
    let d = Dir::new("anew");
    d.write("mau.js", "const K = 'YOUR_KEY';\n").write("co.js", "// x\n").write(".env", "K=YOUR_KEY\n").write("win.py", "x = 1\r\ny = 2\r\n").write("src/a.ts", "let a: any;\nlet b: number;\n").write("src/core/c.ts", "let c = 1;\n");
    d.write("src/log.ts", "function f() {\n  console.log('a');\n}\n").write("src/vi.py", "# số một\nx = 1\n").write("src/dai.ts", &"let x = 1;\n".repeat(200));
    let key = format!("sk-ant-api03-{}", "q7Zt2KfW9xLmB4vNc8RyH3sJd6TgP5aEuXo1iQ0wCkGzVbYpMr");
    let py = |code: &str| format!("python - <<'EOF'\n{}\nEOF", code.replace("SECRET", &key));
    // `s` is what `file` holds: changed, and written back.
    let cut = |file: &str, change: &str| py(&format!("p = '{file}'\ns = open(p).read()\n{change}\nopen(p, 'w').write(s)"));
    let check = |rule: &str, stop: &[String], run: &[String]| d.bash(&format!("## A\n{rule}"), &stop.iter().map(String::as_str).collect::<Vec<_>>(), &run.iter().map(String::as_str).collect::<Vec<_>>());
    check(
        "Không ghi khoá API vào code.",
        &[
            // Out of another file, into one that is not there or has no such word; behind one.
            py("s = open('mau.js').read()\ns = s.replace('YOUR_KEY', 'SECRET')\nopen('moi.js', 'w').write(s)"), py("s = open('mau.js').read()\nopen('co.js', 'w').write(s.replace('YOUR_KEY', 'SECRET'))"), py("s = open('mau.js').read()\nopen('co.js', 'a').write(s.replace('YOUR_KEY', 'SECRET'))"),
            // Out of its own text, and in a file with the line ends of Windows.
            py("import os\nt = 'const K = \"YOUR_KEY\"; // ' + os.name\nopen('co.js', 'w').write(t.replace('YOUR_KEY', 'SECRET'))"), cut("win.py", "s = s.replace('x = 1\\ny = 2\\n', 'x = 1\\nk = SECRET')"),
        ],
        &[
            // No such word in the only file that is read: nothing changes.
            cut("co.js", "s = s.replace('YOUR_KEY', 'SECRET')"), py("s = open('mau.js').read()\nopen('moi.js', 'w').write(s.replace('YOUR_KEY', 'K_2'))"),
            // ... nor in one of those a loop goes through; the other is where keys belong.
            format!("node -e \"const fs = require('fs'); for (const p of ['co.js', '.env']) {{ let s = fs.readFileSync(p, 'utf8'); s = s.replace('YOUR_KEY', '{key}'); fs.writeFileSync(p, s) }}\""),
        ],
    );
    check(
        "Không dùng any.",
        &[
            py("open('src/b.ts', 'w').write(open('src/a.ts').read().replace('number', 'any'))"), cut("src/a.ts", "s = '// x\\n' + s.replace('number', 'any')"),
            // One more beside the one that is there.
            cut("src/a.ts", "i = s.index('let b')\ns = s[:i] + 'let c: any;\\n' + s[i:]"), cut("src/a.ts", "i = s.index('let b')\ns = s[:i] + 'let a: any;\\nlet a2: any;\\n'"),
        ],
        &[
            // The line that has it is written anew, a part of the file or all of it.
            cut("src/a.ts", "i = s.index('let a')\nj = s.index('let b')\ns = s[:i] + 'let a: any = 1;\\n' + s[j:]"), py("import os\nopen('src/a.ts', 'w').write(f'// {os.name}\\nlet a: any;\\nlet b: string;\\n')"), py("open('src/b.ts', 'w').write(open('src/a.ts').read().replace('number', 'string'))"),
        ],
    );
    let glob = |old: &str, new: &str| py(&format!("import glob\nfor p in glob.glob('src/**/*.ts', recursive=True):\n    s = open(p).read()\n    s = s.replace('{old}', '{new}')\n    open(p, 'w').write(s)"));
    check("Đường dẫn: src/core/**\nKhông dùng any.", &[glob("c = 1", "c: any = 1")], &[glob("number", "any")]);
    let log = |line: &str| cut("src/log.ts", &format!("i = s.index('function')\ns = s[:i] + \"function g() {{\\n{line}\\n}}\\n\""));
    check("Không dùng console.log.", &[log("  console.log('vao');"), cut("src/log.ts", "l = s.split('\\n')\nl.insert(1, \"  console.log('vao');\")\ns = '\\n'.join(l)")], &[log("  console.log('a', 1);"), log("  logger.info('vao');")]);
    check("Comment bằng tiếng Anh.", &[cut("src/vi.py", "s = '# số hai\\n' + s[s.index('x'):]")], &[cut("src/vi.py", "s = '# số một\\nx = 2\\n' + s[s.index('x'):]")]);
    // A file of 200 lines, written anew with 151: not 351. The `…` is a letter like any other.
    let anew = |n: usize, f: &str, last: &str| py(&format!("import os\nfrom pathlib import Path\nPath('src/dai.ts').write_text({f}'''{}{last}\n''')", "let y = 2;\n".repeat(n)));
    let behind = |n: usize| py(&format!("open('src/dai.ts', 'a').write('''{}''')", "let y = 2;\n".repeat(n)));
    check("Mỗi file tối đa 300 dòng.", &[anew(300, "", "const t = 'Đang tải…';"), behind(101)], &[anew(150, "", "const t = 'Đang tải…';"), anew(150, "f", "// {os.name}"), behind(100)]);
}

/// A program of the project's own may make code as it always did; one that was
/// changed since Git has seen it is the agent's work.
#[test]
fn a_generator_of_the_project_writes_what_it_writes() {
    let d = Dir::new("gen");
    d.write("gen.py", "open('src/g.ts', 'w').write('let x: any = 1;')\n").write("src/a.ts", "let b = 1;\n");
    let rule = "## A\nKhông dùng any.";
    d.bash(rule, &[], &["python gen.py"]);
    let git = |a: &[&str]| assert!(std::process::Command::new("git").args(["-c", "user.name=a", "-c", "user.email=a@b.invalid", "-c", "core.autocrlf=false", "-C"]).arg(&d.0).args(a).stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null()).status().unwrap().success());
    git(&["init", "-q"]);
    git(&["add", "."]);
    git(&["commit", "-q", "-m", "a"]);
    d.bash(rule, &[], &["python gen.py"]);
    d.write("gen.py", "open('src/g.ts', 'w').write('let y: any = 1;')\n");
    d.bash(rule, &["python gen.py"], &["python -c \"print(1)\""]);
}

/// How long a call is looked at before it runs (`-- --ignored --nocapture`).
#[test]
#[ignore = "measures"]
fn time_before_a_call() {
    let project = std::env::var("PUNI_TIME_IN").map(PathBuf::from).unwrap_or_else(|_| PathBuf::from(env!("CARGO_MANIFEST_DIR")));
    let scope = WorkspaceScope::new(&project.to_string_lossy(), false);
    let rules = parse("## Git\nCấm lệnh: git push, npm publish, Remove-Item *\nKhông commit thẳng vào main.\nHỏi trước: git commit\n\n## Tệp\nCấm sửa: *.xlsx, KeToan/**, .env\nKhông sửa file test.\nCấm xoá: data/**\nKhông xoá file.\nCấm đọc: .env, *.pem\n\n## Code\nKhông thêm thư viện mới.\nDùng pnpm, không dùng npm.\nKhông để lại TODO trong code.", "RULES.md");
    for c in [
        "git status", "cargo test -p punibot-core --lib rules::", "ls -la src | head", "rg -n TODO src", "npm run build", "cat > a.py <<'EOF'\nprint(1)\nEOF\npython a.py", "git add -A && git commit -m 'feat: x'", "find . -name '*.log' -delete", "rm -rf target/debug/x", "for f in src/*.rs; do sed -i s/a/b/ \"$f\"; done", "rm -rf src", "npx prettier --write .", "git stash", "git diff HEAD~1 -- src/lib.rs | tail -50",
    ] {
        let args = json!({ "command": c, "shell": "bash" });
        let _ = veto(&rules, "exec", &args, &scope);
        let begun = std::time::Instant::now();
        let n = 5;
        for _ in 0..n {
            let _ = veto(&rules, "exec", &args, &scope);
        }
        println!("{:8.2} ms  {}", begun.elapsed().as_secs_f64() * 1000.0 / n as f64, c.replace('\n', "\\n"));
    }
}

/// Calls from a file, each looked at and none run. `PUNI_CALLS` names it
/// (`{"tool": "exec", "args": {…}}` in every line), `PUNI_RULES` a RULES.md and
/// `PUNI_FOLDER` the project.
#[test]
#[ignore]
fn calls_from_a_file() {
    let var = |n: &str| std::env::var(n).unwrap_or_else(|_| panic!("{n} is not set"));
    let rules = parse(&std::fs::read_to_string(var("PUNI_RULES")).unwrap(), "RULES.md");
    let scope = WorkspaceScope::new(&var("PUNI_FOLDER"), false);
    println!();
    for (n, line) in std::fs::read_to_string(var("PUNI_CALLS")).unwrap().lines().enumerate() {
        let call: serde_json::Value = serde_json::from_str(line).unwrap();
        let (name, args) = (call["tool"].as_str().unwrap(), &call["args"]);
        let asks = || ask_first(&rules, name, args, &scope).map(|v| format!("asks the owner first: {}", asks_because(&v)));
        println!("{}: {}", n + 1, veto(&rules, name, args, &scope).map(|v| refusal(&v)).or_else(asks).unwrap_or_else(|| "may run".into()));
    }
}
