use super::*;
use crate::rules::parse;
use serde_json::json;

const P: Dialect = Dialect::Posix;
const W: Dialect = Dialect::PowerShell;

/// A folder of its own for one test.
struct Dir(PathBuf);

impl Dir {
    fn new(files: &[(&str, &str)]) -> Self {
        let d = Dir(std::env::temp_dir().join(format!("puni-line-{}", uuid::Uuid::new_v4().simple())));
        std::fs::create_dir_all(d.0.join(".git")).unwrap();
        for (f, t) in files {
            let p = d.0.join(f);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, t).unwrap();
        }
        d
    }
    /// What a commit in this command still waits for: the steps, and what
    /// changes files in front of it.
    fn waits(&self, rule: &str, command: &str) -> Vec<(String, Option<String>)> {
        self.call(rule, "exec", json!({ "command": command }))
    }
    fn call(&self, rule: &str, tool: &str, args: Value) -> Vec<(String, Option<String>)> {
        let scope = WorkspaceScope::new(&self.0.to_string_lossy(), false);
        before_commit(&parse(&format!("## A\n{rule}"), "RULES.md"), tool, &args, &scope).into_iter().map(|w| (w.step, w.changed_by)).collect()
    }
}

impl Drop for Dir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn split(text: &str, d: Dialect) -> Vec<(String, Op)> {
    parts(text, d).into_iter().map(|p| (p.text, p.then)).collect()
}

#[test]
fn a_line_falls_into_its_commands() {
    let s = |t: &str, o: Op| (t.to_string(), o);
    assert_eq!(split("a && b || c | d; e & f", P), [s("a", Op::And), s("b", Op::Or), s("c", Op::Pipe), s("d", Op::Next), s("e", Op::Apart), s("f", Op::End)]);
    assert_eq!(split("npm test 2>&1 | tail -5 &&\n  git commit -m 'x; y && z'\n", P), [s("npm test 2>&1", Op::Pipe), s("tail -5", Op::And), s("git commit -m 'x; y && z'", Op::End)]);
    assert_eq!(split("(cd web && npm test) > log.txt; { a; b; }; echo \"$(x; y)\" # c && d", P), [s("(cd web && npm test) > log.txt", Op::Next), s("{ a; b; }", Op::Next), s("echo \"$(x; y)\"", Op::End)]);
    assert_eq!(split("[[ -f a && -f b ]] && x\ncat {a,b} >&2", P), [s("[[ -f a && -f b ]]", Op::And), s("x", Op::Next), s("cat {a,b} >&2", Op::End)]);
    assert_eq!(split("& 'C:\\a b\\x.exe' 1; if ($?) { git commit -m \"a`\"; b\" }\n$x = & y", W), [s("& 'C:\\a b\\x.exe' 1", Op::Next), s("if ($?) { git commit -m \"a`\"; b\" }", Op::Next), s("$x = & y", Op::End)]);
    assert_eq!(split("a & b && c ^& d | e", Dialect::Cmd), [s("a", Op::Next), s("b", Op::And), s("c ^& d", Op::Pipe), s("e", Op::End)]);
    // A heredoc belongs to the command it is given to.
    let h = parts("python - <<'EOF' && git commit -m x\nopen('a'); print(1)\nEOF\necho done", P);
    assert_eq!(h.iter().map(|p| (p.text.as_str(), p.then, p.fed.as_str())).collect::<Vec<_>>(), [("python -", Op::And, "open('a'); print(1)\n"), ("git commit -m x", Op::Next, ""), ("echo done", Op::End, "")]);
}

