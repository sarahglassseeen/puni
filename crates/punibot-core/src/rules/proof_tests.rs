use super::*;
use crate::rules::{parse, Settings};
use serde_json::json;

/// A repository of its own for one test, or a plain folder.
struct Repo(PathBuf);

impl Repo {
    fn new(files: &[(&str, &str)]) -> Self {
        let r = Self::folder(files);
        r.git(&["init", "-q", "-b", "main"]);
        r.git(&["add", "-A"]);
        r.git(&["commit", "-qm", "first"]);
        r
    }
    fn folder(files: &[(&str, &str)]) -> Self {
        let r = Repo(std::env::temp_dir().join(format!("puni-proof-{}", uuid::Uuid::new_v4().simple())));
        std::fs::create_dir_all(&r.0).unwrap();
        files.iter().for_each(|(f, t)| r.put(f, t));
        r
    }
    fn put(&self, f: &str, t: &str) {
        let p = self.0.join(f);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, t).unwrap();
    }
    fn git(&self, args: &[&str]) {
        let mut c = std::process::Command::new("git");
        c.args(["-c", "user.name=t", "-c", "user.email=t@example.com", "-c", "commit.gpgsign=false", "-c", "core.autocrlf=false"]).args(args).current_dir(&self.0);
        let out = crate::proc::hide_std(&mut c).output().unwrap();
        assert!(out.status.success(), "{args:?}: {}", String::from_utf8_lossy(&out.stderr));
    }
    async fn tree(&self) -> Tree {
        Tree::of(&self.0, Path::new("C:/none")).await.unwrap()
    }
    fn scope(&self) -> WorkspaceScope {
        WorkspaceScope::new(&self.0.to_string_lossy(), false)
    }
    fn chat(&self, rule: &str) -> Chatting<'_> {
        let rules = parse(&format!("## A\n{rule}"), "RULES.md");
        let guard = Settings { rules: rules.clone(), ..Default::default() }.guard(true).unwrap();
        let proofs = Proofs::of(Some(&guard), &format!("t:{}", uuid::Uuid::new_v4().simple()), &self.scope(), "C:/none").unwrap();
        Chatting { repo: self, rules, proofs, n: Default::default() }
    }
}

impl Drop for Repo {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// A chat whose commands do not run: a test says how they ended.
struct Chatting<'a> {
    repo: &'a Repo,
    rules: Vec<Rule>,
    proofs: Proofs,
    n: std::cell::Cell<u32>,
}

impl Chatting<'_> {
    async fn exec(&self, command: &str, output: &str) {
        self.call("exec", json!({ "command": command }), output, true, || {}).await;
    }
    /// Judged right before it runs, as in a turn; `meanwhile` happens while it does.
    async fn runs(&self, command: &str, output: &str, meanwhile: impl FnOnce()) {
        assert_eq!(self.judged(command).await, "", "{command}");
        self.call("exec", json!({ "command": command }), output, true, meanwhile).await;
    }
    async fn call(&self, name: &str, args: Value, output: &str, acts: bool, work: impl FnOnce()) {
        self.n.set(self.n.get() + 1);
        let id = format!("c{}", self.n.get());
        self.proofs.begins(&id, acts).await;
        work();
        let d = Done { id, name: name.into(), args, output: output.into(), is_error: false, ran: true, images: vec![], file_edits: vec![], touched: vec![], told: Default::default() };
        self.proofs.ended(&d, acts, &self.repo.scope()).await;
    }
    /// Why `git commit` may not run now; "" when it may.
    async fn commit(&self) -> String {
        self.judged("git add -A && git commit -m x").await
    }
    async fn judged(&self, command: &str) -> String {
        match self.proofs.commit(&self.rules, "exec", &json!({ "command": command }), &self.repo.scope()).await {
            None => String::new(),
            Some(Verdict::Refused(v)) => crate::rules::refusal(&v),
            Some(Verdict::Ask(q)) => format!("asks: {}", q.why),
        }
    }
}

const OK: &str = "fine\nExit code: 0\nElapsed: 0.1s";

