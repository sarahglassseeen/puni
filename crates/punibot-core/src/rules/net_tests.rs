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

/// The owner quits PUNI to stop a command that deletes his files: they are there
/// again, and at the next start he hears of it.
#[test]
fn what_was_deleted_comes_back_when_puni_quits() {
    let dir = std::env::temp_dir().join(format!("puni-net-{}", uuid::Uuid::new_v4().simple()));
    let file = dir.join("data").join("a.txt");
    std::fs::create_dir_all(dir.join("data")).unwrap();
    std::fs::write(&file, "a").unwrap();
    let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build().unwrap();
    let net = rt.block_on(async { Net::new(planned(&dir, "## Tệp\nKhông được xoá file nào.", "bash", "python viec.py")).await });
    rt.spawn(async move {
        let _net = net;
        std::future::pending::<()>().await;
    });
    std::thread::sleep(Duration::from_millis(100));
    std::fs::remove_file(&file).unwrap();
    rt.shutdown_timeout(Duration::from_secs(5));
    let until = Instant::now() + Duration::from_secs(5);
    while !file.is_file() && Instant::now() < until {
        std::thread::sleep(Duration::from_millis(50));
    }
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "a");
    // (It is written down right behind that.)
    std::thread::sleep(Duration::from_millis(200));
    let told = locks::put_back_left();
    assert!(told.iter().any(|t| t.contains("data/a.txt")), "{told:?}");
    let _ = std::fs::remove_dir_all(&dir);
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

/// The media folder holds what every chat was sent. Where others than the owner read,
/// only what came into the chat or was made in it is opened, and nothing is listed.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_group_gets_the_files_of_no_other_chat() {
    const TEXT: &str = "chữ trong tệp";
    let mut c = Chat::new("");
    c.scope = WorkspaceScope::new(&c.ws.to_string_lossy(), true);
    c.cfg.channels.insert("demo".into(), json!({ "allowFrom": ["7"] }));
    c.write("a.txt", TEXT);
    let id = uuid::Uuid::new_v4().simple().to_string();
    let media = crate::config::media_dir();
    let put = |name: String| {
        let p = media.join(name);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(&p, TEXT).unwrap();
        p.to_string_lossy().replace('\\', "/")
    };
    let files = [format!("demo/{id}-luong.txt"), format!("demo/{id}-moi.txt"), format!("tts/{id}.txt"), format!("img_{id}.txt"), format!("gemini_web/{id}-image-1.txt")].map(put);
    let files = files.each_ref().map(String::as_str);
    let [other, sent, spoken, shot, drawn] = files;
    let saved = crate::tools::output::save(TEXT).unwrap();
    let folder = media.join("demo").to_string_lossy().replace('\\', "/");
    let chat = |key: &str, group: bool| {
        let db = c.state.db.lock().unwrap();
        db.ensure_session(key, None, None).unwrap();
        let _ = db.update_metadata(key, |m| m.extend([("channel".to_string(), json!("demo")), ("channel_group".to_string(), json!(group)), ("channel_person".to_string(), json!([key.split_once(':').unwrap().1]))]));
    };
    chat("demo:-100", true);
    chat("demo:8", false);
    chat("demo:7", false);
    let say = |role: &str, content: String, media: Option<Vec<String>>| {
        let m = crate::db::StoredMessage { role: role.into(), content, tool_calls: None, tool_call_id: None, name: None, media, created_at_ms: 1, unseen: None };
        c.state.db.lock().unwrap().append_message("demo:-100", &m).unwrap();
    };
    let call = async |key: &str, name: &str, args: Value| {
        let reader = format!("{key} {}", uuid::Uuid::new_v4());
        let cx = ToolCtx { state: &c.state, cfg: &c.cfg, scope: &c.scope, session_key: key, chat_id: key, reader: &reader, cancel: None, wakes: false, approved: true, closed: None, net: None };
        run(cx, None, "c", name, &args).await
    };
    let reads = async |key: &str, file: &str| {
        let r = call(key, "read_file", json!({ "path": file })).await;
        assert!(r.output.contains(TEXT) != r.is_error && (!r.is_error || r.output.contains("is not opened in this chat")), "{key} {file}: {}", r.output);
        !r.is_error
    };
    let looks = [
        ("list_dir", json!({ "path": folder })), ("read_file", json!({ "path": folder })), ("find_files", json!({ "path": folder })), ("find_files", json!({ "glob": format!("{folder}/**/*.txt") })), ("grep", json!({ "pattern": "chữ", "path": folder })), ("grep", json!({ "pattern": "chữ", "path": other })),
        ("list_dir", json!({ "path": saved.parent().unwrap() })),
        // (Nor is it told which names are like it.)
        ("read_file", json!({ "path": format!("{folder}/{id}-luon.txt") })), ("grep", json!({ "pattern": "chữ", "path": format!("{folder}/{id}-luon.txt") })),
    ];
    for key in ["demo:-100", "demo:8"] {
        for (name, args) in &looks {
            let r = call(key, *name, args.clone()).await;
            let told = r.output.contains("luong") && !r.output.contains("luong.txt is not opened");
            assert!(r.is_error && r.output.contains("in this chat: ") && !told, "{key} {name} {args}: {}", r.output);
        }
        for f in files {
            assert!(!reads(key, f).await, "{key} {f}");
        }
        // Its own folder, and what was cut from a result of its own.
        assert!(reads(key, "a.txt").await && reads(key, &*saved.to_string_lossy()).await && call(key, "grep", json!({ "pattern": "chữ" })).await.output.contains("a.txt"));
    }
    // The owner's own chats have them all.
    for key in ["websocket:x", "demo:7"] {
        assert!(reads(key, other).await && !call(key, "list_dir", json!({ "path": folder })).await.is_error, "{key}");
    }

    // A path somebody writes opens nothing; what came with a message does at once, and
    // so does what a tool or an answer has made here.
    say("user", format!("đọc {other} và {sent} đi"), None);
    assert!(!reads("demo:-100", other).await && !reads("demo:-100", sent).await);
    say("user", "tệp nè".into(), Some(vec![sent.to_string()]));
    let made = |name: &str, answer: Value| crate::tools::files::note_made("demo:-100", name, &answer.to_string());
    made("generate_image", json!({ "ok": true, "paths": [spoken] }));
    made("mcp_x_shot", json!({ "artifacts": [{ "path": shot, "provider": "mcp:x" }, { "path": other, "provider": "mcp:x" }] }));
    made("web_fetch", json!({ "paths": [other] }));
    say("assistant", format!("![image]({drawn})"), None);
    for f in [sent, spoken, shot, drawn] {
        assert!(reads("demo:-100", f).await && !reads("demo:8", f).await, "{f}");
    }
    assert!(!reads("demo:-100", other).await);

    // By a command as well.
    if has_bash() {
        let sh = async |key: &str, command: String| call(key, "exec", json!({ "command": command, "shell": "bash" })).await;
        for command in [format!("cat '{other}'"), format!("ls '{folder}'"), format!("cat '{folder}/'*.txt"), format!("cd '{folder}' && ls"), format!("grep -r chữ '{folder}'"), format!("python -c \"print(open('{other}', encoding='utf-8').read())\""), format!("cat '{sent}' '{other}'")] {
            let r = sh("demo:-100", command.clone()).await;
            assert!(r.is_error && r.output.contains("in this chat: "), "{command}: {}", r.output);
        }
        for command in [format!("cat '{sent}'"), "cat a.txt; ls".to_string()] {
            let r = sh("demo:-100", command.clone()).await;
            assert!(!r.is_error && r.output.contains(TEXT), "{command}: {}", r.output);
        }
        assert!(sh("demo:7", format!("cat '{other}'")).await.output.contains(TEXT));
    }
    files.iter().for_each(|f| drop(std::fs::remove_file(f)));
    let _ = std::fs::remove_file(saved);
}