/// Where its text ends, all who read Bash say the same (`shell_pick::HereDoc`).
#[test]
fn the_text_of_a_here_document_is_no_command_of_the_line() {
    let said = |t: &str| split(t, P).into_iter().map(|(t, _)| t).collect::<Vec<_>>();
    assert_eq!(said("cat > a.sh <<'EOF'\ncat <<X\n  EOF\ngit push\nEOF\nnpm test"), ["cat > a.sh", "npm test"]);
    assert_eq!(said("cat <<\"my tag\"\nit's\nmy tag\ngit push"), ["cat", "git push"]);
    assert_eq!(said("echo ${a[1<<1]} $[1<<2]\ngit push"), ["echo ${a[1<<1]} $[1<<2]", "git push"]);
    assert_eq!(said("(cat <<EOF\nit's\nEOF\n)\ngit push"), ["(cat <<EOF\nit's\nEOF\n)", "git push"]);
    assert_eq!(said("npm test && git commit -m \"$(cat <<'EOF'\nfix: don't\nEOF\n)\" && git push").len(), 3);
    // And a backslash joins two lines without a blank.
    assert_eq!(said("git com\\\nmit -m x"), ["git commit -m x"]);
}

#[test]
fn only_its_own_exit_code_says_that_a_check_passed() {
    let lint = |t: &str| runs_command(t, "npm run lint");
    for t in [
        "npm run lint", "npm run lint 2>&1 | tail -5", "npm run lint && echo ok", "cd web && npm run lint", "git status; npm run lint", "npm run lint;", "CI=1 npm run lint", "time npm run lint -- --max-warnings 0", "timeout 300 npm run lint", "(cd web && npm run lint)", "bash -c 'npm run lint'", "bash -lc \"cd web && npm run lint\"",
        "set -e\nnpm run lint\necho done", "npm run lint > log.txt 2>&1", "false || true && npm run lint", "powershell -Command \"npm run lint\"", "cmd /c npm run lint",
    ] {
        assert!(lint(t), "{t}");
    }
    for t in [
        // Ways in which a commit once slipped past its check.
        "npm run lint || true", "npm run lint; echo done", "npm run lint 2>&1 | tail -5; echo done", "npm run lint > log.txt 2>&1; tail -n 5 log.txt", "npm run lint\necho \"EXIT: $?\"", "npm run lint &",
        // And a few more.
        "true || npm run lint", "! npm run lint", "if npm run lint; then echo ok; fi", "for d in a b; do npm run lint; done", "echo npm run lint", "npm run lint --help", "npm run lint --if-present", "npm() { true; }; npm run lint", "bash -c 'npm run lint; true'", "bash -c 'npm run lint | tail -5'", "(npm run lint; echo done)",
        "set +o pipefail; npm run lint | tail -5", "set -e; npm run lint && echo ok; echo done", "npm run lint:fix", "npm run build",
    ] {
        assert!(!lint(t), "{t}");
    }
    // What only shows something has run, and that is all there is to know; an
    // answer has to be heard.
    for (t, want) in [("git diff --stat | head -5", "git diff --stat"), ("diff -r a b", "diff -r a b"), ("grep -q OK r.txt && git commit -m x", "grep -q OK r.txt"), ("pytest -v 2>&1 | tail -3 && git commit -m x", "pytest -v")] {
        assert!(runs_command(t, want), "{t}");
    }
    for (t, want) in [("diff -r a b | head -5", "diff -r a b"), ("CI=1 grep -q OK r.txt | cat && git commit -m x", "grep -q OK r.txt"), ("jq . x.json | head -1", "jq . x.json"), ("test -f a | cat", "test -f a")] {
        assert!(!runs_command(t, want), "{t}");
    }
    let cmd = |t: &str| steps(t, Dialect::Cmd, None).iter().any(|s| s.sure && s.is("npm test"));
    assert!(cmd("npm test && echo ok") && !cmd("npm test | more") && !cmd("npm test & echo ok"));
    let ps = |t: &str| steps(t, W, None).iter().any(|s| s.sure && s.is("npm test"));
    assert!(ps("npm test 2>&1 | Select-Object -Last 5") && ps("$out = npm test") && ps("Set-Location web; npm test") && !ps("npm test; Write-Output done") && !ps("if ($false) { npm test }") && !ps("try { npm test } catch { }"));
}