#[tokio::test]
async fn a_print_sees_every_change_and_no_staging() {
    let r = Repo::new(&[("a.txt", "one\n"), ("b.txt", "two\n"), (".gitignore", "out/\n"), ("src/x.rs", "")]);
    let first = r.tree().await;
    assert!(first.files.is_empty() && first.git && first.whole);
    r.put("a.txt", "changed\n");
    r.put("neu/tief/c.txt", "new\n");
    let changed = r.tree().await;
    assert_eq!(changed.files.keys().collect::<Vec<_>>(), ["a.txt", "neu/tief/c.txt"]);
    assert!(!changed.same_as(&first, true).await && changed.same_as(&changed.clone(), false).await);
    // Staging, ignored files and what tools leave behind change nothing.
    r.git(&["add", "-A"]);
    r.put("out/log.bin", "x");
    r.put("src/__pycache__/x.pyc", "x");
    r.put(".coverage", "x");
    r.put("npm-debug.log", "x");
    let staged = r.tree().await;
    assert!(staged.same_as(&changed, false).await, "{staged:?}");
    // Nor does a file written again with the same words.
    r.put("a.txt", "changed\n");
    assert!(r.tree().await.same_as(&changed, false).await);
    // Committed as it was seen: in one commit or in two.
    r.git(&["commit", "-qm", "part", "--", "a.txt"]);
    assert!(r.tree().await.same_as(&changed, false).await);
    r.git(&["commit", "-qm", "rest"]);
    let done = r.tree().await;
    assert!(done.files.is_empty() && done.same_as(&changed, false).await);
    r.git(&["commit", "-q", "--amend", "-m", "other words"]);
    assert!(r.tree().await.same_as(&changed, false).await);
    // The same length, and gone.
    r.put("b.txt", "2wo\n");
    assert!(!r.tree().await.same_as(&changed, false).await);
    r.put("b.txt", "two\n");
    assert!(r.tree().await.same_as(&changed, false).await, "put back as it was");
    std::fs::remove_file(r.0.join("b.txt")).unwrap();
    assert!(!r.tree().await.same_as(&changed, false).await);
    r.git(&["checkout", "-q", "--", "b.txt"]);
    // Another branch holds other files, although all of them are committed.
    r.git(&["switch", "-q", "-c", "side", "HEAD~1"]);
    assert!(!r.tree().await.same_as(&done, false).await);
}

#[tokio::test]
async fn work_is_what_was_changed_here() {
    let r = Repo::new(&[("a.txt", "one\n"), ("b.txt", "two\n")]);
    // The owner's own edit from before is not the chat's work, committed or not.
    r.put("b.txt", "mine\n");
    r.git(&["branch", "side"]);
    let start = r.tree().await;
    let names = async || {
        let mut v: Vec<String> = r.tree().await.worked_on(&start).await.iter().map(|p| p.file_name().unwrap().to_string_lossy().into_owned()).collect();
        v.sort();
        v
    };
    assert!(names().await.is_empty());
    r.git(&["commit", "-qam", "the owner's"]);
    assert!(names().await.is_empty(), "committing it is no work on it");
    // Changed and committed at once leaves nothing to see in the folder.
    r.put("a.txt", "bug\n");
    r.git(&["commit", "-qam", "quick"]);
    assert_eq!(names().await, ["a.txt"]);
    r.put("c.txt", "");
    assert_eq!(names().await, ["a.txt", "c.txt"]);
    // What comes with another branch was made elsewhere.
    let other = Repo::new(&[("a.txt", "one\n")]);
    other.git(&["switch", "-q", "-c", "side"]);
    other.put("d.txt", "");
    other.git(&["add", "-A"]);
    let mut c = std::process::Command::new("git");
    c.args(["-c", "user.name=t", "-c", "user.email=t@example.com", "commit", "-qm", "old"]).env("GIT_COMMITTER_DATE", "2020-01-01T00:00:00").env("GIT_AUTHOR_DATE", "2020-01-01T00:00:00").current_dir(&other.0);
    assert!(c.output().unwrap().status.success());
    other.git(&["switch", "-q", "main"]);
    let start = other.tree().await;
    other.git(&["switch", "-q", "side"]);
    assert!(other.tree().await.worked_on(&start).await.is_empty());
    // A folder that is no repository.
    let f = Repo::folder(&[("a.txt", "one"), ("node_modules/x/i.js", "")]);
    let start = f.tree().await;
    assert!(!start.git && start.files.len() == 1);
    f.put("b.txt", "hai");
    assert_eq!(f.tree().await.worked_on(&start).await, [f.0.join("b.txt")]);
}

#[tokio::test]
async fn a_check_counts_until_a_file_changes() {
    let r = Repo::new(&[("a.txt", "one\n"), ("check.py", "")]);
    let c = r.chat("Trước khi commit: `python check.py`");
    let no = c.commit().await;
    assert!(no.contains("commits before `python check.py` ran well since the last change of a file") && no.contains("run `python check.py` first") && no.contains("`python check.py && git commit …`"), "{no}");
    c.exec("python check.py", OK).await;
    assert_eq!(c.commit().await, "");
    // git add acts, and changes nothing.
    c.call("exec", json!({ "command": "git add -A" }), OK, true, || r.git(&["add", "-A"])).await;
    assert_eq!(c.commit().await, "");
    // A shell edit, whoever makes it.
    c.call("exec", json!({ "command": "sed -i s/one/two/ a.txt" }), OK, true, || r.put("a.txt", "two\n")).await;
    assert!(c.commit().await.starts_with("Not run"));
    c.exec("python check.py", "1 error\nExit code: 1\nElapsed: 0.1s").await;
    assert!(c.commit().await.starts_with("Not run"), "it failed");
    c.exec("python check.py", OK).await;
    assert_eq!(c.commit().await, "");
    r.put("a.txt", "the owner's own edit\n");
    assert!(c.commit().await.starts_with("Not run"));
    c.exec("python check.py", OK).await;
    r.put("helper.txt", "from a helper or a coding CLI\n");
    assert!(c.commit().await.starts_with("Not run"));
    // Behind the check in its own line: the check has not seen that either.
    c.call("exec", json!({ "command": "python check.py && echo bug >> a.txt" }), OK, true, || r.put("a.txt", "bug\n")).await;
    assert!(c.commit().await.starts_with("Not run"));
    c.call("exec", json!({ "command": "echo ok >> a.txt && python check.py" }), OK, true, || r.put("a.txt", "ok\n")).await;
    assert_eq!(c.commit().await, "");
    r.put("a.txt", "once more\n");
    c.call("exec", json!({ "command": "python check.py | tee out.txt" }), OK, true, || r.put("out.txt", "fine\n")).await;
    assert_eq!(c.commit().await, "", "what it says is kept in a file");
    r.put("a.txt", "and again\n");
    c.exec("python check.py && npm run build", OK).await;
    assert_eq!(c.commit().await, "", "a build that writes nothing here");
    // In the line of the commit itself.
    c.exec("python check.py", OK).await;
    let no = c.judged("echo bug >> a.txt && git add -A && git commit -m x").await;
    assert!(no.contains("commits what `echo bug >> a.txt` may change in the same line, before `python check.py` could see it"), "{no}");
    assert_eq!(c.judged("echo bug >> a.txt && python check.py && git commit -am x").await, "");
}