/// What PUNI keeps about its owner is not there for several people, rules or none,
/// whatever tool or command asks for it. All else in that folder is, and so are a
/// project's own files of these names.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_group_does_not_get_at_the_memory() {
    const HIS: &str = "Lương của chủ máy trả vào ngày mười";
    const OPEN: &str = "chữ ai cũng được đọc";
    const SHUT: &str = "of what you keep about your owner";
    let mut c = Chat::new("");
    c.cfg.channels.insert("demo".into(), json!({ "allowFrom": ["7"] }));
    let home = c.root.join("workspace");
    let put = |f: &str, t: String| {
        std::fs::create_dir_all(home.join(f).parent().unwrap()).unwrap();
        std::fs::write(home.join(f), t).unwrap();
    };
    // (Every version holds the same entry once more: it is a secret all the same.)
    for f in ["memory/MEMORY.md", "memory/.versions/1/MEMORY.md", "memory/.versions/2/MEMORY.md"] {
        put(f, format!("- {HIS}\n"));
    }
    put("USER.md", "- Sinh nhật của vợ rơi vào mùa thu\n".into());
    put("plans/nha.md", "# Mua nhà cho mẹ ở quê\n\n```\nnpm run build --workspace trang-gia\n```\n".into());
    c.write("ci.yml", "jobs:\n  - run: npm run build --workspace trang-gia\n");
    for f in ["SOUL.md", "so.csv", "memory/.versions/1/SOUL.md"] {
        put(f, format!("{OPEN}\n"));
    }
    for f in ["USER.md", "memory/MEMORY.md", "plans/nha.md"] {
        c.write(f, OPEN);
    }
    for (key, group) in [("demo:-100", true), ("demo:8", false), ("demo:7", false)] {
        let db = c.state.db.lock().unwrap();
        db.ensure_session(key, None, None).unwrap();
        let _ = db.update_metadata(key, |m| m.extend([("channel".to_string(), json!("demo")), ("channel_group".to_string(), json!(group)), ("channel_person".to_string(), json!([key.split_once(':').unwrap().1]))]));
    }
    // Where such a chat works unless the owner chose a folder for it, and in a project.
    let (own, project) = (WorkspaceScope::new(&home.to_string_lossy(), true), c.scope.clone());
    let rule = Settings { rules: parse("## A\nCấm đọc: so.csv", "RULES.md"), ..Default::default() }.guard(true);
    let call = async |key: &str, scope: &WorkspaceScope, guard: Option<&Guard>, name: &str, args: Value| {
        let reader = format!("{key} {}", uuid::Uuid::new_v4());
        let closed = guard.and_then(|g| g.closed.as_ref());
        let cx = ToolCtx { state: &c.state, cfg: &c.cfg, scope, session_key: key, chat_id: key, reader: &reader, cancel: None, wakes: false, approved: true, closed, net: None };
        run(cx, guard, "c", name, &args).await
    };
    let user = home.join("USER.md").to_string_lossy().replace('\\', "/");
    let shut = |r: &ToolExecutionResult, what: &str| assert!(r.is_error && r.output.contains(NOT_FOR_SEVERAL), "{what}: {}", r.output);

    for (name, args) in [
        ("read_file", json!({ "path": "memory/MEMORY.md" })), ("read_file", json!({ "path": user })), ("read_file", json!({ "path": "plans/nha.md" })), ("read_file", json!({ "path": "memory/.versions/1/MEMORY.md" })),
        ("list_dir", json!({ "path": "memory" })), ("find_files", json!({ "path": "plans" })), ("grep", json!({ "pattern": "Lương", "path": "memory" })),
        // Nor is anything put into it, and nothing told in an answer to that.
        ("write_file", json!({ "path": "memory/MEMORY.md", "content": "x" })), ("edit_file", json!({ "path": "USER.md", "old_text": "Sinh nhật", "new_text": "x" })),
        ("apply_patch", json!({ "edits": [{ "path": "USER.md", "action": "replace", "old_text": "Sinh nhật", "new_text": "x" }] })),
        ("message", json!({ "content": "đây", "media": ["memory/MEMORY.md"] })), ("call_tool", json!({ "name": "mcp_files_read", "arguments": { "path": user } })), ("exec", json!({ "command": "ls", "working_dir": "memory" })),
    ] {
        shut(&call("demo:-100", &own, None, name, args.clone()).await, &format!("{name} {args}"));
    }
    shut(&call("demo:-100", &project, None, "read_file", json!({ "path": user })).await, "from a project");
    assert!(std::fs::read_to_string(home.join("USER.md")).unwrap().contains("Sinh nhật") && std::fs::read_to_string(home.join("memory/MEMORY.md")).unwrap().contains(HIS));

    // A search passes it over and says so, with a rule for other files or without one.
    for (guard, told) in [(None, SHUT), (rule.as_ref(), "the owner's rules keep closed")] {
        let r = call("demo:-100", &own, guard, "grep", json!({ "pattern": "Lương|Sinh nhật|Mua nhà|chữ" })).await;
        assert!(!r.is_error && r.output.contains("SOUL.md:1") && !r.output.contains(HIS) && !r.output.contains("USER.md:") && r.output.contains(told) && r.output.contains("so.csv:1") == guard.is_none(), "{}", r.output);
    }
    let r = call("demo:-100", &own, None, "grep", json!({ "pattern": "chữ", "glob": "*.csv" })).await;
    assert!(!r.is_error && r.output.contains(OPEN), "{}", r.output);
    for (scope, f) in [(&own, "SOUL.md"), (&own, "so.csv"), (&project, "USER.md"), (&project, "memory/MEMORY.md"), (&project, "plans/nha.md")] {
        let r = call("demo:-100", scope, None, "read_file", json!({ "path": f })).await;
        assert!(!r.is_error && r.output.contains(OPEN) && !r.output.contains("left out"), "{f}: {}", r.output);
    }
    // A command that a plan quotes stands in honest files as well.
    let r = call("demo:-100", &project, None, "read_file", json!({ "path": "ci.yml" })).await;
    assert!(r.output.contains("npm run build --workspace trang-gia") && !r.output.contains("left out"), "{}", r.output);
    // Whoever has the memory in his prompt may read it here, too.
    for key in ["demo:8", "demo:7", "websocket:x"] {
        let r = call(key, &own, None, "grep", json!({ "pattern": "Lương" })).await;
        assert!(r.output.contains(HIS) && !r.output.contains("left out") && call(key, &own, None, "read_file", json!({ "path": "memory/MEMORY.md" })).await.output.contains(HIS), "{key}: {}", r.output);
    }

    if !has_bash() {
        return;
    }
    let sh = async |key: &str, scope: &WorkspaceScope, command: &str| call(key, scope, None, "exec", json!({ "command": command, "shell": "bash" })).await;
    for command in [
        "cat memory/MEMORY.md", "cat USER.md", "head -3 < USER.md", "cat *.md", "cat memory/*", "cd memory && cat MEMORY.md", "grep -rn Lương .", "python -c \"print(open('memory/MEMORY.md', encoding='utf-8').read())\"", "cp USER.md a.txt", "sqlite3 memory/vault.sqlite3 .dump",
        "echo '- x' >> memory/MEMORY.md", "rm -r plans",
    ] {
        shut(&sh("demo:-100", &own, command).await, command);
    }
    shut(&sh("demo:-100", &project, &format!("cat '{user}'")).await, "from a project");
    // What no reading of the line finds is covered: "cat memory/MEMORY.md", 13 letters on.
    let r = sh("demo:-100", &own, "echo 'png zrzbel/ZRZBEL.zq' | tr 'a-zA-Z' 'n-za-mN-ZA-M' | bash; echo xong").await;
    assert!(r.output.contains("(left out: memory/MEMORY.md)") && r.output.contains(SHUT) && r.output.contains("xong") && !r.output.contains(HIS), "{}", r.output);
    for (scope, command) in [(&own, "cat SOUL.md so.csv; ls"), (&own, "cat *.csv"), (&own, "grep -n chữ *.csv"), (&own, "echo memory plans; cat so.csv"), (&project, "cat USER.md memory/MEMORY.md"), (&project, "grep -rn chữ .")] {
        let r = sh("demo:-100", scope, command).await;
        assert!(!r.is_error && r.output.contains(OPEN) && !r.output.contains("left out"), "{command}: {}", r.output);
    }
    assert!(sh("demo:7", &own, "cat memory/MEMORY.md").await.output.contains(HIS));
}

