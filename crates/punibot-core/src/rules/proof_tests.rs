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

#[test]
fn the_end_of_a_command_is_read_from_its_end() {
    assert_eq!(ended_well("Exit code: 1\nExit code: 0\nElapsed: 1.0s\n(a note)"), Some(true));
    assert_eq!(ended_well("Exit code: 0\nExit code: 7\nElapsed: 1.0s"), Some(false));
    assert_eq!(ended_well("Exit code: 0\nProcess running. session_id: exec-1\nElapsed: 1.0s"), None);
    assert_eq!(ended_well("Exit code: 0\nError: Command timed out; session was terminated. Reason: max_runtime.\nElapsed: 9.0s"), Some(false));
    assert_eq!(ended_well("Exit code: 0\nSession terminated. Reason: terminated.\nElapsed: 9.0s"), Some(false));
    assert_eq!(goes_on_in("x\nProcess running. session_id: exec-12ab\nElapsed: 1.0s"), Some("exec-12ab"));
}
