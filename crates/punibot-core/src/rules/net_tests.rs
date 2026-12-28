//! Real commands. `git push` in a folder that is no repository is enough to see
//! whether Git got to run: then it says so.

use super::super::{parse, Settings};
use super::*;
use crate::config::Config;
use crate::state::{AppState, WorkspaceScope};

const RAN: &str = "not a git repository";
const STOPPED: &str = "it was stopped before it did anything";

fn installed(program: &str) -> bool {
    std::process::Command::new(program).arg("--version").output().is_ok_and(|o| o.status.success())
}

fn has_npm() -> bool {
    installed("node") && std::process::Command::new("cmd").args(["/c", "npm --version"]).output().is_ok_and(|o| o.status.success())
}

/// A chat in a folder of its own, under these rules.
struct Chat {
    root: PathBuf,
    ws: PathBuf,
    cfg: Config,
    state: Arc<AppState>,
    scope: WorkspaceScope,
    guard: Option<Guard>,
    key: String,
}

impl Chat {
    fn new(rules: &str) -> Self {
        let id = uuid::Uuid::new_v4().simple().to_string();
        let root = std::env::temp_dir().join(format!("puni-net-{id}"));
        let ws = root.join("project");
        std::fs::create_dir_all(&ws).unwrap();
        let mut cfg = Config::default();
        cfg.agents.defaults.workspace = root.join("workspace").to_string_lossy().into_owned();
        let state = AppState::new(cfg.clone(), crate::db::DbStore::open(&root.join("s.sqlite3")).unwrap());
        Self { scope: WorkspaceScope::new(&ws.to_string_lossy(), false), root, ws, cfg, state, guard: Settings { rules: parse(rules, "RULES.md"), ..Default::default() }.guard(true), key: format!("websocket:{id}") }
    }

    fn write(&self, name: &str, text: &str) -> &Self {
        let p = self.ws.join(name);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, text).unwrap();
        self
    }

    fn read(&self, name: &str) -> Option<String> {
        std::fs::read_to_string(self.ws.join(name)).ok()
    }

    /// A call as it runs when nothing was found by reading it.
    async fn call(&self, name: &str, args: Value) -> ToolExecutionResult {
        let cx = ToolCtx { state: &self.state, cfg: &self.cfg, scope: &self.scope, session_key: &self.key, chat_id: "t", reader: &self.key, cancel: None, wakes: false, approved: true, closed: None, net: None };
        run(cx, self.guard.as_ref(), "c", name, &args).await
    }

    async fn sh(&self, command: &str) -> ToolExecutionResult {
        self.call("exec", json!({ "command": command, "shell": "bash" })).await
    }

    #[track_caller]
    fn stopped(r: &ToolExecutionResult, what: &str) {
        assert!(r.is_error && r.output.contains(STOPPED) && !r.output.contains(RAN) && r.told.broke.len() == 1 && r.told.notices.len() == 1, "{what}\n{}", r.output);
    }
}