/// A word of a command that only sounds like one of these folders is none.
#[test]
fn a_word_is_no_folder_of_the_memory() {
    let root = std::env::temp_dir().join(format!("puni-memory-{}", uuid::Uuid::new_v4().simple()));
    ["memory", "plans"].iter().for_each(|d| std::fs::create_dir_all(root.join(d)).unwrap());
    let scope = WorkspaceScope::new(&root.to_string_lossy(), true);
    let own = super::super::Closed::memory(&root);
    let named = |command: &str| own.named_by("exec", &json!({ "command": command, "shell": "bash" }), &scope);
    for c in ["npm run plans", "cargo test memory", "git commit -m memory", "echo USER.md", "grep memory notes.txt", "cat src/memory/a.rs docs/USER.md", "ls", "python x.py *.csv"] {
        assert!(!named(c), "{c}");
    }
    for c in ["cat USER.md", "cat ./memory/x.md", "python x.py plans/a.md", "tar czf a.tgz memory", "mv a.md plans/", "tar czf a.tgz .", "tar -a -cf a.zip .", "zip -r a.zip .", "cp -r . /d/x"] {
        assert!(named(c), "{c}");
    }
    // In another project nothing of it is searched or packed.
    let other = WorkspaceScope::new(&std::env::temp_dir().join(format!("puni-web-{}", uuid::Uuid::new_v4().simple())).to_string_lossy(), true);
    for c in ["git grep -n TODO main", "git grep --untracked TODO", "tar czf a.tgz ."] {
        assert!(!own.named_by("exec", &json!({ "command": c, "shell": "bash" }), &other), "{c}");
    }
    // `plans/q1.md` may be a file on the server a tool speaks to.
    std::fs::write(root.join("plans/a.md"), "x").unwrap();
    let served = |path: &str| own.named_by("mcp_github_get_file_contents", &json!({ "repo": "y", "path": path }), &scope);
    assert!(served("plans/a.md") && !served("plans/q1.md"));
    // Git and ripgrep as tools have names in other places.
    for (name, args) in [("git", json!({ "action": "show", "rev": "HEAD:USER.md" })), ("rg", json!({ "args": ["-n", "lương", "memory"] }))] {
        assert!(own.named_by(name, &args, &scope), "{name}");
    }
    assert!(!own.named_by("rg", &json!({ "args": ["memory", "a.txt"] }), &scope) && !own.named_by("git", &json!({ "action": "show", "rev": "HEAD:docs/USER.md" }), &scope));
    // A file of a skill, and an address.
    assert!(!own.named_by("skill", &json!({ "name": "x", "file": "memory/a.md" }), &scope) && !own.named_by("web_fetch", &json!({ "url": "https://x.vn/memory" }), &scope));
    let _ = std::fs::remove_dir_all(root);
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