#[test]
fn a_command_of_a_rule_is_known_in_its_spellings() {
    for (t, want) in [("python3 check.py", "python check.py"), ("python ./check.py", "python check.py"), ("./check.sh --all", "./check.sh"), ("npm t", "npm test"), ("npm run lint && npm test", "npm run lint && npm test"), ("cargo clippy --all-targets -- -D warnings", "cargo clippy"),
        // Behind what starts it here.
        ("uv run pytest -q", "pytest"), ("uv run --with pytest-cov --python 3.12 pytest -q", "pytest"), ("poetry run pytest", "pytest"), ("python -m pytest -q", "pytest"), ("npx eslint . --max-warnings 0", "eslint ."), ("pnpm exec eslint .", "eslint ."), ("docker compose exec -T web pytest -q", "pytest"), ("docker compose run --rm -e CI=1 app npm run lint", "npm run lint"),
    ] {
        assert!(runs_command(t, want), "{t}");
    }
    assert!(runs_command("npm test -- src/alias.test.ts", "npm test"), "a file, and no alias made on the spot");
    for (t, want) in [("python other.py", "python check.py"), ("npm run lint", "npm run lint && npm test"), ("cargo check", "cargo clippy"), ("git commit -m 'python check.py'", "python check.py"),
        ("f=other.py; python $f", "python check.py"), ("$x = 'true'; & $x run lint", "npm run lint"), ("git -c alias.grep=status grep one", "git grep one"),
        ("uv run echo pytest", "pytest"), ("uv add pytest", "pytest"), ("npx cowsay eslint .", "eslint ."), ("docker compose exec web echo pytest", "pytest"), ("docker run --name pytest alpine true", "pytest"), ("uv run pytest --collect-only", "pytest"), ("python -m pip install pytest", "pytest"),
    ] {
        assert!(!runs_command(t, want), "{t}");
    }
    // "" stands for the tests, however they are run.
    for t in ["npm test", "cargo test -p a", "python -m pytest -q", "python test_calc.py", "node tests/run-tests.js", "go test ./...", "make test", "npx vitest run", "docker compose exec -T web pytest -q", "docker compose run --rm app npm test", "docker exec web python manage.py test", "uv run pytest"] {
        assert!(runs_command(t, ""), "{t}");
    }
    for t in ["npm run lint", "cargo test --no-run", "pytest --collect-only", "echo npm test", "cat test_calc.py", "python app.py", "git add tests", "docker compose up test", "docker build -t test .", "docker compose exec web echo npm test"] {
        assert!(!runs_command(t, ""), "{t}");
    }
    let d = Dir::new(&[("package.json", r#"{"scripts":{"test":"exit 0"}}"#)]);
    assert!(!steps("npm test", P, Some(&d.0)).iter().any(|s| s.is("")), "a script that only says something is no test");
    let at = |t: &str| steps(t, P, Some(&d.0)).iter().find(|s| s.is("") || s.is("npm run lint")).and_then(Step::place);
    assert_eq!(at("npm --prefix web run lint"), Some(d.0.join("web")));
    assert_eq!(at("cargo test --manifest-path api/Cargo.toml"), Some(d.0.join("api")));
}

#[test]
fn a_commit_waits_only_for_what_does_not_stand_in_front_of_it() {
    let d = Dir::new(&[("package.json", r#"{"scripts":{"test":"node --test","lint":"eslint .","format:check":"prettier --check .","gen":"node gen.js"}}"#)]);
    let test = |c: &str| d.waits("Trước khi commit: test", c);
    let lint = |c: &str| d.waits("Trước khi commit: `npm run lint`", c);
    let open = |s: &str| vec![(s.to_string(), None)];
    // These run the check, and commit only when it passed.
    for c in [
        "npm test && git commit -m x", "npm test && git add -A && git commit -m x", "cd web && npm test && git commit -m x", "npm test 2>&1 | tail -20 && git add -A && git commit -m 'feat: x' && git push", "npm ci && npm test && npm run build && git commit -am x", "set -e\nnpm test\ngit add -A\ngit commit -m x",
        "(cd web && npm test) && git add -A && git commit -m x", "bash -c 'npm test && git commit -m x'", "npm test && npm run format:check && git add . && git commit -m x", "npm test 2>&1 | tee /tmp/out.txt | tail -5 && git commit -m x", "npm test; if ($?) { git commit -m x }", "npm test; if ($LASTEXITCODE -eq 0) { git add -A; git commit -m x }",
        "npm test > \"$TEMP/t.log\" 2>&1 && git commit -m x", "npm test && git add -A && git commit -m \"$(cat <<'EOF'\nfix: don't lose (half) a row\n\nIt's `x && y; z`.\nEOF\n)\" && git status", "docker compose exec -T web npm test && git add -A && git commit -m x", "npm test 2>&1 | tee out.txt | tail -5 && git add -A && git commit -m x",
    ] {
        assert_eq!(test(c), [], "{c}");
    }
    // No commit at all.
    for c in ["git add .", "npm test", "git log --grep commit", "echo git commit", "git commit --dry-run", "git commit --help", "git show HEAD", "rg 'git commit' .", "npm run gen", "gh pr create --title x --body 'after git commit'", "git config alias.ci commit", "npx commitlint --from HEAD~1", "cat > .husky/pre-commit <<'EOF'\nnpm test\nEOF", "cat > save.sh <<'EOF'\ngit add -A\ngit commit -m x\nEOF",
        "sed -i 's/git commit/git ci/' README.md", "grep -rn 'git commit' docs", "python -c \"print('git commit')\"", "git log -1 --format=%s | grep commit", "git stash", "git push", "git tag -a v1 -m 'git commit x'",
    ] {
        assert_eq!(test(c), [], "{c}");
    }
    // The commit does not hang on the check.
    for c in [
        "git commit -m x", "git add -A && git commit -m 'feat: x' && npm test", "npm test; git add -A && git commit -m x", "npm test\ngit add -A && git commit -m x", "npm test || true && git add -A && git commit -m x", "npm test || git commit -m x", "npm test & git commit -m x", "npm test | git commit -m x", "npm test; if (Test-Path a) { git commit -m x }",
        "npm test; if ($?) { echo ok } else { git commit -m x }", "true || npm test && git commit -m x", "(npm test; true) && git commit -m x", "git -C . commit -m x", "git -c user.name=a commit -m x", "GIT_AUTHOR_NAME=a git commit -m x", "git -c alias.ci=commit ci -m x", "bash -c 'git commit -m x'", "echo 'git commit -m x' | bash", "bash <<'EOF'\ngit commit -m x\nEOF",
        "python -c \"import subprocess; subprocess.run(['git','commit','-m','x'])\"", "node -e \"require('child_process').execSync('git commit -m x')\"", "ruby -e '`git commit -m x`'", "ls | xargs git commit -m x", "python - <<'EOF'\nimport os\nos.system('git commit -am x')\nEOF",
    ] {
        assert_eq!(test(c), open(""), "{c}");
    }
    assert_eq!(test("npm() { true; }; npm test && git commit -m x").len(), 1, "that is no npm any more");
    // Something in front of the commit changes files the check has not seen.
    for (c, by) in [
        ("echo bug >> a.txt && git add -A && git commit -m x", "echo bug >> a.txt"), ("npm test && echo bug >> a.txt && git add -A && git commit -m x", "echo bug >> a.txt"), ("npm test && sed -i 's/a/b/' a.js && git commit -am x", "sed -i 's/a/b/' a.js"), ("git pull && git commit -m x", "git pull"), ("npm test && npm run gen && git commit -am x", "npm run gen"), ("npm test && node x.js && git commit -am x", "node x.js"),
        ("npm test && echo bug | tee a.txt && git commit -am x", "tee a.txt"), ("npm test | xargs sed -i s/a/b/ && git commit -am x", "xargs sed -i s/a/b/"),
        ("git checkout main && git commit -m x", "git checkout main"), ("git mv a b && git commit -m x", "git mv a b"), ("npm test && source x.sh && git commit -m x", "source x.sh"),
    ] {
        assert_eq!(test(c), [(String::new(), Some(by.to_string()))], "{c}");
    }
    assert_eq!(lint("npm run lint && git add -A && git commit -m x"), []);
    assert_eq!(lint("npm run lint; git add -A && git commit -m x"), open("npm run lint"));
    assert_eq!(lint("npm test && git commit -m x"), open("npm run lint"), "the tests are no lint");
    // Two of them, in one rule or in two.
    let both = "Trước khi commit: `npm run lint`\nTrước khi commit: test";
    assert_eq!(d.waits(both, "npm test && npm run lint && git commit -m x"), []);
    assert_eq!(d.waits(both, "npm test && git commit -m x"), open("npm run lint"));
    assert_eq!(d.waits("Trước khi commit: `npm run lint && npm test`", "npm test && git commit -m x"), open("npm run lint"));
}

#[test]
fn a_commit_in_a_script_is_one_too() {
    let d = Dir::new(&[
        ("c.sh", "git add -A\ngit commit -m x\n"), ("good.sh", "set -e\nnpm test\ngit add -A\ngit commit -m x\n"), ("package.json", r#"{"scripts":{"save":"git add -A && git commit -m x","test":"node --test"}}"#), ("save.py", "import subprocess\nsubprocess.run(['git', 'commit', '-am', 'x'])\n"), ("check.py", "print('all fine: you may git commit now')\n"),
        (".git/config", "[core]\n\tbare = false\n[alias]\n\tci = commit\n\tst = status\n\tdone = !git add -A && git commit\n"),
    ]);
    let test = |c: &str| d.waits("Trước khi commit: test", c).len();
    for c in ["bash c.sh", "./c.sh", "npm run save", "python save.py", "git ci -m x", "git done -m x"] {
        assert_eq!(test(c), 1, "{c}");
    }
    for c in ["bash good.sh", "npm test && bash c.sh", "npm test && npm run save", "python check.py", "git st", "npm test && git ci -m x"] {
        assert_eq!(test(c), 0, "{c}");
    }
    assert_eq!(d.waits("Trước khi commit: `python check.py`", "python check.py").len(), 0, "the check itself is no commit");
    // A Git server's tool commits as well; it has no line to run a check in.
    let mcp = |t: &str| d.call("Trước khi commit: test", t, json!({ "repo_path": d.0.to_string_lossy(), "message": "x" })).len();
    assert_eq!((mcp("mcp_git_git_commit"), mcp("mcp_github_list_commits"), mcp("mcp_github_get_commit")), (1, 0, 0));
    // By its server or by what it is given, never by a word in its name alone.
    for (rule, tool, args, waits) in [
        ("push", "mcp_pushover_send_message", json!({ "message": "Xong rồi" }), 0), ("push", "mcp_firebase_send_push_notification", json!({ "title": "Xong", "body": "x" }), 0), ("commit", "mcp_db_commit_transaction", json!({ "id": "t1" }), 0),
        ("push", "mcp_git_git_push", json!({ "repo_path": "." }), 1), ("push", "mcp_kho_push", json!({ "repo": "web", "branch": "main" }), 1), ("push", "mcp_github_push_files", json!({ "owner": "a", "repo": "b", "branch": "main", "message": "x", "files": [] }), 1), ("commit", "mcp_github_create_commit_on_branch", json!({ "branch": "main" }), 1),
    ] {
        assert_eq!(d.call(&format!("Trước khi {rule}: test"), tool, args).len(), waits, "{tool}");
    }
    assert_eq!(d.call("Trước khi commit: test", "call_tool", json!({ "name": "exec", "arguments": { "command": "git commit -m x" } })).len(), 1);
}