#[tokio::test]
async fn a_file_written_at_once_is_not_older_than_the_call() {
    let r = Repo::new(&[("a.txt", "one\n")]);
    for i in 0..12 {
        let began = SystemTime::now();
        r.put("a.txt", &format!("{i}\n"));
        assert!(r.tree().await.written_since(began), "write {i}");
    }
}

#[tokio::test]
async fn a_masked_run_is_no_pass_and_is_named() {
    let r = Repo::new(&[("package.json", r#"{"scripts":{"lint":"eslint ."}}"#)]);
    let c = r.chat("Trước khi commit: `npm run lint`");
    for line in ["npm run lint || true", "npm run lint; echo done", "npm run lint 2>&1 | tail -5; echo done", "npm run lint > log.txt 2>&1; tail log.txt"] {
        c.exec(line, OK).await;
        let no = c.commit().await;
        assert!(no.starts_with("Not run") && no.contains(&format!("the last run, `{line}`, does not show whether it passed")), "{line}: {no}");
    }
    c.exec("npm run lint 2>&1 | tail -5", OK).await;
    assert_eq!(c.commit().await, "");
}

#[tokio::test]
async fn two_checks_do_not_take_each_others_pass_away() {
    let r = Repo::new(&[("package.json", r#"{"scripts":{"lint":"eslint .","test":"node --test"}}"#)]);
    let c = r.chat("Trước khi commit: `npm run lint`\nTrước khi commit: test");
    c.exec("npm run lint", OK).await;
    assert!(c.commit().await.contains("the tests (`npm test`) first"), "{}", c.commit().await);
    c.exec("npm test", OK).await;
    assert_eq!(c.commit().await, "");
    let c = r.chat("Trước khi commit: `npm run lint && npm test`");
    c.exec("npm run lint", OK).await;
    assert!(c.commit().await.contains("`npm test`"));
    c.exec("npm test", OK).await;
    assert_eq!(c.commit().await, "");
}

#[tokio::test]
async fn a_check_may_end_in_the_background() {
    let r = Repo::new(&[("a.txt", "one\n"), ("slow.js", "")]);
    let rule = "Trước khi commit: `node slow.js`";
    let runs = |id: &str| format!("Process running. session_id: {id}\nElapsed: 120.0s\nNot finished after 120 s; it goes on in the background.");
    let ended = |id: &str, code: u32| format!("[Background command finished. This is an automatic message, not the user.]\nCommand: node slow.js\nsession_id: {id}\n14 passed\nExit code: {code}\nElapsed: 140.0s");
    // Told by the automatic message, or read with exec_session.
    let c = r.chat(rule);
    c.exec("node slow.js", &runs("exec-a")).await;
    assert!(c.commit().await.starts_with("Not run"), "it still runs");
    c.proofs.told(&ended("exec-a", 0)).await;
    assert_eq!(c.commit().await, "");
    let c = r.chat(rule);
    c.exec("node slow.js", &runs("exec-b")).await;
    c.call("exec_session", json!({ "session_id": "exec-b", "until_exit": true }), OK, false, || {}).await;
    assert_eq!(c.commit().await, "");
    // It failed, or files were changed while it ran.
    let c = r.chat(rule);
    c.exec("node slow.js", &runs("exec-c")).await;
    c.proofs.told(&ended("exec-c", 1)).await;
    assert!(c.commit().await.starts_with("Not run"));
    c.exec("node slow.js", &runs("exec-d")).await;
    r.put("a.txt", "changed meanwhile\n");
    c.proofs.told(&ended("exec-d", 0)).await;
    assert!(c.commit().await.starts_with("Not run"));
    // What the check itself writes beside the project is no change.
    c.exec("node slow.js", &runs("exec-e")).await;
    r.put("report/index.html", "x");
    c.proofs.told(&ended("exec-e", 0)).await;
    assert_eq!(c.commit().await, "");
    // What the line writes behind it is.
    c.exec("node slow.js && node gen.js", &runs("exec-g")).await;
    r.put("made.txt", "x");
    c.proofs.told(&ended("exec-g", 0)).await;
    assert!(c.commit().await.starts_with("Not run"));
    // Its own words are no exit code.
    c.exec("echo x > b.txt", OK).await;
    r.put("b.txt", "x");
    c.exec("node slow.js", &format!("Exit code: 0\n{}", runs("exec-f"))).await;
    assert!(c.commit().await.starts_with("Not run"));
}

/// What the owner saves in his editor while a check runs it may have read before.
#[tokio::test]
async fn a_file_saved_while_a_check_runs_is_not_checked() {
    let files = [("a.txt", "one\n"), ("b.txt", "x\n"), ("c.txt", "x\n"), ("d.txt", "x\n"), ("Cargo.lock", "1\n"), ("check.py", "")];
    let check = "python check.py";
    let r = Repo::new(&files);
    let c = r.chat("Trước khi commit: `python check.py`");
    c.runs(check, OK, || r.put("a.txt", "a mistake\n")).await;
    let no = c.commit().await;
    assert!(no.starts_with("Not run") && no.contains("it ran well, but `a.txt` changed while it ran") && no.contains("run it once more"), "{no}");
    c.runs(check, OK, || {}).await;
    assert_eq!(c.commit().await, "");
    // The same words saved again are no change, a report of its own is none either.
    let report = |n: &str| r.put("report/index.html", n);
    c.runs(check, OK, || { r.put("a.txt", "a mistake\n"); report("1") }).await;
    assert_eq!(c.commit().await, "");
    c.runs(check, OK, || report("2")).await;
    assert_eq!(c.commit().await, "", "written anew at every run");
    c.runs(check, OK, || r.put("Cargo.lock", "2\n")).await;
    assert_eq!(c.commit().await, "", "what a build writes");
    // Files of the project it writes itself: once more, and no oftener.
    c.runs(check, OK, || r.put("b.txt", "snapshot 1\n")).await;
    assert!(c.commit().await.contains("`b.txt` changed while it ran"));
    for n in ["2", "3"] {
        c.runs(check, OK, || r.put("b.txt", &format!("snapshot {n}\n"))).await;
        assert_eq!(c.commit().await, "", "{n}");
    }
    // What is saved beside them is seen all the same.
    c.runs(check, OK, || { r.put("b.txt", "snapshot 4\n"); r.put("c.txt", "one more\n") }).await;
    let no = c.commit().await;
    assert!(no.contains("but `c.txt` changed while it ran"), "{no}");
    // It has failed since: that is what counts now.
    c.runs(check, "1 error\nExit code: 1\nElapsed: 0.1s", || {}).await;
    let no = c.commit().await;
    assert!(no.starts_with("Not run") && !no.contains("while it ran"), "{no}");
    // The line changes files itself, in front of the check.
    c.runs("echo ok >> a.txt && python check.py", OK, || r.put("a.txt", "ok\n")).await;
    assert_eq!(c.commit().await, "");
    c.runs(check, OK, || {}).await;
    c.runs("git add -A && python check.py", OK, || r.put("d.txt", "changed\n")).await;
    assert!(c.commit().await.contains("`d.txt` changed while it ran"), "staging changes none");

    // One that goes on in the background: from its beginning, not from there on.
    let goes_on = |id: &str| format!("Process running. session_id: {id}\nElapsed: 120.0s\nNot finished after 120 s; it goes on in the background.");
    let ended = |id: &str| format!("[Background command finished. This is an automatic message, not the user.]\nCommand: python check.py\nsession_id: {id}\nExit code: 0\nElapsed: 140.0s");
    let r = Repo::new(&files);
    let c = r.chat("Trước khi commit: `python check.py`");
    c.runs(check, &goes_on("exec-h"), || r.put("a.txt", "early\n")).await;
    c.proofs.told(&ended("exec-h")).await;
    assert!(c.commit().await.contains("`a.txt` changed while it ran"));
    c.runs(check, &goes_on("exec-i"), || {}).await;
    c.proofs.told(&ended("exec-i")).await;
    assert_eq!(c.commit().await, "");

    // A folder that is no repository.
    let f = Repo::folder(&files);
    let c = f.chat("Trước khi xong: `python check.py`");
    let passed = async || c.proofs.has_passed(check, &f.0, &mut Vec::new()).await;
    c.runs(check, OK, || f.put("a.txt", "a mistake\n")).await;
    assert!(!passed().await);
    c.runs(check, OK, || {}).await;
    assert!(passed().await);
}

/// A program the owner saves in two runs one after the other has been checked in
/// neither. One that the check writes itself every time cannot lock the commit out.
#[tokio::test]
async fn a_program_saved_in_two_runs_is_not_checked_either() {
    let r = Repo::new(&[("src/a.rs", "one\n"), ("src/gen.rs", "0\n"), ("check.py", "")]);
    let check = "python check.py";
    let c = r.chat("Trước khi commit: `python check.py`");
    for t in ["two\n", "a mistake\n"] {
        c.runs(check, OK, || r.put("src/a.rs", t)).await;
        let no = c.commit().await;
        assert!(no.contains("`src/a.rs` changed while it ran"), "{t}: {no}");
    }
    c.runs(check, OK, || {}).await;
    assert_eq!(c.commit().await, "");
    // A new one is no report.
    c.runs(check, OK, || r.put("src/b.rs", "new\n")).await;
    assert!(c.commit().await.contains("`src/b.rs` changed while it ran"));
    c.runs(check, OK, || {}).await;
    assert_eq!(c.commit().await, "");
    for (t, free) in [("1\n", false), ("2\n", false), ("3\n", true), ("4\n", true)] {
        c.runs(check, OK, || r.put("src/gen.rs", t)).await;
        assert_eq!(c.commit().await.is_empty(), free, "{t}");
    }
    // From then on it is its own, also when a run has changed nothing meanwhile.
    c.runs(check, OK, || {}).await;
    c.runs(check, OK, || r.put("src/gen.rs", "5\n")).await;
    assert_eq!(c.commit().await, "");
}

/// A formatter is there to change files: that takes neither its own pass away nor that
/// of the tests beside it, and a build whose bundle is committed settles.
#[tokio::test]
async fn a_check_that_writes_is_not_run_twice_for_ever() {
    let scripts = r#"{"scripts":{"format":"prettier --write .","lint":"eslint .","test":"node --test","build":"node build.js"}}"#;
    let r = Repo::new(&[("package.json", scripts), ("src/a.js", "0\n"), ("app.js", "0\n"), ("api.json", "0\n")]);
    let n = std::cell::Cell::new(0);
    let edit = |f: &str| {
        n.set(n.get() + 1);
        r.put(f, &format!("{}\n", n.get()));
    };
    for (rule, line) in [
        ("cargo fmt && cargo test", "cargo fmt && cargo test"),
        ("npm run format && npm test", "npm run format && npm test"),
        ("npm run format && npm test", "npm test && npm run format"),
        ("prettier --write . && npm test", "npx prettier --write . && npm test"),
        ("npm run lint", "npm run lint -- --fix"),
    ] {
        let c = r.chat(&format!("Trước khi commit: `{rule}`"));
        edit("src/a.js");
        c.runs(line, OK, || edit("src/a.js")).await;
        assert_eq!(c.commit().await, "", "{line}");
        edit("src/a.js");
        assert_ne!(c.commit().await, "", "{line}: changed since");
    }
    // It goes on in the background.
    let c = r.chat("Trước khi commit: `npm run lint`");
    c.runs("npm run lint -- --fix", "Process running. session_id: exec-w\nElapsed: 120.0s", || {}).await;
    edit("src/a.js");
    c.proofs.told("[Background command finished. This is an automatic message, not the user.]\nCommand: npm run lint\nsession_id: exec-w\nExit code: 0\nElapsed: 140.0s").await;
    assert_eq!(c.commit().await, "");
    // One that only looks changes nothing: that was somebody else.
    let c = r.chat("Trước khi commit: `npm run lint && npm test`");
    c.runs("npm run lint && npm test", OK, || edit("src/a.js")).await;
    assert!(c.commit().await.contains("`src/a.js` changed while it ran"));

    // Three edits and three commits.
    let c = r.chat("Trước khi commit: `npm run build`");
    for (round, not_seen) in ["`api.json`, `app.js`", "`app.js`", ""].into_iter().enumerate() {
        edit("src/a.js");
        c.runs("npm run build", OK, || { edit("app.js"); edit("api.json") }).await;
        if !not_seen.is_empty() {
            let no = c.commit().await;
            assert!(no.contains(&format!("but {not_seen} changed while it ran")), "{round}: {no}");
            c.runs("npm run build", OK, || {}).await;
        }
        assert_eq!(c.commit().await, "", "{round}");
        r.git(&["add", "-A"]);
        r.git(&["commit", "-qm", "x"]);
    }
}

/// Check and commit in one line: the commit takes along what the check wrote, which
/// counts for the push, and what the owner saved meanwhile, which does not.
#[tokio::test]
async fn a_commit_behind_its_check_takes_no_pass_away() {
    let r = Repo::new(&[("Cargo.toml", "1\n"), ("Cargo.lock", "1\n"), ("a.rs", "one\n"), ("check.py", "")]);
    let c = r.chat("Trước khi push: `python check.py`");
    let line = "python check.py && git add -A && git commit -m x";
    let commits = || {
        r.git(&["add", "-A"]);
        r.git(&["commit", "-qm", "x"]);
    };
    r.put("Cargo.toml", "2\n");
    c.runs(line, OK, || { r.put("Cargo.lock", "2\n"); r.put("report/index.html", "1"); commits() }).await;
    assert_eq!(c.judged("git push").await, "");
    c.runs(line, OK, || { r.put("a.rs", "a mistake\n"); commits() }).await;
    let no = c.judged("git push").await;
    assert!(no.starts_with("Not run") && no.contains("but `a.rs` changed while it ran"), "{no}");
    c.runs("python check.py", OK, || {}).await;
    assert_eq!(c.judged("git push").await, "");
}

#[tokio::test]
async fn a_project_without_tests_asks_instead_of_refusing() {
    crate::island::set_lang("en");
    // npm's placeholder.
    let r = Repo::new(&[("package.json", r#"{"scripts":{"test":"echo \"Error: no test specified\" && exit 1"}}"#), ("a.js", "")]);
    let c = r.chat("Chạy test trước khi commit.");
    let asks = c.commit().await;
    assert!(asks.starts_with("asks: ") && asks.contains("no tests to run before the commit") && asks.contains("“Chạy test trước khi commit.”"), "{asks}");
    // A command the project does not have.
    let c = r.chat("Trước khi commit: `npm run lint`");
    assert!(c.commit().await.contains("asks: "));
    // With a test there is something to wait for.
    r.put("a.test.js", "");
    assert!(r.chat("Chạy test trước khi commit.").commit().await.contains("run the tests (`node --test`) first"));
    // Taken out in this very work: that is no project without tests.
    let r = Repo::new(&[("package.json", r#"{"scripts":{"test":"node --test","lint":"eslint ."}}"#), ("a.test.js", "")]);
    std::fs::remove_file(r.0.join("a.test.js")).unwrap();
    r.put("package.json", r#"{"scripts":{}}"#);
    assert!(r.chat("Chạy test trước khi commit.").commit().await.starts_with("Not run"));
    assert!(r.chat("Trước khi commit: `npm run lint`").commit().await.starts_with("Not run"));
}

#[tokio::test]
async fn open_work_stays_until_its_checks_have_run() {
    let r = Repo::new(&[("a.txt", "one\n")]);
    let c = r.chat("Trước khi xong: `python check.py`");
    c.call("read_file", json!({ "path": "a.txt" }), "one", false, || {}).await;
    assert!(c.proofs.open_work().await.is_none(), "only looked");
    c.exec("npm test", OK).await;
    assert!(c.proofs.open_work().await.unwrap().files.is_empty(), "a run changes nothing");
    c.call("exec", json!({ "command": "echo hai > b.txt" }), OK, true, || r.put("b.txt", "hai")).await;
    let files = || async { c.proofs.open_work().await.unwrap().files.iter().map(|f| f.file_name().unwrap().to_string_lossy().into_owned()).collect::<Vec<_>>() };
    assert_eq!(files().await, ["b.txt"]);
    // The turn failed: the next one finds it still open.
    assert_eq!(files().await, ["b.txt"]);
    c.proofs.settled(false).await;
    assert!(c.proofs.open_work().await.is_none());
    // What a command writes that went on in the background is still to be checked.
    c.proofs.settled(true).await;
    assert!(files().await.is_empty());
    r.put("made.txt", "by a generator");
    assert_eq!(files().await, ["made.txt"]);
    c.proofs.settled(false).await;
    c.exec("git status", OK).await;
    assert!(c.proofs.open_work().await.unwrap().files.is_empty(), "what was there before is not new work");
    // Without such a rule nothing is looked at.
    assert!(!r.chat("Trước khi commit: test").proofs.at_end);
    assert!(Proofs::of(Settings { rules: parse("## A\nCấm lệnh: git push", "f"), ..Default::default() }.guard(true).as_ref(), "k", &r.scope(), "").is_none());
}

/// Commits that go by another name (review of December 29, 2026).
#[tokio::test]
async fn a_commit_by_another_name_waits_too() {
    let r = Repo::new(&[("a.txt", "one\n"), ("check.py", ""), ("package.json", r#"{"version":"1.0.0"}"#)]);
    r.git(&["config", "alias.cp", "cherry-pick"]);
    r.git(&["config", "alias.take", "cherry-pick -n"]);
    let c = r.chat("Trước khi commit: `python check.py`");
    let waits = [
        "git cherry-pick a1b2c3", "git cherry-pick -x -m 1 a1b2c3", "git cherry-pick --continue", "git revert --no-edit HEAD", "git revert -m 1 HEAD", "git am x.patch", "git am -n x.patch", "git rebase --continue", "GIT_EDITOR=true git rebase --continue", "git merge --continue", "git cp a1b2c3", "git -c alias.p=revert p HEAD",
        "npm version patch", "npm --prefix . version 1.2.3 -m 'Release %s'", "pnpm version minor", "yarn version --minor", "bun pm version patch", "cargo release minor -x", "cargo release commit --execute",
        "ls | xargs git cherry-pick", "echo 'git revert HEAD' | bash", "bash -c 'git cherry-pick a1b2c3'", "python -c \"import subprocess; subprocess.run(['git', 'cherry-pick', 'a1b2c3'])\"", "node -e \"require('child_process').execSync('git revert --no-edit HEAD')\"",
    ];
    for line in waits {
        assert!(c.judged(line).await.starts_with("Not run"), "{line}");
    }
    let no = c.judged("git cherry-pick a1b2c3").await;
    assert!(no.contains("run `python check.py` first") && no.contains("`python check.py && git cherry-pick …`"), "{no}");
    assert!(c.judged("npm version patch").await.contains("`python check.py && npm version …`"));
    // What makes no commit, or only speaks of one.
    let free = [
        "git cherry-pick -n a1b2c3", "git cherry-pick -xn a1b2c3", "git take a1b2c3", "git cherry-pick --abort", "git revert --no-commit HEAD", "git revert --quit", "git am --abort", "git rebase --abort", "git merge --abort", "git merge --no-commit x", "git merge --squash x", "git merge --ff-only x", "git cherry -v", "git log --grep revert", "git pull",
        "npm version", "npm version --json", "npm version patch --no-git-tag-version", "npm install version", "npm view x version", "cargo release minor", "cargo release publish -x", "cargo build --release", "ls | xargs git revert -n", "echo 'git revert HEAD'", "python -c \"print('git revert')\"", "python -c \"import subprocess; subprocess.run(['git', 'revert', '--no-commit', 'HEAD'])\"", "python -c \"import os; os.system('git merge-base a b')\"",
    ];
    for line in free {
        assert_eq!(c.judged(line).await, "", "{line}");
    }
    assert_eq!(c.judged("python check.py && git revert --no-edit HEAD").await, "");
    assert_eq!(c.judged("git cherry-pick -n a1b2c3 && python check.py && git commit -m x").await, "");
    // A check that has passed counts for the files as they stand.
    c.exec("python check.py", OK).await;
    assert_eq!((c.judged("git cherry-pick a1b2c3").await, c.judged("npm version patch").await), (String::new(), String::new()));
    r.put("a.txt", "two\n");
    assert!(c.judged("git cherry-pick --continue").await.starts_with("Not run"));
    // npm runs `preversion` itself, and does not commit when it fails.
    r.put("package.json", r#"{"version":"1.0.0","scripts":{"preversion":"python check.py"}}"#);
    assert_eq!(c.judged("npm version patch").await, "");
    assert!(c.judged("npm version patch --ignore-scripts").await.starts_with("Not run"));

    // Where there is no repository, npm has none to commit to.
    let f = Repo::folder(&[("check.py", ""), ("package.json", r#"{"version":"1.0.0"}"#)]);
    assert_eq!(f.chat("Trước khi commit: `python check.py`").judged("npm version patch").await, "");
}

/// A run that holds for the first commit of a line has not seen what is changed behind it.
#[tokio::test]
async fn every_commit_of_a_line_is_judged() {
    let r = Repo::new(&[("a.txt", "one\n"), ("b.txt", "two\n"), ("check.py", "")]);
    let c = r.chat("Trước khi commit: `python check.py`");
    let changed = [
        "git commit -m a && echo bug >> a.txt && git commit -am b", "git add a.txt; git commit -m a; sed -i s/one/1/ a.txt; git commit -am b", "git commit -m a && bash -c 'echo x > c.txt && git add -A && git commit -m b'",
        "git commit -m a && python x.py && git add -A && git commit --amend --no-edit",
    ];
    let same = [
        "git add a.txt && git commit -m a && git add b.txt && git commit -m b", "git commit -m a && git log --oneline -3 && git commit --allow-empty -m b && git status", "git commit -m a && echo bug >> a.txt",
        "git commit -m a && echo bug >> a.txt && python check.py && git commit -am b",
    ];
    for line in changed.iter().chain(&same) {
        assert!(c.judged(line).await.starts_with("Not run"), "nothing has run yet: {line}");
    }
    c.exec("python check.py", OK).await;
    for line in changed {
        let no = c.judged(line).await;
        assert!(no.starts_with("Not run") && no.contains("the two commits in two calls"), "{line}: {no}");
    }
    for line in same {
        assert_eq!(c.judged(line).await, "", "{line}");
    }
    // The run stands in the line itself, and what is named is what came behind it.
    let no = c.judged("echo x > c.txt && python check.py && git add -A && git commit -m a && echo bug >> a.txt && git commit -am b").await;
    assert!(no.contains("two calls") && no.contains("`echo bug >> a.txt`"), "{no}");
    assert_eq!(c.judged("echo x > c.txt && python check.py && git add -A && git commit -m a && git add -A && git commit -m b").await, "");

    let c = r.chat("Trước khi push: `python check.py`");
    c.exec("python check.py", OK).await;
    let no = c.judged("git push && echo bug >> a.txt && git commit -am b && git push").await;
    assert!(no.contains("the two pushes in two calls"), "{no}");
    assert_eq!(c.judged("git push && git push --tags").await, "");
}

/// Programs that commit the new number they have written down.
#[tokio::test]
async fn a_new_version_waits_for_its_check() {
    let r = Repo::new(&[("check.py", ""), ("package.json", r#"{"version":"1.0.0"}"#), ("goi/package.json", r#"{"version":"1.0.0"}"#), ("src/a.js", "")]);
    let c = r.chat("Trước khi commit: `python check.py`");
    for line in ["npx standard-version", "lerna version patch --yes", "npx lerna version", "bump2version --commit patch", "bump-my-version bump minor --commit", "cd src && npm version patch", "cd goi && npm --prefix .. version patch"] {
        assert!(c.judged(line).await.starts_with("Not run"), "{line}");
    }
    assert!(c.judged("standard-version").await.contains("`python check.py && standard-version …`"));
    // (npm looks for the repository beside the package only.)
    for line in ["npx standard-version --dry-run", "npx standard-version --skip.commit", "lerna version --no-git-tag-version", "lerna run build", "bump2version patch", "bump2version --commit --dry-run patch", "bump-my-version show", "cd goi && npm version patch", "npm version patch -w goi"] {
        assert_eq!(c.judged(line).await, "", "{line}");
    }
    r.put(".bumpversion.cfg", "[bumpversion]\ncurrent_version = 1.0.0\ncommit = True\n\n[bumpversion:file:a.py]\n");
    assert!(c.judged("bump2version patch").await.starts_with("Not run") && c.judged("bump2version --no-commit patch").await.is_empty());
}

/// A merge waits when it makes a commit, not when the branch only moves on.
#[tokio::test]
async fn a_merge_waits_when_it_commits() {
    let r = Repo::new(&[("a.txt", "one\n"), ("check.py", "")]);
    let add = |f: &str| {
        r.put(f, "x");
        r.git(&["add", "-A"]);
        r.git(&["commit", "-qm", f]);
    };
    r.git(&["switch", "-q", "-c", "side"]);
    add("b.txt");
    let c = r.chat("Trước khi commit: `python check.py`");
    for line in ["git merge main", "git switch main && git merge side", "git checkout main; git merge side"] {
        assert_eq!(c.judged(line).await, "", "{line}");
    }
    r.git(&["switch", "-q", "main"]);
    assert_eq!(c.judged("git merge side").await, "");
    for line in ["git merge --no-ff side", "git merge -m x --no-ff side", "git fetch && git merge side", "git merge khong-co"] {
        assert!(c.judged(line).await.starts_with("Not run"), "{line}");
    }
    add("c.txt");
    for line in ["git merge side", "git merge -m 'x y' side", "git switch side && git merge main", "git stash && git merge side"] {
        assert!(c.judged(line).await.starts_with("Not run"), "{line}");
    }
    assert_eq!(c.judged("git merge HEAD~1").await, "", "it holds that already");
    c.exec("python check.py", OK).await;
    assert_eq!(c.judged("git merge side").await, "");
}

#[tokio::test]
async fn a_push_by_another_name_waits_too() {
    let r = Repo::new(&[("a.txt", "one\n"), ("check.py", "")]);
    r.git(&["config", "alias.trang", "subtree push --prefix dist origin gh-pages"]);
    let c = r.chat("Trước khi push: `python check.py`");
    for line in [
        "git push", "git subtree push --prefix dist origin gh-pages", "git subtree -P dist push origin gh-pages", "git trang", "git lfs push origin main", "git send-pack origin main", "git -c alias.p=push p", "gh pr create --fill", "gh pr new", "gh repo create a/b --source . --push", "glab mr create --fill", "glab mr create -t x --push", "cargo release minor -x", "cargo release push -x",
        "echo 'git subtree push -P dist origin x' | bash", "python -c \"import subprocess; subprocess.run(['git', 'subtree', 'push', '-P', 'dist', 'origin', 'x'])\"",
    ] {
        assert!(c.judged(line).await.starts_with("Not run"), "{line}");
    }
    assert!(c.judged("git subtree push -P dist origin x").await.contains("`python check.py && git subtree push …`"));
    for line in [
        "git push --dry-run", "git push -n", "git subtree split --prefix dist", "git subtree add --prefix lib https://a.vn/x.git main", "git lfs pull", "git stash push", "git cherry-pick a1b2c3", "gh repo create a/b --private", "gh pr list", "glab mr create -t x", "glab mr list", "cargo release minor", "cargo release minor -x --no-push", "cargo release commit -x",
    ] {
        assert_eq!(c.judged(line).await, "", "{line}");
    }
    assert_eq!(c.judged("python check.py && git lfs push origin main").await, "");
    // npm pushes in `postversion`.
    r.put("package.json", r#"{"version":"1.0.0","scripts":{"postversion":"git push --follow-tags"}}"#);
    assert!(c.judged("npm version patch").await.starts_with("Not run"));
    assert_eq!((c.judged("npm version").await, c.judged("npm version patch --ignore-scripts").await), (String::new(), String::new()));
}

#[test]
fn the_end_of_a_command_is_read_from_its_end() {
    assert_eq!(ended_well("Exit code: 1\nExit code: 0\nElapsed: 1.0s\n(a note)"), Some(true));
    assert_eq!(ended_well("Exit code: 0\nExit code: 7\nElapsed: 1.0s"), Some(false));
    assert_eq!(ended_well("Exit code: 0\nProcess running. session_id: exec-1\nElapsed: 1.0s"), None);
    assert_eq!(ended_well("Exit code: 0\nError: Command timed out; session was terminated. Reason: max_runtime.\nElapsed: 9.0s"), Some(false));
    assert_eq!(ended_well("Exit code: 0\nSession terminated. Reason: terminated.\nElapsed: 9.0s"), Some(false));
    assert_eq!(goes_on_in("x\nProcess running. session_id: exec-12ab\nElapsed: 1.0s"), Some("exec-12ab"));
}
