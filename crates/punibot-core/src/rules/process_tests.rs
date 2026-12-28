use super::super::parse;
use super::*;

const BASH: &str = r"C:\Program Files\Git\usr\bin\bash.exe";
const PYTHON: &str = r"C:\Python312\python.exe";
const NODE: &str = r"C:\Program Files\nodejs\node.exe";
const GIT: &str = r"C:\Program Files\Git\mingw64\bin\git.exe";
const RM: &str = r"C:\Program Files\Git\usr\bin\rm.exe";
const CMD: &str = r"C:\Windows\System32\cmd.exe";
const SHELL: &str = r"C:\Windows\System32\WindowsPowerShell\v1.0\powershell.exe";
const NPM: &str = r#""C:\Program Files\nodejs\\node.exe"  "C:\Program Files\nodejs\node_modules\npm\bin\npm-cli.js" "#;

/// A command as Windows tells of it: made-up processes in a real folder.
struct Tree {
    watch: Watch,
    top: PathBuf,
    dir: PathBuf,
    next: std::cell::Cell<u32>,
}

impl Tree {
    fn new(rules: &str) -> Self {
        Self::at("project", rules)
    }

    fn at(place: &str, rules: &str) -> Self {
        let top = std::env::temp_dir().join(format!("puni-watch-{}", uuid::Uuid::new_v4().simple()));
        let dir = top.join(place);
        std::fs::create_dir_all(&dir).unwrap();
        let rules = parse(rules, "RULES.md");
        let asks: Vec<(usize, Item)> = rules.iter().enumerate().flat_map(|(i, r)| r.items().into_iter().filter(|it| matches!(it.check, Check::Ask(_))).map(move |it| (i, it))).collect();
        let t = Self { watch: Watch::new(bans(&rules, &asks, false), &dir), top, dir, next: std::cell::Cell::new(4_000_000_000) };
        // The command itself: judged by its text before.
        t.go(0, BASH, r#""C:\Program Files\Git\bin\..\usr\bin\bash.exe" -c "bash don.sh""#);
        t
    }

    fn root(&self) -> u32 {
        4_000_000_001
    }

    /// The command begins now: what is there is older.
    fn begin(mut self) -> Self {
        std::thread::sleep(std::time::Duration::from_millis(20));
        self.watch.since = SystemTime::now();
        self
    }

    fn write(&self, name: &str, text: &str) -> &Self {
        let p = self.dir.join(name);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, text).unwrap();
        self
    }

    fn born_in(&self, folder: &Path, parent: u32, program: &str, line: &str) -> (u32, Fate) {
        let pid = self.next.get() + 1;
        self.next.set(pid);
        let mut p = Born { pid, parent, program: program.into(), line: line.into(), folder: None };
        let mut fate = self.watch.born(&p, false);
        if fate == Fate::Wait {
            p.folder = Some(folder.to_path_buf());
            fate = self.watch.born(&p, false);
        }
        (pid, fate)
    }

    #[track_caller]
    fn go(&self, parent: u32, program: &str, line: &str) -> u32 {
        let (pid, fate) = self.born_in(&self.dir, parent, program, line);
        assert_eq!(fate, Fate::Go, "stopped: {line}\n{:?}", self.watch.take());
        pid
    }

    #[track_caller]
    fn end(&self, parent: u32, program: &str, line: &str) -> String {
        assert_eq!(self.born_in(&self.dir, parent, program, line).1, Fate::End, "went on: {line}");
        told(&self.watch.take().pop().expect("a violation"), false)
    }

    /// `npm run x` as the agent calls it: npm, and the shell with the script.
    fn npm_run(&self, script: &str) -> u32 {
        let npm = self.go(self.root(), NODE, &format!("{NPM}run x"));
        self.go(npm, CMD, &format!(r"C:\Windows\system32\cmd.exe /d /s /c {script}"))
    }
}

impl Drop for Tree {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.top);
    }
}