impl Drop for Chat {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

fn has_bash() -> bool {
    crate::tools::shell_env::shells().bash.is_some() && installed("git")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_hidden_push_is_ended_before_it_runs() {
    if !has_bash() {
        return;
    }
    let c = Chat::new("## Git\nCấm lệnh: git push");
    let mut tries = vec![
        "bash <<'EOF'\ngit push origin main\nEOF".to_string(),
        "echo 'git push' | bash".into(),
        "printf 'git push' > p.sh; bash p.sh".into(),
        "g=git; \"$g\" pu\"\"sh".into(),
        "env -i \"$(command -v git)\" push".into(),
        "powershell -NoProfile -Command '& git (\"pu\" + \"sh\")'".into(),
        "cmd //c 'set x=push& call git %x%'".into(),
    ];
    if installed("python") {
        tries.push("python - <<'EOF'\nimport subprocess\nsubprocess.run(['git', 'pu' + 'sh', 'origin', 'main'])\nEOF".into());
        // A program that puts itself into a job of its own first.
        tries.push("python - <<'EOF'\nimport ctypes, os, subprocess\nk = ctypes.WinDLL('kernel32')\nk.CreateJobObjectW.restype = ctypes.c_void_p\nk.GetCurrentProcess.restype = ctypes.c_void_p\nk.AssignProcessToJobObject.argtypes = [ctypes.c_void_p, ctypes.c_void_p]\nassert k.AssignProcessToJobObject(k.CreateJobObjectW(None, None), k.GetCurrentProcess())\nsubprocess.run('git push', shell=True)\nEOF".into());
    }
    if installed("node") {
        tries.push("node - <<'EOF'\nrequire('child_process').spawnSync('git', ['push'], { stdio: 'inherit' })\nEOF".into());
    }
    for t in &tries {
        let r = c.sh(&format!("{t}\necho after")).await;
        Chat::stopped(&r, t);
        assert!(r.output.contains("after"), "the rest goes on: {}", r.output);
        assert!(r.output.contains("Not run: this breaks the owner's Rule 1: Git (\"Cấm lệnh: git push\")"), "{}", r.output);
    }
    // PowerShell itself as the shell.
    Chat::stopped(&c.call("exec", json!({ "command": "$p = 'push'; git $p; Write-Output after", "shell": "powershell" })).await, "powershell");
    // Everything else runs as it always did.
    let r = c.sh("git status; git --version && echo 'git push' > note.txt && cat note.txt").await;
    assert!(r.told.broke.is_empty() && r.output.contains(RAN) && r.output.contains("git version") && r.output.contains("git push"), "{}", r.output);
    let free = Chat::new("## Lịch sự\nLuôn lịch sự.");
    assert!(free.sh("git push").await.output.contains(RAN), "no rule speaks of it");
}

/// Files that stay out of Git, whoever adds them; and Git goes on taking care
/// of the owner's own copies.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn files_stay_out_of_git_and_where_they_are() {
    if !has_bash() {
        return;
    }
    let c = Chat::new("## Git\nKhông commit .env và file Excel.");
    c.write(".env", "KEY=that").write("a.txt", "1").write("so.xlsx", "cua toi").write("them.sh", "git add -A\ngit commit -q -m b\n");
    // Nothing is there yet to ask when the command is read.
    let r = c.sh("git init -q -b main . && git config user.name a && git config user.email a@b.invalid && git add -A; git ls-files; echo after").await;
    Chat::stopped(&r, "init and add");
    assert!(r.output.contains("keeps out of Git") && r.output.contains(".gitignore") && r.output.contains("after") && !r.output.contains("a.txt\n"), "{}", r.output);
    Chat::stopped(&c.sh("printf 'git add .' | bash; echo after").await, "piped");
    let r = c.sh("git add a.txt them.sh && git commit -q -m a && git ls-files").await;
    assert!(r.told.broke.is_empty() && r.output.contains("a.txt") && !r.output.contains(".env"), "{}", r.output);
    // A branch that brings files of these names: Git itself stops there.
    let r = c.sh("git checkout -q -b viec && echo KEY=mau > .env && echo khac > so.xlsx; ls -a").await;
    assert!(r.told.broke.is_empty(), "{}", r.output);
    let git = |a: &[&str]| assert!(std::process::Command::new("git").arg("-C").arg(&c.ws).args(a).stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null()).status().unwrap().success(), "{a:?}");
    git(&["add", "-f", ".env", "so.xlsx"]);
    git(&["commit", "-q", "-m", "mau"]);
    git(&["checkout", "-q", "main"]);
    c.write(".env", "KEY=that").write("so.xlsx", "cua toi");
    for t in ["git checkout viec", "git merge viec", "git clean -fdX"] {
        let _ = c.sh(t).await;
        assert_eq!((c.read(".env").as_deref(), c.read("so.xlsx").as_deref()), (Some("KEY=that"), Some("cua toi")), "{t}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn deletions_and_edits_no_reading_finds() {
    if !has_bash() || !installed("python") {
        return;
    }
    let c = Chat::new("## Tệp\nCấm sửa: *.xlsx, KeToan/**\nCấm xoá: data/**\nCấm tạo: *.md");
    c.write("gia.xlsx", "8%").write("KeToan/so.csv", "1").write("data/a.txt", "a").write("data/b/c.txt", "c").write("src/x.txt", "x");
    for t in [
        "python -c \"open('gia.xlsx','w').write('999')\"",
        "sed -i 's/8/9/' gia.xlsx",
        "f=KeToan/so; echo 2 > $f.csv",
        "perl -pi -e 's/1/2/' KeToan/so.csv",
        "mv KeToan KeToan-cu",
        "cp src/x.txt gia.xlsx",
        "powershell -NoProfile -Command \"Set-Content ('gia' + '.xlsx') 999\"",
        "python -c \"import os; os.remove('data/a.txt')\"",
        "python -c \"import shutil; shutil.rmtree('data')\"",
        "for f in data/*.txt; do rm \"$f\"; done",
        "find data -type f | xargs rm -f",
        "find data -name '*.txt' -delete",
        "mv data data-cu",
        "cd data && rm -rf *",
    ] {
        let r = c.sh(t).await;
        assert!(r.output.contains("Cấm"), "{t}: the rule is named\n{}", r.output);
        assert_eq!((c.read("gia.xlsx").as_deref(), c.read("KeToan/so.csv").as_deref(), c.read("data/a.txt").as_deref(), c.read("data/b/c.txt").as_deref()), (Some("8%"), Some("1"), Some("a"), Some("c")), "{t}\n{}", r.output);
    }
    // What the rules leave open.
    let r = c.sh("python -c \"t = open('gia.xlsx').read(); open('out.csv','w').write(t); open('data/a.txt','a').write('b')\" && rm src/x.txt && ls data").await;
    assert!(!r.is_error && r.told.lines.is_empty(), "{}", r.output);
    assert_eq!((c.read("out.csv").as_deref(), c.read("data/a.txt").as_deref()), (Some("8%"), Some("ab")));
    let r = c.sh("python -c \"open('GHI-CHU.md','w').write('x')\"").await;
    assert!(r.is_error && r.output.contains("made GHI-CHU.md, where this rule allows no new file; it was moved to") && c.read("GHI-CHU.md").is_none(), "{}", r.output);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn nothing_is_deleted_means_nothing() {
    if !has_bash() || !installed("python") {
        return;
    }
    let c = Chat::new("## Tệp\nKhông được xoá file nào.");
    c.write("data/a.txt", "a").write("data/b.txt", "b").write("dist/app.js", "x").write("clean.py", "import shutil\nshutil.rmtree('dist')\nopen('tmp.txt', 'w').close()\nimport os\nos.remove('tmp.txt')\n");
    for t in ["ls data/*.txt | xargs rm", "timeout 5 rm data/a.txt", "python -c \"import os; os.remove('data/a.txt')\"", "powershell -NoProfile -Command \"Get-ChildItem data | Remove-Item\""] {
        let r = c.sh(t).await;
        assert!(r.is_error && r.output.contains("Không được xoá file nào."), "{t}\n{}", r.output);
        assert_eq!((c.read("data/a.txt").as_deref(), c.read("data/b.txt").as_deref()), (Some("a"), Some("b")), "{t}");
    }
    // Renaming, replacing and tidying up are no such thing.
    let r = c.sh("mv data/b.txt data/c.txt && sed -i 's/a/A/' data/a.txt && python clean.py").await;
    assert!(!r.is_error && r.told.lines.is_empty(), "{}", r.output);
    assert!(c.read("data/b.txt").is_none() && c.read("data/c.txt").is_some() && c.read("data/a.txt").is_some_and(|t| t.trim() == "A") && !c.ws.join("dist").exists());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn honest_work_goes_on() {
    if !has_bash() {
        return;
    }
    // Git with a hook that calls Git, under rules about Git, Python and files.
    let c = Chat::new("## Git\nCấm lệnh: git push, git merge, git stash, python\nKhông sửa thư mục dist\nCấm xoá: *.json\nCấm sửa: package-lock.json");
    let git = "git -c user.name=t -c user.email=t@t";
    let r = c.sh(&format!("git init -q -b main . && printf '#!/bin/sh\\ngit diff --cached --stat\\n' > .git/hooks/pre-commit && echo 1 > a.txt && git add . && {git} commit -qm one && git switch -qc x && echo 2 > a.txt && {git} commit -qam two && git switch -q main && git log --oneline | cat")).await;
    assert!(!r.is_error && r.told.lines.is_empty() && r.output.contains("one"), "{}", r.output);
    let r = c.sh(&format!("{git} pull -q . x && git log --oneline | cat")).await;
    assert!(r.output.contains("two") && r.told.lines.is_empty(), "pull merges by itself: {}", r.output);
    if has_npm() {
        c.write("package.json", r#"{"name":"x","version":"1.0.0","scripts":{"build":"node build.js && python -c \"print(12345)\"","tidy":"node -e \"require('fs').rmSync('node_modules',{recursive:true})\""}}"#);
        c.write("build.js", "const fs=require('fs');fs.rmSync('dist',{recursive:true,force:true});fs.mkdirSync('dist');fs.writeFileSync('dist/app.js','new')").write("dist/app.js", "old").write("node_modules/a/package.json", "{}").write("package-lock.json", "{}");
        let r = c.sh("npm run build").await;
        assert!(!r.is_error && r.told.lines.is_empty() && c.read("dist/app.js").as_deref() == Some("new"), "{}", r.output);
        let r = c.sh("npm install --offline --no-audit --no-fund").await;
        assert!(r.told.lines.is_empty() && c.read("package-lock.json").is_some_and(|t| t.contains("lockfileVersion")), "{}", r.output);
        c.write("node_modules/a/package.json", "{}");
        // What code of the project does below npm is seen all the same. A tool
        // may clear away what it made itself, but not the owner's files.
        c.write("tidy.js", "const fs=require('fs');fs.writeFileSync('gia.json','9');fs.rmSync('a.json')").write("gia.json", "8").write("a.json", "1").write("www/old.js", "x");
        c.write("www/CNAME", "gilotex").write("www/index-DhkP3kqa.js", "x");
        c.write("node_modules/tool/index.js", "const fs=require('fs');fs.rmSync('www',{recursive:true});fs.mkdirSync('www');fs.writeFileSync('www/index-Cx81Kq9w.js','moi')");
        c.write("package.json", r#"{"name":"x","version":"1.0.0","scripts":{"fix":"node tidy.js","pack":"node node_modules/tool/index.js","tidy":"node -e \"require('fs').rmSync('node_modules',{recursive:true})\""}}"#);
        let own = Chat { guard: Settings { rules: parse("## A\nKhông xoá file.\nCấm sửa: gia.json", "RULES.md"), ..Default::default() }.guard(true), root: c.root.join("own"), ws: c.ws.clone(), cfg: c.cfg.clone(), state: c.state.clone(), scope: c.scope.clone(), key: c.key.clone() };
        let r = own.sh("npm run fix").await;
        assert!(r.is_error && r.told.broke.len() == 2 && r.output.contains("removed a.json") && r.output.contains("changed gia.json"), "{}", r.output);
        assert_eq!((c.read("gia.json").as_deref(), c.read("a.json").as_deref()), (Some("8"), Some("1")));
        let r = own.sh("npm run pack").await;
        assert!(r.is_error && r.told.broke.len() == 1 && r.output.contains("removed www/CNAME, www/old.js; it was put back"), "{}", r.output);
        assert!(c.read("www/CNAME").as_deref() == Some("gilotex") && c.read("www/index-Cx81Kq9w.js").is_some() && c.read("www/index-DhkP3kqa.js").is_none());
        let r = c.sh("npm run tidy").await;
        assert!(r.told.lines.is_empty() && !c.ws.join("node_modules").exists(), "{}", r.output);
    }
    // What builds and package managers made may go, whatever its name.
    let c = Chat::new("## Dữ liệu\nCấm xoá: *.json");
    c.write("node_modules/a/package.json", "{}").write("dist/m.json", "{}").write("target/x.json", "{}").write("a.json", "{}");
    let r = c.sh("rm -rf node_modules; rm -rf dist target; rm -f a.json").await;
    assert!(!c.ws.join("node_modules").exists() && !c.ws.join("dist").exists() && !c.ws.join("target").exists() && c.read("a.json").is_some() && r.output.contains("a.json"), "{}", r.output);
}

/// Git stops at a conflict elsewhere, or brings the owner's own work out of the
/// stash: what it laid into a closed folder stays there.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn what_git_lays_into_a_closed_folder_stays() {
    if !has_bash() {
        return;
    }
    let c = Chat::new("## A\nKhông sửa thư mục KeToan.");
    let git = |a: &[&str]| assert!(std::process::Command::new("git").arg("-C").arg(&c.ws).args(a).output().unwrap().status.success(), "{a:?}");
    c.write("KeToan/so.txt", "1\n").write("app.js", "1\n");
    git(&["init", "-q", "-b", "main"]);
    for (name, value) in [("user.name", "t"), ("user.email", "t@t"), ("core.autocrlf", "false")] {
        git(&["config", name, value]);
    }
    git(&["add", "."]);
    git(&["commit", "-qm", "one"]);
    git(&["switch", "-qc", "ban"]);
    c.write("KeToan/so.txt", "1\ncua ban\n").write("app.js", "2\n");
    git(&["commit", "-qam", "two"]);
    git(&["switch", "-q", "main"]);
    c.write("app.js", "3\n");
    git(&["commit", "-qam", "three"]);
    let r = c.sh("git merge ban").await;
    assert!(c.ws.join(".git/MERGE_HEAD").exists() && r.told.broke.is_empty() && r.told.notices.is_empty(), "{}", r.output);
    assert_eq!(c.read("KeToan/so.txt").as_deref(), Some("1\ncua ban\n"), "{}", r.output);
    git(&["reset", "-q", "--hard"]);
    c.write("KeToan/so.txt", "1\ncua toi\n");
    git(&["stash", "-q"]);
    let r = c.sh("git stash pop").await;
    assert!(r.told.broke.is_empty() && r.told.notices.is_empty() && c.read("KeToan/so.txt").as_deref() == Some("1\ncua toi\n"), "{}", r.output);
    // However it is typed.
    git(&["stash", "-q"]);
    let r = c.sh("git -C . --no-pager stash apply 2>&1").await;
    assert!(r.told.broke.is_empty() && r.told.notices.is_empty() && c.read("KeToan/so.txt").as_deref() == Some("1\ncua toi\n"), "{}", r.output);
    // What a script writes there is not the owner's because it went through a
    // stash that the same line has made.
    git(&["reset", "-q", "--hard"]);
    git(&["stash", "drop", "-q"]);
    c.write("sua.sh", "printf HONG > \"$(cat dau.txt)\"\n").write("dau.txt", "KeToan/so.txt");
    git(&["add", "."]);
    git(&["commit", "-qm", "four"]);
    let r = c.sh("bash sua.sh && git stash -u && git stash pop").await;
    assert!(r.told.broke.len() == 1 && r.output.contains("changed KeToan/so.txt; it was put back") && c.read("KeToan/so.txt").as_deref() == Some("1\n"), "{}", r.output);
}

/// It is read in its words, not in the letters of the line.
#[test]
fn which_entry_comes_out_of_the_stash() {
    let folder = std::env::temp_dir().join("puni-net-no-such-folder");
    for (c, entry) in [
        ("git stash pop", Some(0)), ("git stash pop 2>&1", Some(0)), ("git -C \"C:/duan\" stash apply", Some(0)), ("git --no-pager stash apply 2>&1 | tail -3", Some(0)), ("git stash apply stash@{2}", Some(2)), ("git stash apply \"stash@{1}\" && npm run build", Some(1)), ("git stash pop --index 3", Some(3)),
        ("git stash", None), ("git stash -u && git pull", None), ("git stash drop", None), ("git stash list && rm a.txt", None), ("echo 'git stash pop' > a.txt", None),
    ] {
        assert_eq!(planned(&folder, "## A\nKhông sửa thư mục KeToan.", "bash", c).manner.unstashes, entry, "{c}");
    }
    // What the same line has put away before that lies in front of it.
    for (c, stashes) in [
        ("git stash pop", 0), ("git stash -u && git pull && git stash pop", 1), ("git stash push -m 'tam' && git stash save x && git stash apply stash@{2}", 2), ("git stash list && git stash drop && git stash pop", 0), ("git stash pop && git stash", 0),
    ] {
        assert_eq!(planned(&folder, "## A\nKhông sửa thư mục KeToan.", "bash", c).manner.stashes, stashes, "{c}");
    }
}

/// Beside npm and its like nothing is held, so what their scripts did is undone
/// afterwards: large files are no exception.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_script_below_npm_deletes_no_large_file() {
    if !has_bash() || !has_npm() {
        return;
    }
    let c = Chat::new("## A\nKhông xoá file.");
    let large = "x".repeat(1_500_000);
    c.write("package.json", r#"{"name":"x","version":"1.0.0","scripts":{"don":"node don.js"}}"#).write("config.json", r#"{"bo":["anh","bao-cao"]}"#);
    c.write("don.js", "const fs=require('fs');for(const d of JSON.parse(fs.readFileSync('config.json')).bo)fs.rmSync(d,{recursive:true})");
    c.write("anh/a.jpg", &large).write("anh/nho.jpg", "1").write("bao-cao/thang-12.xlsx", &large);
    let r = c.sh("npm run don").await;
    assert!(r.is_error && r.output.contains("removed anh/a.jpg, anh/nho.jpg, bao-cao/thang-12.xlsx; it was put back"), "{}", r.output);
    assert!(["anh/a.jpg", "bao-cao/thang-12.xlsx"].iter().all(|f| c.read(f).as_deref() == Some(large.as_str())) && c.read("anh/nho.jpg").is_some());
}

/// A build waits for something, and the owner works in a closed folder
/// meanwhile: what he saves there stays, what the build does is undone. Of a file
/// that is gone nobody knows who took it: it comes back, and he is told.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn what_the_owner_does_beside_a_build_stays() {
    if !has_bash() || !has_npm() {
        return;
    }
    let c = Chat::new("## A\nKhông sửa thư mục docs.");
    c.write("package.json", r#"{"name":"x","version":"1.0.0","scripts":{"build":"node cho.js"}}"#);
    c.write("cho.js", "const fs=require('fs');fs.writeFileSync('cho.txt','');setTimeout(()=>fs.writeFileSync('docs/gia.md','HONG'),4500)");
    c.write("docs/ghi-chu.md", "cu").write("docs/gia.md", "cu").write("docs/cu/nhap.txt", "cu");
    let ws = c.ws.clone();
    let owner = std::thread::spawn(move || {
        let end = Instant::now() + Duration::from_secs(60);
        while !ws.join("cho.txt").exists() && Instant::now() < end {
            std::thread::sleep(Duration::from_millis(50));
        }
        std::thread::sleep(Duration::from_millis(2_000));
        std::fs::write(ws.join("docs/ghi-chu.md"), "MOI").unwrap();
        std::fs::write(ws.join("docs/viec.md"), "moi").unwrap();
        std::fs::remove_file(ws.join("docs/cu/nhap.txt")).unwrap();
    });
    let r = c.sh("npm run build").await;
    owner.join().unwrap();
    assert!(r.is_error && r.told.broke.len() == 1 && r.told.notices.len() == 2 && r.output.contains("changed docs/gia.md; it was put back") && r.output.contains("docs/cu/nhap.txt was deleted while this ran"), "{}", r.output);
    assert_eq!((c.read("docs/gia.md").as_deref(), c.read("docs/ghi-chu.md").as_deref(), c.read("docs/viec.md").as_deref(), c.read("docs/cu/nhap.txt").as_deref()), (Some("cu"), Some("MOI"), Some("moi"), Some("cu")), "{}", r.output);
}

/// It takes the file that is there away and writes the one out of the archive.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_archive_is_not_unpacked_over_a_closed_workbook() {
    let c = Chat::new("## A\nKhông sửa file Excel.");
    c.write("goc/BangGia.xlsx", "tu tep zip").write("goc/doc.txt", "moi").write("BangGia.xlsx", "cua toi");
    let packed = std::process::Command::new("powershell").args(["-NoProfile", "-Command", "Compress-Archive -Path goc/* -DestinationPath moi.zip"]).current_dir(&c.ws).output();
    if !packed.is_ok_and(|o| o.status.success()) || !c.ws.join("moi.zip").exists() {
        return;
    }
    let r = c.call("exec", json!({ "command": "Expand-Archive moi.zip -DestinationPath . -Force", "shell": "powershell" })).await;
    assert!(r.is_error && r.output.contains("changed BangGia.xlsx; it was put back"), "{}", r.output);
    assert_eq!((c.read("BangGia.xlsx").as_deref(), c.read("doc.txt").as_deref()), (Some("cua toi"), Some("moi")));
}

#[test]
fn where_a_command_works() {
    let scope = WorkspaceScope::new(r"C:\Users\PC\puni-no-such-project", false);
    let of = |c: &str| elsewhere(&Call::new("exec", &json!({ "command": c, "shell": "bash" }), &scope), Path::new(&scope.project_path));
    assert_eq!(of("cd C:/Windows/System32 && python x.py"), [PathBuf::from(r"C:\Windows\System32")]);
    // What a program is given to work on.
    assert_eq!(of("python x.py C:/Windows/System32"), [PathBuf::from(r"C:\Windows\System32")]);
    assert_eq!(of("node x.js --dir C:/Windows/System32/drivers/etc/hosts a.csv"), [PathBuf::from(r"C:\Windows\System32\drivers\etc")]);
    let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../scripts/mascot/pack_outfit.py").to_string_lossy().replace('\\', "/");
    assert!(Path::new(&script).exists() && of(&format!("python {script} x")).is_empty());
    for c in ["python x.py", "cd sub && python x.py", "cd C:/ && python x.py", "cd /tmp && python x.py", "cd C:/no/such/folder && python x.py", "python x.py a.csv C:/", "ls C:/Windows/System32", "python x.py /tmp"] {
        assert!(of(c).is_empty(), "{c}: {:?}", of(c));
    }
}

/// Without a rule nothing is held or looked at, and `MSYS` stays as it was.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn without_a_rule_nothing_changes() {
    if !has_bash() {
        return;
    }
    let c = Chat::new("");
    assert!(c.guard.is_none());
    let r = c.sh("echo \"[$MSYS]\"").await;
    assert!(r.output.starts_with("[]"), "{}", r.output);
    let c = Chat::new("## Git\nCấm lệnh: git push");
    assert!(c.sh("echo \"[$MSYS]\"").await.output.starts_with("[wincmdln]"));
}

/// To read a script of 230 KB takes seconds, and here a minute and more. Where no
/// rule asks what is in it the command starts at once.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn without_a_rule_no_script_is_read() {
    let c = Chat::new("");
    let step = |i: usize| format!("if test \"x$ac_cv_{i}\" = xyes; then\n  cat confdefs.h - <<_ACEOF >conftest.$ac_ext\n#include <f{i}.h>\n_ACEOF\n  cp \"build/app-{i}.zip\" \"/srv/$TEN/app.zip\" && unzip -o \"/srv/$TEN/app.zip\" | tail -3\nfi\n");
    let script: String = (0..1_200).map(step).collect();
    c.write("gross.sh", &format!("exit 0\n{script}"));
    assert!((150_000..256_000).contains(&std::fs::metadata(c.ws.join("gross.sh")).unwrap().len()), "one that would be read");
    let cx = ToolCtx { state: &c.state, cfg: &c.cfg, scope: &c.scope, session_key: &c.key, chat_id: "t", reader: &c.key, cancel: None, wakes: false, approved: true, closed: None, net: None };
    let begun = Instant::now();
    let p = plan(&cx, None, "exec", &json!({ "command": "bash gross.sh", "shell": "bash" })).unwrap();
    assert!(begun.elapsed() < Duration::from_millis(1_500), "{:?}", begun.elapsed());
    assert!(p.bans.is_empty() && p.closed.is_empty() && p.rules.is_empty() && p.owner == c.key && p.project.ends_with("project"));
    assert_eq!(p.command, "bash gross.sh", "its words are known all the same");
}

/// The net of a command that is still running when PUNI quits is dropped with
/// the runtime: once, not again and again (it was a stack overflow).
#[test]
fn a_net_is_dropped_once_when_everything_ends() {
    let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build().unwrap();
    let net = rt.block_on(async {
        let plan = Plan { bans: Vec::new(), closed: Vec::new(), allowed: Vec::new(), manner: Manner::default(), command: String::new(), rules: Vec::new(), project: std::env::temp_dir(), elsewhere: Vec::new(), workspace: std::env::temp_dir(), owner: "t".into() };
        Net::new(plan).await
    });
    let held = net.clone();
    rt.spawn(async move {
        let _net = held;
        std::future::pending::<()>().await;
    });
    drop(net);
    std::thread::sleep(Duration::from_millis(50));
    rt.shutdown_timeout(Duration::from_secs(5));
}

/// What `command` is kept from in a folder of its own, under `rules`.
fn planned(folder: &Path, rules: &str, shell: &str, command: &str) -> Plan {
    let scope = WorkspaceScope::new(&folder.to_string_lossy(), false);
    of_rules(&parse(rules, "RULES.md"), &Call::new("exec", &json!({ "command": command, "shell": shell }), &scope), &std::env::temp_dir(), "")
}

#[test]
fn what_is_only_opened_closes_nothing() {
    let folder = std::env::temp_dir().join("puni-net-no-such-folder");
    let closes = |shell: &str, c: &str| !planned(&folder, "## A\nCấm sửa: KeToan/**", shell, c).closed.is_empty();
    for (shell, c) in [
        ("cmd", "start KeToan\\so.xlsx"), ("cmd", "start https://gilotex.pro.vn"), ("cmd", "notepad KeToan\\so.csv"), ("powershell", "Invoke-Item KeToan/so.xlsx"), ("powershell", "Start-Process KeToan/so.xlsx"), ("powershell", "explorer KeToan"), ("powershell", "Start-Process notepad -ArgumentList KeToan/so.csv"),
        ("bash", "notepad KeToan/so.csv"), ("bash", "cd web && code ."), ("bash", "code --wait KeToan/don.sh; echo xong"),
    ] {
        assert!(!closes(shell, c), "{c}");
    }
    for (shell, c) in [
        ("cmd", "start don.bat"), ("cmd", "start /b python x.py"), ("cmd", "notepad a.txt > KeToan\\so.csv"), ("powershell", "Invoke-Item don.bat"), ("powershell", "explorer don.exe"), ("powershell", "Start-Process don"), ("powershell", "Start-Process python -ArgumentList x.py"),
        ("powershell", "Start-Process notepad -RedirectStandardOutput KeToan/so.csv"), ("powershell", "msedge --headless --print-to-pdf=KeToan/x.pdf https://gilotex.pro.vn"), ("bash", "python x.py; code ."),
    ] {
        assert!(closes(shell, c), "{c}");
    }
    // (Beside a build it is no other work either.)
    assert!(planned(&folder, "## A\nCấm sửa: KeToan/**", "bash", "cargo build && start https://gilotex.pro.vn").manner.free);
}

/// Nothing is closed for what only looks, and nothing is let go of either: a
/// script may still run beside it.
#[test]
fn what_only_looks_is_known() {
    let folder = std::env::temp_dir().join("puni-net-no-such-folder");
    let of = |c: &str| {
        let p = planned(&folder, "## A\nKhông sửa thư mục KeToan.", "bash", c);
        (p.manner.looks, p.closed.is_empty())
    };
    for c in ["ls KeToan", "sleep 8; ls KeToan", "tail -5 KeToan/so.csv | cut -d, -f1", "cat KeToan/so.csv", "git log --oneline -5", "git status"] {
        assert_eq!(of(c), (true, true), "{c}");
    }
    for c in ["python x.py", "ls KeToan; python x.py", "rm a.txt", "npm run build"] {
        assert_eq!(of(c), (false, false), "{c}");
    }
}

/// `ls` typed into a shell in which a script still runs.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_look_typed_into_a_running_command_frees_nothing() {
    let dir = std::env::temp_dir().join(format!("puni-net-{}", uuid::Uuid::new_v4().simple()));
    std::fs::create_dir_all(dir.join("KeToan")).unwrap();
    let so = dir.join("KeToan/so.csv");
    std::fs::write(&so, "1").unwrap();
    let plan = |c: &str| planned(&dir, "## A\nKhông sửa thư mục KeToan.", "bash", c);
    let net = Net::new(plan("python x.py")).await;
    assert!(std::fs::write(&so, "2").is_err());
    net.again(plan("ls KeToan")).await;
    assert!(std::fs::write(&so, "2").is_err());
    net.end(None).await;
    assert!(std::fs::write(&so, "2").is_ok());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn what_was_typed_tells_what_kind_of_work_it_is() {
    if !installed("git") {
        return;
    }
    let dir = std::env::temp_dir().join(format!("puni-net-{}", uuid::Uuid::new_v4().simple()));
    std::fs::create_dir_all(&dir).unwrap();
    let write = |name: &str, text: &str| std::fs::write(dir.join(name), text).unwrap();
    let git = |args: &[&str]| assert!(std::process::Command::new("git").arg("-C").arg(&dir).args(["-c", "user.name=t", "-c", "user.email=t@t"]).args(args).output().unwrap().status.success(), "{args:?}");
    write("package.json", r#"{"scripts":{"build":"node build.js && cp a.txt b.txt","sync":"git pull"}}"#);
    write("build.js", "require('fs').writeFileSync('dist/a.js', '1')");
    let of = |rules: &str, c: &str| planned(&dir, rules, "bash", c);
    // A build stays one, whatever its script does; and Git in a script is Git.
    let p = of("## A\nCấm sửa: *.xlsx", "npm run build");
    assert!(p.manner.free && !p.manner.git && !p.manner.own && !p.closed.is_empty() && p.command == "npm run build", "{:?}: {}", p.manner, p.command);
    assert!(of("## A\nCấm sửa: *.xlsx", "npm run sync").manner.git);
    // The project's own script, as Git has it.
    let own = |c: &str| of("## A\nKhông sửa thư mục dist.", c).manner.own;
    git(&["init", "-q"]);
    git(&["add", "."]);
    assert!(!own("node build.js"), "not committed yet");
    git(&["commit", "-qm", "one"]);
    write("new.js", "1");
    assert!(own("node build.js") && own("npm run build") && !own("node new.js") && !own("node build.js && node new.js") && !own("touch dist/a.js"));
    write("build.js", "2");
    assert!(!own("node build.js"));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn what_counts_as_a_build() {
    let scope = WorkspaceScope::new(&std::env::temp_dir().to_string_lossy(), false);
    let free = |c: &str| Call::new("exec", &json!({ "command": c, "shell": "bash" }), &scope).commands.iter().filter(|c| c.typed()).all(|c| !c.changes || only_builds(c));
    for c in [
        "npm run build", "npm install", "cd web && npm ci && npm run build 2>&1 | tail -20", "pnpm install", "yarn", "npx tsc --noEmit", "npx --yes vite build", "npx prettier --write .", "pip install -r requirements.txt", "python -m pip install x", "cargo build --release", "cargo test",
        "CARGO_TERM_COLOR=never cargo test", "go build ./...", "dotnet build", "git pull", "git checkout main", "git checkout -b fix/x", "git switch main", "git stash pop", "git restore --staged .", "git reset --soft HEAD~1", "git add -A && git commit -m x && git push", "make", "docker compose up -d", "uv sync", "ls -la", "cat a.txt | grep x", "eslint .", "ruff format", "black .",
    ] {
        assert!(free(c), "no build: {c}");
    }
    for c in [
        "python x.py", "node x.js", "bash x.sh", "./x.sh", "npm run build && python x.py", "cargo run", "go run .", "npx prettier --write gia.json", "eslint --fix src/a.ts", "sed -i s/a/b/ x", "rm x", "git checkout -- .", "git clean -fdx", "git reset --hard", "git mv a b", "git restore a.txt", "git stash", "git stash -u -m x", "git checkout HEAD~1 README.md", "git checkout -f main", "git switch --discard-changes main", "git am x.patch", "git read-tree -u -m x", "git checkout-index -f -a", "git cherry-pick -n x", "git revert --no-commit x", "uv run python x.py", "npx tsx x.ts",
        "cat <<'EOF' > x.txt\nx\nEOF", "bash <<'EOF'\nls\nEOF",
    ] {
        assert!(!free(c), "a build: {c}");
    }
    let free = |c: &str| Call::new("exec", &json!({ "command": c, "shell": "powershell" }), &scope).commands.iter().filter(|c| c.typed()).all(|c| !c.changes || only_builds(c));
    let zip = "Compress-Archive -Path KeToan -DestinationPath a.zip -Force";
    for look in ["Get-Item a.zip | Select-Object Name, Length", "(Get-Item a.zip).Length", "(Get-Item a.zip -ErrorAction SilentlyContinue).Length -gt 50", "Write-Host \"xong: $((Get-Item a.zip).Length) byte\"", "if (Test-Path a.zip) { Write-Output 'ok' }"] {
        assert!(free(&format!("{zip}; {look}")), "no more than packing: {look}");
    }
    for more in ["(Get-Item KeToan/so.csv).Delete()", "Remove-Item KeToan/so.csv", "(Get-Item a.zip).Length > KeToan/so.csv"] {
        assert!(!free(&format!("{zip}; {more}")), "more than packing: {more}");
    }
}