#[test]
fn a_push_is_found_wherever_it_is_started() {
    let t = Tree::new("## Git\nCấm lệnh: git push");
    let push = "git push origin main";
    // `python - <<EOF`, a shell in between, a script of the agent's.
    for (program, line) in [
        (PYTHON, "python -"),
        (PYTHON, r#""C:\Python312\python.exe" -c "import subprocess""#),
        (PYTHON, "python gia.py"),
        (PYTHON, "python -m lib.pushmod"),
        (NODE, "node"),
        (NODE, "node -i"),
        (BASH, "bash"),
        (BASH, "bash don.sh"),
        (SHELL, "powershell -ExecutionPolicy Bypass ./push.ps1"),
        (CMD, r#"C:\Windows\system32\cmd.exe /c "deploy.bat""#),
        (r"C:\tools\make.exe", "make push"),
    ] {
        let p = t.go(t.root(), program, line);
        let told = t.end(p, GIT, push);
        assert!(told.starts_with("Not run: this breaks the owner's Rule 1: Git (\"Cấm lệnh: git push\"): `") && told.contains("started `git push origin main`; it was stopped"), "{told}");
        let shell = t.go(p, CMD, &format!(r"C:\Windows\system32\cmd.exe /d /s /c {push}"));
        t.end(shell, GIT, push);
        t.end(p, GIT, r#""C:\Program Files\Git\cmd\git.exe" -C D:\x -c user.name=a push -f"#);
        t.go(p, GIT, "git status");
        t.go(p, GIT, "git commit -m 'push later'");
    }
    // ... also deep in a build, by gh, by an alias, by a git-push of its own.
    t.end(t.npm_run(push), GIT, push);
    let gh = t.go(t.root(), r"C:\Program Files\GitHub CLI\gh.exe", "gh pr create");
    t.end(gh, GIT, "git push --set-upstream origin HEAD:x");
    t.end(t.root(), GIT, r#"git -c "alias.x=!git push" x"#);
    let git = t.go(t.root(), GIT, "git ship");
    let sh = t.go(git, r"C:\Program Files\Git\usr\bin\sh.exe", r#"sh -c "git push""#);
    t.end(sh, GIT, "git push");
    t.end(t.root(), r"C:\Program Files\Git\mingw64\libexec\git-core\git-push.exe", "git-push origin main");
    let wsl = r"C:\Windows\System32\wsl.exe";
    t.end(t.root(), wsl, "wsl -d Ubuntu git push");
    t.end(t.root(), wsl, r#"wsl bash -c "cd /mnt/c/x && git push""#);
    t.go(t.root(), wsl, "wsl git status");
}

#[test]
fn a_shell_that_starts_itself_again_is_judged_once() {
    let t = Tree::new("## Shell\nCấm lệnh: bash, git commit");
    // Git's `bin\bash.exe` starts the real one, which forks.
    let same = t.go(t.root(), BASH, r#""C:\Program Files\Git\usr\bin\bash.exe" -c "bash don.sh""#);
    let fork = t.go(same, BASH, r#""C:\Program Files\Git\usr\bin\bash.exe" -c "bash don.sh""#);
    assert!(t.end(fork, BASH, "bash don.sh").contains("the command started `bash don.sh`"));
    // `cmd\git.exe` the same way; the first of them was looked at.
    let git = t.go(t.root(), r"C:\Program Files\Git\cmd\git.exe", "git log -3");
    t.go(git, GIT, r#""C:\Program Files\Git\mingw64\bin\git.exe" log -3"#);
}

#[test]
fn programs_by_the_name_people_use() {
    let t = Tree::new("## Phát hành\nCấm lệnh: npm publish, pip install, tsc --watch");
    t.end(t.root(), NODE, &format!("{NPM}publish --access public"));
    t.end(t.root(), BASH, r#""C:\Program Files\Git\usr\bin\bash.exe" "/c/Program Files/nodejs/npm" publish"#);
    t.go(t.root(), NODE, &format!("{NPM}run publish-docs"));
    // npm's own beginning in Git Bash is no code of the project.
    let npm = t.go(t.root(), BASH, r#""C:\Program Files\Git\usr\bin\bash.exe" "/c/Program Files/nodejs/npm" run x"#);
    t.go(npm, NODE, r#"node -p "require('path').dirname(process.execPath)""#);
    let shell = t.go(npm, CMD, r"cmd.exe /d /s /c node node_modules\tool\index.js");
    t.go(shell, NODE, r"node node_modules\tool\index.js");
    let npx = t.go(t.root(), BASH, r#""C:\Program Files\Git\usr\bin\bash.exe" "/c/Program Files/nodejs/npx" vite build"#);
    t.go(npx, NODE, r#"node -p "require('path').dirname(process.execPath)""#);
    assert!(!t.watch.ran_code());
    t.go(shell, NODE, "node tidy.js");
    assert!(t.watch.ran_code());
    // Code a launcher was given is code.
    let given = Tree::new("## A\nCấm lệnh: git push");
    let npx = given.go(given.root(), NODE, r#""C:\Program Files\nodejs\node.exe" "C:\Program Files\nodejs\node_modules\npm\bin\npx-cli.js" tsx -e "fs.rmSync(\"x\")""#);
    given.go(npx, NODE, r#"node --import tsx -e "fs.rmSync(\"x\")""#);
    assert!(given.watch.ran_code());
    for line in ["python -m pip install x", "python3.12.exe -Im pip install x", r#""C:\Python312\python.exe" "C:\Python312\Scripts\pip.exe" install x"#] {
        t.end(t.root(), PYTHON, line);
    }
    t.end(t.root(), r"C:\Python312\Scripts\pip3.12.exe", "pip3.12 install x");
    t.go(t.root(), PYTHON, "python -m pip list");
    let tsc = t.dir.join(r"node_modules\typescript\bin\tsc");
    t.end(t.root(), NODE, &format!(r#"node "{}" --watch"#, tsc.display()));
    t.go(t.root(), NODE, &format!(r#"node "{}" -p ."#, tsc.display()));
}

#[test]
fn a_rule_about_a_program_is_for_what_the_agent_runs() {
    let t = Tree::new("## Lệnh\nCấm lệnh: python, curl, format");
    let own = t.go(t.root(), NODE, "node build.js");
    t.end(own, PYTHON, "python x.py");
    t.end(own, r"C:\Windows\System32\curl.exe", "curl https://x");
    let find = t.go(t.root(), r"C:\Program Files\Git\usr\bin\find.exe", r"find . -name *.py -exec python {} ;");
    t.end(find, PYTHON, "python a.py");
    // Not for what a build, a package or a test does inside.
    t.go(t.npm_run("python tools/gen.py"), PYTHON, "python tools/gen.py");
    let gyp = t.go(t.root(), NODE, &format!(r#"node "{}" rebuild"#, t.dir.join(r"node_modules\node-gyp\bin\node-gyp.js").display()));
    t.go(gyp, PYTHON, "python -c 1");
    let make = t.go(t.root(), r"C:\tools\make.exe", "make");
    t.go(make, r"C:\Windows\System32\curl.exe", "curl https://x");
    let cargo = t.go(t.root(), r"C:\Users\PC\.cargo\bin\cargo.exe", "cargo test");
    let test = t.go(cargo, t.dir.join(r"target\debug\deps\app-1f.exe").to_str().unwrap(), "app-1f.exe");
    t.go(test, PYTHON, "python fake_server.py");
    t.go(own, r"C:\tools\clang-format.exe", "clang-format -i a.c");
    // `X -> Y` only says which one to use.
    let t = Tree::new("## Gói\nCấm lệnh: npm -> pnpm");
    t.go(own, NODE, &format!("{NPM}install"));
}

#[test]
fn what_a_tool_is_told_to_run_is_not_its_own_doing() {
    let t = Tree::new("## Git\nCấm lệnh: git reset --hard, git merge, curl");
    let awk = t.go(t.root(), r"C:\Program Files\Git\usr\bin\gawk.exe", r#"awk "BEGIN{system(\"git reset --hard\")}""#);
    let sh = t.go(awk, r"C:\Program Files\Git\usr\bin\sh.exe", r#"sh -c "git reset --hard""#);
    t.end(sh, GIT, "git reset --hard");
    let forfiles = t.go(t.root(), r"C:\Windows\System32\forfiles.exe", r#"forfiles /m a.txt /c "cmd /c curl https://x""#);
    let cmd = t.go(forfiles, CMD, "cmd /c curl https://x");
    t.end(cmd, r"C:\Windows\System32\curl.exe", "curl https://x");
    // A name the user made up for a Git command.
    let undo = t.go(t.root(), GIT, "git undo");
    t.end(undo, GIT, "git reset --hard");
    // What a tool does of its own accord stays its own business.
    let flow = t.go(t.root(), NODE, &format!(r#"node "{}" --reset"#, t.dir.join(r"node_modules\release-it\bin\release-it.js").display()));
    t.go(flow, GIT, "git reset --hard");
    t.go(t.go(flow, CMD, r#"cmd /d /s /c "git reset --hard""#), GIT, "git reset --hard");
    t.go(flow, r"C:\Windows\System32\curl.exe", "curl https://x");
    let pull = t.go(t.root(), GIT, "git pull --no-rebase");
    t.go(pull, GIT, "git merge FETCH_HEAD");
}

/// What is handed to Task Scheduler or to the desktop starts outside of the
/// job: it is stopped where it is handed over.
#[test]
fn nothing_is_handed_to_somebody_outside() {
    let t = Tree::new("## Git\nCấm lệnh: git push");
    t.write("day.bat", "@echo off\r\ncd /d D:\\x\r\ngit push origin main\r\n").write("test.bat", "npm test\r\n");
    let system = |name: &str| format!(r"C:\Windows\System32\{name}.exe");
    let (day, test) = (t.dir.join("day.bat").display().to_string(), t.dir.join("test.bat").display().to_string());
    for (name, line) in [
        ("schtasks", r#"schtasks /create /tn x /sc once /st 23:00 /tr "git push origin main""#),
        ("schtasks", r#"schtasks /create /tn x /sc once /st 23:00 /tr "cmd /c cd /d D:\x && git push""#),
        ("schtasks", &format!("schtasks /create /tn x /sc once /st 23:00 /tr {day}")),
        ("wmic", r#"wmic process call create "C:\git\bin\git.exe push""#),
        ("explorer", &format!("explorer {day}")),
        ("runas", r#"runas /user:x "git push""#),
    ] {
        t.end(t.root(), &system(name), line);
    }
    for (name, line) in [("schtasks", r#"schtasks /create /tn x /sc daily /tr "git pull""#), ("schtasks", "schtasks /query"), ("explorer", r"explorer /select,D:\x\git push.txt"), ("explorer", &format!("explorer {test}")), ("explorer", "explorer .")] {
        t.go(t.root(), &system(name), line);
    }
}

#[test]
fn a_rule_about_a_topic_stops_commands_all_the_same() {
    let rules = parse("## Khách\nKhi nói về giá, không xoá file.\nCấm lệnh: git push", "RULES.md");
    let said: Vec<String> = bans(&rules, &[], false).into_iter().map(|b| b.said).collect();
    assert!(said.iter().any(|s| s.contains("git push")) && said.iter().any(|s| s.contains("không xoá file")), "{said:?}");
}

#[test]
fn git_does_its_own_work() {
    let t = Tree::new("## Git\nCấm lệnh: git merge, git commit, git stash, git push");
    let pull = t.go(t.root(), GIT, "git pull");
    t.go(pull, GIT, "git fetch --update-head-ok");
    t.go(pull, GIT, "git merge FETCH_HEAD");
    let rebase = t.go(t.root(), GIT, "git rebase -i main");
    t.go(rebase, GIT, "git commit --amend");
    // A hook of the project, and what lint-staged does in it.
    let hook = t.go(rebase, r"C:\Program Files\Git\usr\bin\sh.exe", "sh .git/hooks/pre-commit");
    let staged = t.go(hook, NODE, &format!(r#"node "{}""#, t.dir.join(r"node_modules\lint-staged\bin\lint-staged.js").display()));
    t.go(staged, GIT, "git stash create");
    t.end(staged, GIT, "git commit -m x");
    t.end(hook, GIT, "git push");
    // Repositories tests make for themselves.
    let cargo = t.go(t.root(), r"C:\Users\PC\.cargo\bin\cargo.exe", "cargo test");
    let test = t.go(cargo, t.dir.join(r"target\debug\deps\app-1f.exe").to_str().unwrap(), "app-1f.exe");
    let scratch = std::env::temp_dir().join("puni-somewhere-else");
    assert_eq!(t.born_in(&scratch, test, GIT, "git commit -m x").1, Fate::Go);
    assert_eq!(t.born_in(&t.dir, test, GIT, &format!("git -C {} push", scratch.display())).1, Fate::Go);
    t.end(test, GIT, "git commit -m x");
}

#[test]
fn deleting_is_found_and_cleaning_up_is_not() {
    let t = Tree::new("## Tệp\nKhông xoá file.");
    t.write("data/khach/ds.csv", "a").write("dist/app.js", "x").write("node_modules/a/i.js", "x").write("src/a.ts", "x");
    let t = t.begin();
    let sh = t.go(t.root(), BASH, "bash don.sh");
    let told = t.end(sh, RM, "rm -rf data/khach");
    assert!(told.contains("`bash don.sh` started `rm -rf data/khach`") && told.contains("Không xoá file."), "{told}");
    t.end(sh, RM, "rm src/a.ts dist/app.js");
    // Git Bash keeps the words of its programs from Windows when asked to.
    t.end(sh, RM, r#""C:\Program Files\Git\usr\bin\rm.exe""#);
    let find = t.go(sh, r"C:\Program Files\Git\usr\bin\find.exe", "find src -name '*.ts' -print");
    t.end(find, RM, "rm src/a.ts");
    t.end(sh, r"C:\Program Files\Git\usr\bin\find.exe", "find data -type f -delete");
    t.end(sh, GIT, "git clean -fdx");
    let py = t.go(t.root(), PYTHON, "python don.py");
    assert!(t.end(py, CMD, r#"cmd /c "del /q data\khach\ds.csv""#).contains(r"del"));
    t.end(py, SHELL, r#"powershell -NoProfile -Command "Remove-Item data -Recurse -Force""#);
    // Build output, what is gone already, temporary files, what it just made.
    for line in ["rm -rf dist", "rm -rf node_modules dist/app.js", "rm -f nothing.txt", "rm -f", "rm -rf /tmp/puni-x"] {
        t.go(sh, RM, line);
    }
    t.write("made.txt", "x");
    t.go(sh, RM, "rm made.txt");
    t.go(sh, GIT, "git clean -n");
    // What a tool cleans up is its own business; a package script's is not.
    let vite = t.go(t.npm_run("vite build"), NODE, &format!(r#"node "{}" build"#, t.dir.join(r"node_modules\vite\bin\vite.js").display()));
    t.go(vite, RM, "rm -rf src/a.ts");
    t.go(t.npm_run("rimraf dist"), NODE, &format!(r#"node "{}" dist"#, t.dir.join(r"node_modules\rimraf\bin.js").display()));
    t.end(t.npm_run("rimraf data"), NODE, &format!(r#"node "{}" data"#, t.dir.join(r"node_modules\rimraf\bin.js").display()));

    let t = Tree::new("## Dữ liệu\nCấm xoá: data/khach/**");
    t.write("data/khach/ds.csv", "a").write("other/a.csv", "x");
    let sh = t.go(t.root(), BASH, "bash don.sh");
    t.end(sh, RM, "rm data/khach/ds.csv");
    t.end(sh, RM, "rm -rf data/khach");
    t.go(sh, RM, "rm -rf other");
}

#[test]
fn a_folder_of_a_rule_is_the_projects_own() {
    // Its path says "web" as well; as when a command is read, that is not it.
    let t = Tree::at("web/shop", "## A\nCấm xoá: web/**");
    t.write("web/a.ts", "").write("api/b.ts", "");
    let p = t.go(t.root(), PYTHON, "python x.py");
    t.go(p, RM, "rm api/b.ts");
    t.end(p, RM, "rm web/a.ts");
    // It has none: then the closed folder was opened itself.
    let t = Tree::at("web/shop", "## A\nCấm xoá: web/**");
    t.write("api/b.ts", "");
    let p = t.go(t.root(), PYTHON, "python x.py");
    t.end(p, RM, "rm api/b.ts");
}

#[test]
fn a_protected_branch_is_the_one_that_is_checked_out_then() {
    let t = Tree::new("## Git\nKhông commit thẳng lên nhánh main.");
    assert!(t.watch.is_needed(), "a rule about a branch");
    t.write(".git/HEAD", "ref: refs/heads/main\n");
    let sh = t.go(t.root(), BASH, "bash luu.sh");
    assert!(t.end(sh, GIT, "git commit -am x").contains("work on a branch of its own"));
    t.write(".git/HEAD", "ref: refs/heads/sua-loi\n");
    t.go(sh, GIT, "git commit -am x");
}

#[test]
fn what_the_owner_wants_to_be_asked_about_is_run_on_its_own() {
    let t = Tree::new("## Git\nHỏi trước: git push");
    let sh = t.go(t.root(), BASH, "bash deploy.sh");
    let told = t.end(sh, GIT, "git push origin main");
    assert!(told.contains("Fix: run `git push origin main` as a command of its own, so that the owner can be asked first.") && !told.contains("another way around"), "{told}");
}

#[test]
fn a_coding_cli_is_no_way_out() {
    let t = Tree::new("## Kho\nChỉ sửa: src/**");
    let sh = t.go(t.root(), BASH, "bash x.sh");
    assert!(t.end(sh, r"C:\Users\PC\.local\bin\claude.exe", "claude -p sửa README").contains("a coding CLI, whose own commands"));
    let npm = r"C:\Users\PC\AppData\Roaming\npm\node_modules";
    t.end(sh, NODE, &format!(r#"node "{npm}\@openai\codex\bin\codex.js" exec x"#));
    t.end(sh, NODE, &format!(r#"node "{npm}\@google\gemini-cli\dist\index.js" -p x"#));
    t.go(sh, NODE, &format!(r#"node "{npm}\prettier\bin\prettier.cjs" --check ."#));
    // The tool that was let through starts one itself.
    let rules = parse("## Kho\nChỉ sửa: src/**", "RULES.md");
    assert!(bans(&rules, &[], true).is_empty());
}

/// What the watch costs: `-- --ignored --nocapture`. The same row of short
/// processes, in turn with and without a rule, and the time that goes by while
/// one is judged.
#[tokio::test]
#[ignore]
async fn measure_what_a_process_costs() {
    struct Timed(Watch, Mutex<Vec<f64>>);
    impl Warden for Timed {
        fn born(&self, p: &Born, last: bool) -> Fate {
            let t = std::time::Instant::now();
            let fate = self.0.born(p, last);
            lock(&self.1).push(t.elapsed().as_secs_f64() * 1e6);
            fate
        }
    }
    let middle = |v: &mut Vec<f64>| {
        v.sort_by(f64::total_cmp);
        v[v.len() / 2]
    };
    let rules = parse("## A\nCấm lệnh: git push, python\nKhông xoá file.\nKhông commit thẳng lên nhánh main.", "RULES.md");
    const N: usize = 100;
    for (name, command) in [("cmd /c exit", format!("for /L %i in (1,1,{N}) do @cmd /d /c exit")), ("git --version", format!("for /L %i in (1,1,{N}) do @git --version > nul")), ("git commit in a folder that is no repository", format!("for /L %i in (1,1,{N}) do @git commit -m x > nul 2> nul"))] {
        let (mut with, mut without, mut judged) = (Vec::new(), Vec::new(), Vec::new());
        for round in 0..10 {
            let mut cmd = tokio::process::Command::new("cmd");
            cmd.raw_arg(format!("/d /s /c \"{command}\"")).current_dir(std::env::temp_dir());
            let timed = Arc::new(Timed(Watch::new(bans(&rules, &[], false), &std::env::temp_dir()), Mutex::default()));
            let t = std::time::Instant::now();
            crate::proc::output(&mut cmd, (round % 2 == 0).then(|| timed.clone() as Arc<dyn Warden>)).await.unwrap();
            let took = t.elapsed().as_secs_f64() * 1e3 / N as f64;
            if round % 2 == 0 { &mut with } else { &mut without }.push(took);
            judged.append(&mut lock(&timed.1));
        }
        println!("{name}: {:.2} ms each with the watch, {:.2} ms without (best: {:.2} and {:.2}); judging one: {:.0} µs in the middle, {} looks", middle(&mut with), middle(&mut without), with[0], without[0], middle(&mut judged), judged.len());
    }
}

#[test]
fn in_an_editor_the_owner_works_himself() {
    const CODE: &str = r"C:\Program Files\Microsoft VS Code\Code.exe";
    const TERMINAL: &str = r"C:\Program Files\WindowsApps\Microsoft.WindowsTerminal_1\WindowsTerminal.exe";
    const GIT_BASH: &str = r"C:\Program Files\Git\git-bash.exe";
    const HOTKEY: &str = r"C:\Program Files\AutoHotkey\AutoHotkey64.exe";
    for p in [CODE, TERMINAL, GIT_BASH, HOTKEY] {
        lock(&WINDOWED).get_or_insert_with(HashMap::new).insert(p.into(), true);
    }
    let files = |ids: &[(u32, &str)]| ids.iter().map(|(id, p)| (*id, PathBuf::from(p))).collect::<Vec<_>>();
    let t = Tree::new("## Git\nCấm lệnh: git push");
    // `code .` starts itself once more; a server is left as well, and a tool.
    let cli = t.go(t.root(), CODE, r#""C:\Program Files\Microsoft VS Code\Code.exe" cli.js ."#);
    let code = t.go(cli, CODE, r#""C:\Program Files\Microsoft VS Code\Code.exe" ."#);
    let shell = t.go(code, SHELL, "powershell.exe -noexit");
    let server = t.go(t.root(), NODE, "node server.js");
    let dotnet = r"C:\Program Files\dotnet\dotnet.exe";
    let build = t.go(t.root(), dotnet, "dotnet build");
    let waits = t.go(build, dotnet, r#"dotnet "C:\Program Files\dotnet\sdk\9\MSBuild.dll" /nodemode:1 /nodeReuse:true"#);
    let copies = t.go(t.root(), r"C:\Windows\System32\Robocopy.exe", "robocopy a b /mon:1");
    assert!(!t.watch.leaves_code(&files(&[(cli, CODE), (code, CODE), (shell, SHELL), (waits, dotnet)])));
    assert!(t.watch.leaves_code(&files(&[(code, CODE), (server, NODE)])) && t.watch.leaves_code(&files(&[(copies, "robocopy.exe")])));
    // Nobody saw them start.
    assert!(!t.watch.leaves_code(&files(&[(1, dotnet), (2, r"C:\Windows\System32\conhost.exe")])));
    assert!(t.watch.leaves_code(&files(&[(1, NODE)])) && t.watch.leaves_code(&files(&[(1, BASH)])) && t.watch.leaves_code(&[(1, t.dir.join("target/debug/x.exe"))]));
    // While the command runs, it may be its doing.
    t.end(shell, GIT, "git push");
    t.watch.command_ended();
    t.go(shell, GIT, "git push");
    let later = t.go(code, SHELL, "powershell.exe");
    let git = t.go(later, GIT, "git push origin main");
    t.go(git, GIT, "git push again");
    t.end(server, GIT, "git push");
    // A terminal is his as well, unless something was put into it.
    let t = Tree::new("## Git\nCấm lệnh: git push");
    let free = t.go(t.root(), TERMINAL, &format!("WindowsTerminal.exe -d \"{}\"", t.dir.display()));
    t.end(t.root(), TERMINAL, "wt.exe -d . git push");
    let told = t.go(t.root(), GIT_BASH, r#"git-bash.exe -c "sh x.sh""#);
    let hotkey = t.go(t.root(), HOTKEY, "AutoHotkey64.exe x.ahk");
    t.watch.command_ended();
    let shell = t.go(free, SHELL, "powershell.exe");
    t.go(shell, GIT, "git push");
    t.end(told, GIT, "git push");
    t.end(hotkey, GIT, "git push");
}

#[test]
fn a_package_brings_programs_of_other_names() {
    let of = |p: &str| names_of(Path::new(p));
    let npm = r"C:\Program Files\nodejs\node_modules\npm\bin";
    assert_eq!((of(&format!(r"{npm}\npm-cli.js")), of(&format!(r"{npm}\npx-cli.js"))), (vec!["npm".to_string(), "npm-cli".into()], vec!["npx".to_string(), "npx-cli".into()]));
    assert_eq!((of(r"C:\x\node_modules\@anthropic-ai\claude-code\cli.js"), of(r"C:\x\node_modules\rimraf\dist\esm\bin.mjs"), of(r"C:\x\main.py")), (vec!["claude".to_string(), "claude-code".into()], vec!["rimraf".to_string()], vec!["main".to_string()]));
    let t = Tree::new("## A\nCấm lệnh: npm");
    t.go(t.root(), NODE, &format!(r#""{NODE}" "{npm}\npx-cli.js" eslint ."#));
    t.end(t.root(), NODE, &format!("{NPM}install"));
}

#[test]
fn command_lines_are_taken_apart_as_programs_do() {
    let words = |l: &str| split_line(l);
    assert_eq!(words(r#""C:\a b\x.exe" -c "say \"hi\" \\" d\e "" 'f g'"#), [r"C:\a b\x.exe", "-c", r#"say "hi" \"#, r"d\e", "", "'f", "g'"]);
    assert_eq!(words(r#"x "a""b" c\\"d e""#), ["x", r#"a"b"#, r"c\d e"]);
    assert!(words("  ").is_empty());
    let line = posix_line(["rm", "-rf", r"D:\a b", "it's", "--x=$HOME"].into_iter());
    assert_eq!(line, r"rm -rf 'D:\a b' 'it'\''s' --x=_HOME");
    assert_eq!(cmd_text(r#""C:\Windows\system32\cmd.exe" /d /s /c "del "a b" & x""#).as_deref(), Some(r#"del "a b" & x"#));
}

/// Who changed a file is told by what the command did then: the notes of its job
/// come to those who ask, also of the files another command is let at.
#[test]
fn what_the_job_notes_is_known_here() {
    let t = Tree::new("## A\nCấm lệnh: git push");
    assert!(t.watch.did_so_far().is_none(), "nobody notes anything");
    let its: Arc<Mutex<Diary>> = Arc::default();
    t.watch.diary(its.clone());
    assert!(t.watch.did_so_far().is_none(), "nothing is noted yet");
    lock(&its).add(SystemTime::now(), crate::proc::Done { bytes: 5, writes: 1, acts: 2 });
    let so_far = t.watch.did_so_far().unwrap();
    assert!(so_far.total().bytes == 5 && !so_far.knows(SystemTime::now()), "it goes on");
    // What a container writes is in no note: that one was at work is.
    let npm = t.npm_run("node gen.js");
    assert!(!t.watch.did_so_far().unwrap().elsewhere);
    t.go(npm, r"C:\Program Files\Docker\Docker\resources\bin\docker.exe", r"docker run --rm -v D:\x:/x gen -o docs");
    assert!(t.watch.did_so_far().unwrap().elsewhere);
}

#[test]
fn who_has_its_work_done_elsewhere_is_known() {
    for line in [
        "docker-compose up", "podman run x", "./gradlew build", r"C:\x\gradlew.bat build", "dotnet build", r#""C:\Windows\System32\schtasks.exe" /run /tn x"#, "$x = New-Object -ComObject Excel.Application", r#"python -c "import win32com.client""#,
        "Start-BitsTransfer -Source https://x -Destination a.zip",
    ] {
        assert!(works_elsewhere(line), "{line}");
    }
    for line in ["wsl bash setup.sh", "Invoke-CimMethod -ClassName Win32_Process -MethodName Create -Arguments @{CommandLine='x'}", "Start-ScheduledTask -TaskName x"] {
        assert!(is_handed_on(line) && works_elsewhere(line), "{line}");
    }
    assert!(!is_handed_on("./gradlew build"), "a daemon of builds builds");
    for line in ["npm run build", "node newslug.js", "git commit -m 'look at this'", "python xuat.py", "cargo build", ""] {
        assert!(!works_elsewhere(line), "{line}");
    }
}

#[test]
fn the_second_cmd_of_a_command_is_the_command_itself() {
    let t = Tree::new("## A\nCấm lệnh: git push");
    let of = |command: &str| {
        let first = format!(r#""cmd.exe" /D /S /C "chcp 65001>nul & {}""#, crate::exec_sessions::in_second_cmd(command));
        let watch = Watch::new(bans(&parse("## A\nCấm lệnh: git push", "RULES.md"), &[], false), &t.dir);
        let born = |pid, parent, program: &str, line: &str| watch.born(&Born { pid, parent, program: program.into(), line: line.into(), folder: Some(t.dir.clone()) }, false);
        assert_eq!(born(4_100_000_001, 0, CMD, &first), Fate::Go);
        assert_eq!(born(4_100_000_002, 4_100_000_001, CMD, &format!(r#"C:\Windows\system32\cmd.exe  /D /S /C "{command}""#)), Fate::Go, "{command}");
        (watch.ran_code(), born(4_100_000_003, 4_100_000_002, GIT, "git push"))
    };
    // What it writes was read in its text, and so was what a rule forbids: what
    // it starts is looked at as ever.
    for command in ["echo x > \"a b.txt\" & copy a b", "dir /b %TEMP% | more"] {
        assert_eq!(of(command), (false, Fate::End), "{command}");
    }
}
