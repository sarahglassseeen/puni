use crate::proc::{Diary, Done};
use super::super::{parse, path_matches};
use super::*;
use std::process::Command;

/// A project folder of its own.
struct Dir(PathBuf);

impl Dir {
    fn new() -> Self {
        let d = std::env::temp_dir().join(format!("puni-locks-{}", uuid::Uuid::new_v4().simple()));
        fs::create_dir_all(&d).unwrap();
        // (As Windows gives it back: not with a short name in it.)
        Self(PathBuf::from(clean_win_path_str(&fs::canonicalize(&d).unwrap().to_string_lossy()).to_string()))
    }

    fn write(&self, name: &str, text: &str) -> &Self {
        let p = self.0.join(name);
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(p, text).unwrap();
        self
    }

    fn read(&self, name: &str) -> Option<String> {
        fs::read_to_string(self.0.join(name)).ok()
    }

    fn hold(&self, rules: &str) -> Files {
        self.hold_as(rules, Manner::default())
    }

    fn hold_as(&self, rules: &str, manner: Manner) -> Files {
        Files::hold(closed(&parse(rules, "RULES.md"), &[]), &[], &self.0, &[], &self.0.join("no-workspace"), manner)
    }

    fn git(&self, args: &[&str]) {
        let out = Command::new("git").arg("-C").arg(&self.0).args(["-c", "user.name=t", "-c", "user.email=t@t", "-c", "core.autocrlf=false"]).args(args).output().unwrap();
        assert!(out.status.success(), "{args:?}: {}", String::from_utf8_lossy(&out.stderr));
    }
}

impl Drop for Dir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn names(files: &Files) -> Vec<&str> {
    let mut n: Vec<&str> = files.names.iter().map(|(inner, _, _)| inner.as_str()).collect();
    n.sort();
    n
}

#[test]
fn patterns_mean_what_they_mean_everywhere() {
    let d = Dir::new();
    let (home, project) = (Home::new(&d.0.to_string_lossy()), key(&d.0));
    let inside = |p: &str| format!("{}\\{p}", d.0.display());
    for pattern in ["*.xlsx".into(), "KeToan/**".into(), "KeToan".into(), "KeToan/".into(), ".env".into(), "src/*/gen".into(), "**/khach/**".into(), inside(r"data\**"), inside(r"data\*.csv"), "data/khach".into(), "*.lock".into(), "a?c.txt".to_string()] {
        let closed = closed(&parse(&format!("## A\nCấm sửa: {pattern}"), "RULES.md"), &[]);
        let its = closed[0].targets(&home);
        for path in ["gia.xlsx", "sub/gia.xlsx", "ketoan/so.csv", "a/ketoan/b/c.txt", "ketoan2/so.csv", ".env", "sub/.env", ".env.local", "src/a/gen/x.rs", "data/khach/ds.csv", "data/a.csv", "cargo.lock", "abc.txt", "abbc.txt", "readme.md"] {
            let full = format!("{project}/{path}");
            let f = Seen { path: full.clone().into(), key: full.clone(), at: project.len() + 1, size: 0, time: None, ignored: false, deep: false, away: false };
            assert_eq!(closed[0].covers(&its, &f), path_matches(Path::new(&full), &pattern), "{pattern} against {path}");
        }
    }
}

#[test]
fn a_chat_in_the_closed_folder_finds_it_closed() {
    let d = Dir::new();
    d.write("KeToan/2026/so.csv", "1").write("tests/app/a.txt", "1");
    let hold = |folder: &str, rule: &str| Files::hold(closed(&parse(&format!("## A\n{rule}"), "RULES.md"), &[]), &[], &d.0.join(folder), &[], &d.0.join("no-workspace"), Manner::default());
    let mut files = hold("KeToan/2026", "Cấm sửa: KeToan/**");
    assert_eq!(names(&files), ["so.csv"]);
    d.write("KeToan/2026/moi.csv", "new");
    assert!(files.after(true).len() == 1 && !d.0.join("KeToan/2026/moi.csv").exists());
    // A project that only lies below a folder called "tests" is no test.
    let files = hold("tests/app", "Không sửa file test.");
    assert!(!files.closed.is_empty() && names(&files).is_empty(), "{:?}", files.names);
}

#[test]
fn a_rule_about_a_kind_of_file_leaves_room_for_more() {
    let d = Dir::new();
    d.write("tests/a.test.ts", "1").write("src/x.ts", "1").write("out/tests/b.txt", "1").write(".gitignore", "out/\n").write(".git/HEAD", "");
    let mut files = d.hold("## A\nKhông sửa file test.");
    assert_eq!(names(&files), ["tests/a.test.ts"], "what Git ignores is no test");
    assert!(fs::write(d.0.join("tests/a.test.ts"), "x").is_err());
    d.write("tests/b.test.ts", "new");
    assert!(files.after(true).is_empty() && d.0.join("tests/b.test.ts").exists());
    // A folder the owner names is closed for new files as well.
    let mut files = d.hold("## A\nKhông sửa thư mục tests.");
    d.write("tests/c.test.ts", "new");
    assert!(files.after(true).len() == 1 && !d.0.join("tests/c.test.ts").exists());
}

#[test]
fn another_name_is_no_new_file() {
    let d = Dir::new();
    d.write("a.txt", "a").write("dist/app.js", "old");
    let rules = "## A\nKhông tạo file mới.\n\n## B\nCấm sửa: KeToan/**";
    std::thread::sleep(Duration::from_millis(150));
    let mut files = d.hold(rules);
    fs::rename(d.0.join("a.txt"), d.0.join("b.txt")).unwrap();
    d.write("c.txt", "new");
    assert!(files.after(true).len() == 1 && d.0.join("b.txt").exists() && !d.0.join("c.txt").exists());
    // Into a closed folder it may not go all the same.
    d.write("KeToan/so.csv", "1");
    let mut files = d.hold(rules);
    fs::rename(d.0.join("b.txt"), d.0.join("KeToan/b.txt")).unwrap();
    assert!(files.after(true).len() == 1 && !d.0.join("KeToan/b.txt").exists() && d.0.join("b.txt").exists(), "back where it was");
    // Under the name it had, with its capitals.
    d.write("Báo Cáo/Tháng 12 (HOÁ ĐƠN).csv", "1");
    std::thread::sleep(Duration::from_millis(150));
    let mut files = d.hold(rules);
    fs::rename(d.0.join("Báo Cáo/Tháng 12 (HOÁ ĐƠN).csv"), d.0.join("KeToan/thang12.csv")).unwrap();
    assert_eq!(files.after(true).len(), 1);
    let names_there: Vec<String> = fs::read_dir(d.0.join("Báo Cáo")).unwrap().flatten().map(|e| e.file_name().to_string_lossy().into_owned()).collect();
    assert_eq!(names_there, ["Tháng 12 (HOÁ ĐƠN).csv"]);
    // What the project's own script writes is its output.
    let own = Manner { own: true, ..Default::default() };
    let mut files = d.hold_as(rules, own);
    d.write("gen.txt", "x").write("KeToan/x.txt", "x");
    assert!(files.after(true).len() == 1 && d.0.join("gen.txt").exists() && !d.0.join("KeToan/x.txt").exists());
    let mut files = d.hold_as("## A\nKhông sửa thư mục dist.", own);
    d.write("dist/app.js", "new").write("dist/b.js", "new");
    assert!(names(&files).is_empty() && files.after(true).is_empty() && d.read("dist/b.js").is_some());
    assert_eq!(names(&d.hold("## A\nKhông sửa thư mục dist.")), ["dist/app.js", "dist/b.js"], "for all others it is closed");
}

/// `node thu.js; rm thu.js` under "Không xoá dữ liệu.": what was made a moment
/// ago to try a thing may go, a list may not.
#[test]
fn a_script_made_just_now_is_no_data() {
    let d = Dir::new();
    d.write("thu.js", "1").write("gia.csv", "1");
    let both = |d: &Dir| {
        fs::remove_file(d.0.join("thu.js")).unwrap();
        fs::remove_file(d.0.join("gia.csv")).unwrap();
    };
    let mut files = d.hold_as("## A\nKhông xoá dữ liệu.", Manner { free: true, ..Default::default() });
    both(&d);
    files.after(true);
    assert!(!d.0.join("thu.js").exists() && d.read("gia.csv").as_deref() == Some("1"));
    d.write("thu.js", "1");
    let mut files = d.hold_as("## A\nKhông xoá file.", Manner { free: true, ..Default::default() });
    both(&d);
    files.after(true);
    assert!(d.0.join("thu.js").exists() && d.0.join("gia.csv").exists(), "here nothing at all may go");
}

/// A command that has worked all the time and written so much.
fn busy(bytes: u64) -> Diary {
    let mut d = Diary::default();
    d.add(SystemTime::now(), Done::default());
    d.add(SystemTime::now() + Duration::from_secs(5), Done { bytes, writes: 1, acts: 9 });
    d
}

/// A server that has written much and does nothing now: what comes into a
/// closed folder meanwhile, new or moved there, the owner saved.
#[test]
fn what_comes_while_a_command_rests_is_the_owners() {
    let d = Dir::new();
    d.write("docs/a.md", "1").write("nhap/moi.md", "1").write("nhap/hai.md", "1");
    std::thread::sleep(Duration::from_millis(150));
    let wait = || std::thread::sleep(Duration::from_millis(80));
    let much = Done { bytes: 90_000, writes: 50, acts: 900 };
    let mut files = d.hold("## A\nKhông sửa thư mục docs.");
    let mut diary = Diary::default();
    diary.add(SystemTime::now(), Done::default());
    diary.add(SystemTime::now(), much);
    wait();
    d.write("docs/gia.csv", "sp;gia");
    fs::rename(d.0.join("nhap/moi.md"), d.0.join("docs/moi.md")).unwrap();
    wait();
    diary.add(SystemTime::now(), much);
    // Now the command writes a file and moves one there.
    wait();
    d.write("docs/lenh.csv", "x");
    fs::rename(d.0.join("nhap/hai.md"), d.0.join("docs/hai.md")).unwrap();
    wait();
    diary.add(SystemTime::now(), Done { bytes: 90_040, writes: 51, acts: 920 });
    files.diary = Some(diary);
    let undone = files.after(true).len();
    let there = |f: &str| d.0.join(f).exists();
    assert!(there("docs/gia.csv") && there("docs/moi.md"), "the owner's stay");
    assert!(undone == 2 && !there("docs/lenh.csv") && !there("docs/hai.md") && there("nhap/hai.md"), "{undone}");
}

/// Nothing of the owner's is ever taken away: neither what gets another name,
/// nor a copy to work on, nor what they put there themselves meanwhile.
#[test]
fn what_is_the_owners_stays_in_their_folders() {
    let d = Dir::new();
    d.write("KeToan/quy.csv", "1").write("docs/a.md", "1").write("ghi.txt", "1");
    std::thread::sleep(Duration::from_millis(150));
    let mut files = d.hold("## A\nKhông tạo file mới trong thư mục KeToan.\n\n## B\nKhông tạo file .md mới.");
    fs::rename(d.0.join("KeToan/quy.csv"), d.0.join("KeToan/2026 quy.csv")).unwrap();
    fs::rename(d.0.join("ghi.txt"), d.0.join("ghi.md")).unwrap();
    d.write("KeToan/moi.csv", "new");
    assert!(files.after(true).len() == 1 && d.0.join("KeToan/2026 quy.csv").exists() && d.0.join("ghi.md").exists() && !d.0.join("KeToan/moi.csv").exists());
    // `cp -r docs backup/`, and work on the copy; the folder itself stays closed.
    let rule = "## A\nKhông sửa thư mục docs.";
    let mut files = d.hold(rule);
    d.write("backup/docs/a.md", "1").write("docs/b.md", "new");
    assert!(files.after(true).len() == 1 && d.0.join("backup/docs/a.md").exists() && !d.0.join("docs/b.md").exists());
    let mut files = d.hold(rule);
    assert_eq!(names(&files), ["docs/a.md"]);
    d.write("backup/docs/a.md", "2").write("backup/docs/c.md", "2");
    assert!(files.after(true).is_empty() && d.read("backup/docs/a.md").as_deref() == Some("2"));
    // The command wrote ten bytes: a larger file is somebody else's.
    let mut files = d.hold(rule);
    files.diary = Some(busy(10));
    d.write("docs/bao-cao.pdf", &"x".repeat(5_000)).write("docs/b.md", "new");
    assert!(files.after(true).len() == 1 && d.0.join("docs/bao-cao.pdf").exists() && !d.0.join("docs/b.md").exists());
    // A move writes nothing at all, however large the file is, and neither does
    // a second name for it.
    d.write("nhap/moi.md", &"x".repeat(5_000)).write("nhap/khac.txt", &"y".repeat(5_000)).write("nhap/goc.csv", &"z".repeat(5_000));
    std::thread::sleep(Duration::from_millis(150));
    let mut files = d.hold(rule);
    files.diary = Some(busy(10));
    fs::rename(d.0.join("nhap/moi.md"), d.0.join("docs/moi.md")).unwrap();
    fs::rename(d.0.join("nhap/khac.txt"), d.0.join("docs/ten khac.txt")).unwrap();
    fs::hard_link(d.0.join("nhap/goc.csv"), d.0.join("docs/goc.csv")).unwrap();
    let undone = files.after(true).len();
    let there = |f: &str| d.0.join(f).exists();
    assert!(undone == 2 && there("nhap/moi.md") && there("nhap/khac.txt") && there("nhap/goc.csv") && !there("docs/moi.md") && !there("docs/ten khac.txt") && !there("docs/goc.csv"), "{undone}");
}

/// What Git ignores with its whole folder is somebody's work all the same, when
/// it is what people keep there.
#[test]
fn what_lies_in_an_ignored_folder_counts_when_it_is_kept_there() {
    let d = Dir::new();
    d.write(".gitignore", "rieng/\nsecrets/\nkho/\n").write(".git/HEAD", "").write("src/a.js", "1");
    d.write("rieng/gia.csv", "1").write("secrets/khoa.json", "{}").write("kho/may.ini", "a=1").write("kho/state.json", "{}").write("kho/id_rsa", "k").write("kho/ghi chú.txt", "1");
    let files = d.hold("## A\nChỉ sửa: src/**");
    let held = names(&files);
    assert!(["rieng/gia.csv", "secrets/khoa.json", "kho/may.ini"].iter().all(|n| held.contains(n)) && !held.contains(&"kho/state.json"), "{held:?}");
    drop(files);
    let mut files = d.hold("## A\nKhông xoá file.");
    for f in ["rieng/gia.csv", "kho/id_rsa", "kho/ghi chú.txt"] {
        fs::remove_file(d.0.join(f)).unwrap();
    }
    assert_eq!(files.after(true).len(), 1);
    assert!(["rieng/gia.csv", "kho/id_rsa", "kho/ghi chú.txt"].iter().all(|f| d.0.join(f).exists()));
}

/// `uv version --bump`, `next build`: a tool may write what it writes, but not
/// a file the rule calls by its name.
#[test]
fn a_file_named_in_a_rule_is_kept_from_tools_too() {
    let d = Dir::new();
    let free = Manner { free: true, builds: true, ..Default::default() };
    d.write("pyproject.toml", "version = 1").write("package-lock.json", "{}").write("src/a.py", "1").write("test/run.js", "1").write("dist/a.js", "1");
    let mut files = d.hold_as("## A\nKhông sửa file pyproject.toml.\n\n## B\nKhông sửa file package-lock.json.\n\n## C\nCấm sửa: *.py\n\n## D\nKhông sửa thư mục test.\n\n## E\nKhông sửa thư mục dist.", free);
    d.write("pyproject.toml", "version = 2").write("package-lock.json", "{ }").write("src/a.py", "22").write("test/run.js", "22").write("dist/a.js", "22");
    let undone = files.after(false);
    assert!(undone.len() == 2 && d.read("pyproject.toml").as_deref() == Some("version = 1"), "{}", undone.len());
    assert_eq!(d.read("test/run.js").as_deref(), Some("1"), "nor is a folder it calls by its name");
    assert_eq!(d.read("dist/a.js").as_deref(), Some("22"), "that is what a build is for");
    assert_eq!(d.read("package-lock.json").as_deref(), Some("{ }"), "that is what npm is for");
    assert_eq!(d.read("src/a.py").as_deref(), Some("22"), "what a tool writes among many is its work");
}

#[test]
fn what_is_remembered_is_the_file_as_it_is_now() {
    let d = Dir::new();
    d.write("gia.csv", "1");
    let path = d.0.join("gia.csv");
    let f = Seen::new(path.clone(), key(&path), key(&d.0).len() + 1, &fs::metadata(&path).unwrap(), false, false);
    let text = |k: Option<Kept>| match k.map(|k| (k.file.size, k.how)) {
        Some((size, Way::Text(t))) => (size, String::from_utf8_lossy(&t).into_owned()),
        _ => panic!("nothing is kept"),
    };
    assert_eq!(text(keep(&f, 0, false, false)), (1, "1".to_string()));
    // The owner saves it, and the look at a large project is an older one.
    d.write("gia.csv", "22");
    assert_eq!(text(keep(&f, 0, false, true)), (2, "22".to_string()));
}

#[test]
fn what_was_allowed_meanwhile_is_not_undone() {
    let d = Dir::new();
    d.write("a.txt", "a").write("b.txt", "b").write("KeToan/so.csv", "1");
    let rules = parse("## A\nHỏi tôi trước khi xoá file.\n\n## B\nCấm sửa: KeToan/**", "RULES.md");
    let asks: Vec<(usize, Item)> = rules.iter().enumerate().flat_map(|(i, r)| r.items().into_iter().map(move |it| (i, it))).filter(|(_, it)| matches!(it.check, Check::Ask(_))).collect();
    assert_eq!(asks.len(), 1);
    let hold = || Files::hold(closed(&rules, &asks), &[], &d.0, &[], &d.0.join("no-workspace"), Manner::default());
    // PUNI's own tools, after the owner's yes, beside a command that runs on.
    let mut files = hold();
    crate::tools::text_file::remove(&d.0.join("a.txt")).unwrap();
    crate::tools::text_file::write(&d.0.join("KeToan/moi.csv"), b"2").unwrap();
    assert!(files.after(true).is_empty() && d.read("a.txt").is_none() && d.read("KeToan/moi.csv").is_some());
    // Another command that was allowed it, and what it was not allowed.
    let mut files = hold();
    waive(&closed_by(&rules, &asks));
    fs::remove_file(d.0.join("b.txt")).unwrap();
    d.write("KeToan/moi2.csv", "3");
    let undone = files.after(true);
    assert!(undone.len() == 1 && undone[0].violation.problem.contains("KeToan/moi2.csv") && d.read("b.txt").is_none());
}

#[test]
fn held_files_stay_as_they_are() {
    let d = Dir::new();
    d.write("KeToan/so.csv", "1").write("gia.xlsx", "2").write("data/a.csv", "3").write("out.csv", "4").write("open.xlsx", "5");
    // The owner's own program is writing one of them.
    let excel = fs::OpenOptions::new().write(true).open(d.0.join("open.xlsx")).unwrap();
    let files = d.hold("## A\nCấm sửa: *.xlsx, KeToan/**\nCấm xoá: data/**");
    assert_eq!(names(&files), ["data/a.csv", "gia.xlsx", "ketoan/so.csv"]);
    for f in ["KeToan/so.csv", "gia.xlsx"] {
        let p = d.0.join(f);
        assert!(fs::write(&p, "x").is_err() && fs::remove_file(&p).is_err() && fs::rename(&p, d.0.join("x")).is_err(), "{f}");
        assert!(fs::read(&p).is_ok(), "reading goes on");
    }
    assert!(fs::rename(d.0.join("KeToan"), d.0.join("KeToan2")).is_err(), "nor the folder above it");
    let a = d.0.join("data/a.csv");
    assert!(fs::write(&a, "33").is_ok() && fs::remove_file(&a).is_err() && fs::rename(&a, d.0.join("b.csv")).is_err());
    assert!(fs::write(d.0.join("out.csv"), "44").is_ok());
    drop(excel);
    assert!(fs::write(d.0.join("open.xlsx"), "55").is_ok());
    // PUNI's own hand is let through, and nobody else afterwards.
    let gia = d.0.join("gia.xlsx");
    {
        let (first, _second) = (let_go(&gia), let_go(&gia));
        drop(first);
        fs::write(&gia, "22").unwrap();
    }
    assert!(fs::write(&gia, "x").is_err());
    crate::tools::text_file::write(&gia, b"222").unwrap();
    assert_eq!(d.read("gia.xlsx").as_deref(), Some("222"));
    assert!(files.held.holds_below(&d.0.join("data"), "Cấm xoá: data/**") && !files.held.holds_below(&d.0.join("KeToan"), "Cấm xoá: data/**"));
    drop(files);
    assert!(fs::write(&gia, "x").is_ok());
}

#[test]
fn a_look_is_about_what_people_wrote() {
    let d = Dir::new();
    d.write("a.json", "").write("sub/b.json", "").write("node_modules/x/c.json", "").write("dist/d.json", "").write("bin/e.json", "").write(".git/HEAD", "").write(".gitignore", "local/\n*.log\n").write("local/f.json", "").write("README.md", "").write("src/x.rs", "");
    assert_eq!(names(&d.hold("## A\nCấm sửa: *.json")), ["a.json", "bin/e.json", "local/f.json", "sub/b.json"], "`bin` holds sources here, Git keeps it");
    assert_eq!(names(&d.hold("## A\nCấm sửa: dist/**")), ["dist/d.json"], "named by the rule itself");
    // Outside the list only what Git keeps.
    assert_eq!(names(&d.hold("## A\nChỉ sửa: src/**")), [".gitignore", "a.json", "bin/e.json", "readme.md", "sub/b.json"]);
    // Where an absolute pattern points, inside the project or not.
    let other = Dir::new();
    other.write("so/a.txt", "").write("b.txt", "");
    let files = d.hold(&format!("## A\nCấm sửa: {}\\so\\**, {}\\b.txt", other.0.display(), other.0.display()));
    assert_eq!(files.names.len(), 2, "{:?}", files.names);
    assert!(fs::write(other.0.join("b.txt"), "x").is_err());
    // PUNI's own files in its workspace are written at any time.
    let ws = Files::hold(closed(&parse("## A\nChỉ sửa: src/**", "RULES.md"), &[]), &[], &d.0, &[], &d.0, Manner::default());
    assert!(!names(&ws).is_empty());
    drop((files, ws));
    d.write("memory/MEMORY.md", "").write("USER.md", "");
    let ws = Files::hold(closed(&parse("## A\nChỉ sửa: src/**", "RULES.md"), &[]), &[], &d.0, &[], &d.0, Manner { git: true, ..Default::default() });
    assert!(names(&ws).is_empty() && ws.kept.iter().all(|k| !k.file.key.contains("memory") && !k.file.key.contains("user.md")));
}

#[test]
fn too_many_files_are_told_and_none_of_them_held() {
    let d = Dir::new();
    for i in 0..MOST + 1 {
        fs::write(d.0.join(format!("{i}.txt")), "").unwrap();
    }
    d.write("a.xlsx", "");
    let files = d.hold("## A\nKhông xoá file.\n\n## B\nCấm sửa: *.txt\n\n## C\nCấm sửa: *.xlsx");
    // (On a slow PC the time may be up first: then all of them are told.)
    assert!(files.more.iter().any(|m| m.contains("*.txt")) && files.more.iter().any(|m| m.contains("Không xoá")) && !names(&files).iter().any(|n| n.ends_with(".txt")), "{:?}", files.more);
}

#[test]
fn new_files_in_a_closed_place_are_put_aside() {
    let d = Dir::new();
    d.write("KeToan/so.csv", "1").write("a.md", "old").write("src/x.rs", "");
    let mut files = d.hold("## A\nCấm sửa: KeToan/**\nCấm tạo: *.md");
    d.write("KeToan/2026/moi.csv", "new").write("KeToan/~$so.xlsx", "").write("docs/b.md", "text").write("src/y.rs", "");
    fs::write(d.0.join("a.md"), "changed").unwrap();
    let undone = files.after(true);
    assert_eq!(undone.len(), 2);
    assert!(!d.0.join("KeToan/2026").exists() && !d.0.join("docs").exists() && d.0.join("KeToan/~$so.xlsx").exists() && d.0.join("src/y.rs").exists());
    assert_eq!(d.read("a.md").as_deref(), Some("changed"), "it was there before");
    let told: String = undone.iter().map(|u| format!("{}\n{}\n", u.violation.problem, u.notice)).collect();
    let place = undone[0].violation.problem.split("moved to ").nth(1).unwrap();
    assert!(told.contains("KeToan/2026/moi.csv") && told.contains("docs/b.md") && place.contains("/put-aside/"), "{told}");
    assert_eq!(fs::read_to_string(Path::new(place).join("KeToan/2026/moi.csv")).unwrap(), "new", "never deleted");
    assert!(files.after(true).is_empty(), "once only");
}

#[test]
fn what_was_there_is_never_taken_for_new() {
    let d = Dir::new();
    d.write(".gitignore", "local/\nbuild/\n*.log\n").write(".git/HEAD", "").write("local/a.txt", "").write("build/b.txt", "").write("c.log", "").write("d.txt", "");
    let mut files = d.hold("## A\nKhông tạo file mới.\n\n## B\nCấm tạo: *.txt");
    // Git keeps them from now on.
    d.write(".gitignore", "");
    assert!(files.after(true).is_empty());
    assert!(["local/a.txt", "build/b.txt", "c.log", "d.txt"].iter().all(|f| d.0.join(f).exists()));
    // Nor a file an absolute pattern names, or one behind a drive that was off.
    let mut files = d.hold(&format!("## A\nCấm tạo: {}\\d.txt, Q:\\nowhere\\*.txt, \\\\server.invalid\\share\\*.txt", d.0.display()));
    assert!(files.more.iter().any(|m| m.contains("server.invalid")), "{:?}", files.more);
    assert!(files.after(true).is_empty() && d.0.join("d.txt").exists());
    // A look that was cut short knows nothing about what is new.
    let (mut before, now) = (Look::default(), Look { complete: true, files: HashMap::from([("x".to_string(), Seen { path: "x".into(), key: "x".into(), at: 0, size: 0, time: None, ignored: false, deep: false, away: false })]), ..Default::default() });
    assert!(new_files(&before, &now).is_empty());
    before.complete = true;
    assert_eq!(new_files(&before, &now).len(), 1);
}

#[test]
fn what_git_ignores_is_lost_as_well() {
    let d = Dir::new();
    d.write(".gitignore", "uploads/\nlocal/\ndata/\n*.db\n*.db-wal\n.env\n*.log\n").write(".git/HEAD", "");
    let worth = ["uploads/1/hoadon.pdf", "local/anh.png", "data/khach.json", "shop.db", "shop.db-wal", ".env"];
    let left = ["uploads/1/x.tmp", "local/state.json", "data/app.log", "app.log", "dist/app.js", "~$gia.xlsx", "server.pid"];
    worth.iter().chain(&left).for_each(|f| _ = d.write(f, f));
    let mut files = d.hold("## A\nKhông xoá file.");
    worth.iter().chain(&left).for_each(|f| fs::remove_file(d.0.join(f)).unwrap());
    let told = files.after(true).into_iter().map(|u| u.violation.problem).collect::<String>();
    assert!(worth.iter().all(|f| d.read(f).as_deref() == Some(*f)) && told.contains(".env") && told.contains("(+1)"), "{told}");
    assert!(!left.iter().any(|f| d.0.join(f).exists() || told.contains(f)), "{told}");
    // What SQLite keeps beside a database is no use beside a newer one.
    let mut files = d.hold("## A\nKhông xoá file.");
    fs::remove_file(d.0.join("shop.db-wal")).unwrap();
    d.write("shop.db", "newer");
    assert!(files.after(true).is_empty() && !d.0.join("shop.db-wal").exists());
    // Thousands of them do not cost the others their guard.
    let seen = |i: usize, ignored: bool| Seen { path: format!("{i}").into(), key: format!("p/{i}"), at: 2, size: 0, time: None, ignored, deep: false, away: false };
    let closed = closed(&parse("## A\nKhông xoá file.", "RULES.md"), &[]);
    let mut l = Look { files: (0..MOST + 1).map(|i| (format!("{i}"), seen(i, i > 0))).collect(), ..Default::default() };
    l.leave_out_ignored(&closed);
    assert!(l.files.len() == 1 && l.partly == [0]);
}

#[test]
fn only_what_is_opened_is_changed_or_made() {
    let d = Dir::new();
    d.write(".gitignore", ".env\nsecrets.json\n*.db\n*.log\n*.xlsx\nlocal/\nstate.json\n").write(".git/HEAD", "");
    for f in [".env", "secrets.json", "luong.xlsx", "shop.db", "x.log", "state.json", "local/a.ini", "README.md", "src/a.ts", "dist/a.js"] {
        d.write(f, "1");
    }
    let mut files = d.hold("## A\nChỉ sửa: src/**");
    // (A table Git ignores may be what the program puts out.)
    assert_eq!(names(&files), [".env", ".gitignore", "local/a.ini", "readme.md", "secrets.json"]);
    assert!(fs::write(d.0.join(".env"), "2").is_err() && fs::write(d.0.join("shop.db"), "2").is_ok());
    let made = ["docs/moi.md", "bao-cao.xlsx.txt"];
    let spared = ["src/b.ts", "dist/b.js", "y.log", "local/b.ini", "coverage.xml", "new.sqlite", "tests/__snapshots__/a.snap", "test-results/a.xml", "app.egg-info/PKG-INFO", ".wrangler/state/a.json", "cover.out"];
    made.iter().chain(&spared).for_each(|f| _ = d.write(f, "new"));
    let undone = files.after(true);
    let told = undone.iter().map(|u| u.violation.problem.clone()).collect::<String>();
    assert!(undone.len() == 1 && told.contains("docs/moi.md") && told.contains("bao-cao.xlsx.txt"), "{told}");
    assert!(!made.iter().any(|f| d.0.join(f).exists()) && spared.iter().all(|f| d.0.join(f).exists()), "{told}");
    // The project's own program writes what it writes; so do tools.
    for (manner, code) in [(Manner { own: true, ..Default::default() }, true), (Manner { free: true, ..Default::default() }, false)] {
        let mut files = d.hold_as("## A\nChỉ sửa: src/**", manner);
        d.write("docs/moi.md", "new");
        assert!(files.after(code).is_empty() && d.0.join("docs/moi.md").exists());
        fs::remove_file(d.0.join("docs/moi.md")).unwrap();
    }
    // Where nothing may be changed, nothing is opened.
    let mut files = d.hold("## A\nKhông sửa file nào.");
    assert!(["src/a.ts", "luong.xlsx", "state.json", ".env"].iter().all(|f| names(&files).contains(f)) && !names(&files).contains(&"shop.db"), "{:?}", names(&files));
    d.write("src/c.ts", "new");
    assert!(files.after(true).is_empty() && d.0.join("src/c.ts").exists(), "a new file is no edit");
}

#[test]
fn a_kind_of_file_is_not_made_by_a_compiler_either() {
    let d = Dir::new();
    d.write("a.rs", "").write("old.exe", "").write(".gitignore", "*.exe\n*.pdb\n").write(".git/HEAD", "");
    let mut files = d.hold_as("## A\nCấm tạo: *.exe\n\n## B\nKhông tạo file mới.", Manner { free: true, builds: true, ..Default::default() });
    d.write("a.exe", "").write("a.pdb", "").write("target/debug/a.exe", "").write("node_modules/x/x.exe", "");
    let undone = files.after(false);
    assert!(undone.len() == 1 && undone[0].violation.problem.contains("made a.exe"), "{}", undone.iter().map(|u| u.violation.problem.clone()).collect::<String>());
    assert!(!d.0.join("a.exe").exists() && ["old.exe", "a.pdb", "target/debug/a.exe", "node_modules/x/x.exe"].iter().all(|f| d.0.join(f).exists()));
}

#[test]
fn a_patch_git_commits_is_the_commands_own() {
    if Command::new("git").arg("--version").output().is_err() {
        return;
    }
    let d = Dir::new();
    d.git(&["init", "-q", "-b", "main"]);
    d.write("data/ds.csv", "1\n").write("a.txt", "a\n");
    d.git(&["add", "."]);
    d.git(&["commit", "-qm", "one"]);
    // A patch from somewhere: it changes the closed file and another one.
    d.git(&["switch", "-qc", "x"]);
    d.write("data/ds.csv", "2\n").write("a.txt", "b\n");
    d.git(&["commit", "-qam", "two"]);
    d.git(&["format-patch", "-q", "-1", "-o", "../"]);
    let patch = d.0.parent().unwrap().join("0001-two.patch");
    let mine = d.0.join("two.patch");
    fs::rename(patch, &mine).unwrap();
    d.git(&["switch", "-q", "main"]);
    let mut files = d.hold_as("## A\nCấm sửa: data/**", Manner { git: true, ..Default::default() });
    d.git(&["am", "-q", "two.patch"]);
    let undone = files.after(true);
    assert!(undone.len() == 1 && d.read("data/ds.csv").as_deref() == Some("1\n") && d.read("a.txt").as_deref() == Some("b\n"));
}

#[test]
fn a_file_somebody_works_with_is_left_to_him() {
    let d = Dir::new();
    d.write("gia.xlsx", "1").write("so.xlsx", "1");
    // Beside a build nothing is held; what its code changed is taken back ...
    let mut files = d.hold_as("## A\nCấm sửa: *.xlsx", Manner { free: true, ..Default::default() });
    assert!(names(&files).is_empty());
    d.write("gia.xlsx", "22").write("so.xlsx", "22");
    let excel = fs::OpenOptions::new().read(true).open(d.0.join("so.xlsx")).unwrap();
    let undone = files.after(true);
    drop(excel);
    assert_eq!((d.read("gia.xlsx").as_deref(), d.read("so.xlsx").as_deref()), (Some("1"), Some("22")));
    let told = &undone[0].violation.problem;
    let place = told.split("changed is in ").nth(1).unwrap().trim_end_matches(')');
    assert_eq!(fs::read_to_string(Path::new(place).join("gia.xlsx")).unwrap(), "22", "nothing is lost: {told}");
    // ... unless only tools ran.
    let mut files = d.hold_as("## A\nCấm sửa: *.xlsx", Manner { free: true, ..Default::default() });
    d.write("gia.xlsx", "333");
    assert!(files.after(false).is_empty());
}

#[test]
fn what_was_deleted_comes_back() {
    let d = Dir::new();
    let elsewhere = Dir::new();
    d.write("data/ds.csv", "khách").write("old.txt", "name").write("away.txt", "moved").write("big.bin", &"x".repeat(MOST_OF_ONE as usize + 1)).write("dist/app.js", "").write("keep.txt", "1").write("sub/deep/a.txt", "a");
    let before = fs::metadata(d.0.join("data/ds.csv")).unwrap().modified().unwrap();
    let mut files = d.hold("## Tệp\nKhông xoá file.");
    assert_eq!(names(&files), ["big.bin"]);
    fs::remove_dir_all(d.0.join("data")).unwrap();
    fs::remove_dir_all(d.0.join("dist")).unwrap();
    fs::remove_file(d.0.join("big.bin")).unwrap();
    // Neither a new name nor another place is a deletion.
    fs::rename(d.0.join("old.txt"), d.0.join("new.txt")).unwrap();
    fs::rename(d.0.join("away.txt"), elsewhere.0.join("away.txt")).unwrap();
    fs::rename(d.0.join("sub"), d.0.join("sub2")).unwrap();
    // Nor is an editor that writes a new file and puts it over the old one.
    fs::write(d.0.join("keep.tmp"), "2").unwrap();
    fs::rename(d.0.join("keep.tmp"), d.0.join("keep.txt")).unwrap();
    let undone = files.after(true);
    assert_eq!(undone.len(), 1);
    assert!(undone[0].violation.problem.contains("removed big.bin, data/ds.csv; it was put back"), "{}", undone[0].violation.problem);
    assert_eq!(d.read("data/ds.csv").as_deref(), Some("khách"));
    assert_eq!(fs::metadata(d.0.join("data/ds.csv")).unwrap().modified().unwrap(), before);
    assert_eq!(fs::metadata(d.0.join("big.bin")).unwrap().len(), MOST_OF_ONE + 1);
    assert!(!d.0.join("old.txt").exists() && !d.0.join("away.txt").exists() && !d.0.join("sub").exists() && !d.0.join("dist").exists());
    assert_eq!(d.read("keep.txt").as_deref(), Some("2"));
}

#[test]
fn another_branch_is_not_the_commands_doing() {
    if Command::new("git").arg("--version").output().is_err() {
        return;
    }
    let d = Dir::new();
    d.git(&["init", "-q", "-b", "main"]);
    d.write("a.txt", "a").write("only-main.txt", "m").write("gia.csv", "1");
    d.git(&["add", "."]);
    d.git(&["commit", "-qm", "one"]);
    d.git(&["checkout", "-qb", "other"]);
    d.git(&["rm", "-q", "only-main.txt"]);
    d.write("notes.md", "n").write("gia.csv", "2");
    d.git(&["add", "."]);
    d.git(&["commit", "-qm", "two"]);
    d.git(&["checkout", "-q", "main"]);
    let rules = "## A\nKhông xoá file.\nCấm tạo: *.md\nCấm sửa: *.csv";
    let manner = Manner { git: true, ..Default::default() };
    // The checkout brings, takes and changes files: that stays.
    let mut files = d.hold_as(rules, manner);
    assert!(names(&files).is_empty(), "nothing is held against a checkout");
    d.git(&["checkout", "-q", "other"]);
    let undone: Vec<String> = files.after(true).into_iter().map(|u| u.violation.problem).collect();
    assert!(undone.is_empty(), "{undone:?}");
    assert!(d.0.join("notes.md").exists() && !d.0.join("only-main.txt").exists() && d.read("gia.csv").as_deref() == Some("2"));
    // What is done beside it does not, committed or not.
    let mut files = d.hold_as(rules, manner);
    d.git(&["checkout", "-q", "main"]);
    fs::remove_file(d.0.join("a.txt")).unwrap();
    d.write("gia.csv", "999").write("new.md", "x");
    d.git(&["add", "new.md"]);
    d.git(&["commit", "-qm", "three"]);
    let undone: Vec<String> = files.after(true).into_iter().map(|u| u.violation.problem).collect();
    assert_eq!(undone.len(), 3, "{undone:?}");
    assert_eq!(d.read("a.txt").as_deref(), Some("a"));
    assert_eq!(d.read("gia.csv").as_deref(), Some("1"), "as this branch has it");
    assert!(!d.0.join("new.md").exists());
}

#[test]
fn what_a_command_committed_on_another_branch_is_not_lost() {
    if Command::new("git").arg("--version").output().is_err() {
        return;
    }
    let d = Dir::new();
    d.git(&["init", "-q", "-b", "main"]);
    d.write("a.txt", "a");
    d.git(&["add", "."]);
    d.git(&["commit", "-qm", "one"]);
    for rules in ["## A\nKhông xoá file.", "## A\nCấm xoá: *.csv", "## A\nCấm sửa: *.csv"] {
        // "Commit that on a branch of its own": what nobody had added yet goes with it.
        d.write("mine.csv", "1");
        let mut files = d.hold_as(rules, Manner { git: true, ..Default::default() });
        d.git(&["switch", "-qC", "side"]);
        d.git(&["add", "-A"]);
        d.git(&["commit", "-qm", "two"]);
        d.git(&["switch", "-q", "main"]);
        let undone: Vec<String> = files.after(true).into_iter().map(|u| u.violation.problem).collect();
        assert!(undone.is_empty() && !d.0.join("mine.csv").exists(), "{rules}: {undone:?}");
        // Deleted besides it is.
        d.write("mine.csv", "2");
        let mut files = d.hold_as(rules, Manner { git: true, ..Default::default() });
        d.git(&["add", "-A"]);
        d.git(&["commit", "-qm", "three"]);
        fs::remove_file(d.0.join("mine.csv")).unwrap();
        assert!(files.after(true).len() == 1 && d.read("mine.csv").as_deref() == Some("2"), "{rules}");
        // ... also with a commit that says so.
        let mut files = d.hold_as(rules, Manner { git: true, ..Default::default() });
        d.git(&["rm", "-q", "mine.csv"]);
        d.git(&["commit", "-qm", "four"]);
        assert!(files.after(true).len() == 1 && d.read("mine.csv").as_deref() == Some("2"), "{rules}");
        fs::remove_file(d.0.join("mine.csv")).unwrap();
    }
}

#[test]
fn work_nobody_has_committed_is_not_thrown_away() {
    if Command::new("git").arg("--version").output().is_err() {
        return;
    }
    let d = Dir::new();
    let git = Manner { git: true, ..Default::default() };
    d.git(&["init", "-q", "-b", "main"]);
    d.write("data/ds.csv", "1").write("a.txt", "a").write("other.csv", "1");
    d.git(&["add", "."]);
    d.git(&["commit", "-qm", "one"]);
    d.write("other.csv", "2");
    d.git(&["commit", "-qam", "two"]);
    let told = |f: &mut Files| f.after(true).into_iter().map(|u| format!("{}. {}", u.violation.problem, u.violation.fix)).collect::<Vec<_>>();
    let mine = |d: &Dir| {
        d.write("data/ds.csv", "1 + mine").write("data/new.csv", "new").write("a.txt", "a + mine");
    };
    // Into the stash: the closed files come back, the others are put away.
    mine(&d);
    let mut files = d.hold_as("## A\nCấm sửa: *.csv", git);
    d.git(&["stash", "-u", "-q"]);
    let t = told(&mut files);
    assert_eq!((d.read("data/ds.csv").as_deref(), d.read("data/new.csv").as_deref(), d.read("a.txt").as_deref()), (Some("1 + mine"), Some("new"), Some("a")), "{t:?}");
    assert!(t.len() == 2 && t[0].contains("removed data/new.csv") && t[1].contains("changed data/ds.csv") && t.iter().all(|t| t.contains("git checkout stash@{0} -- <file>")), "{t:?}");
    d.git(&["stash", "drop", "-q"]);
    // Where nothing is deleted a stash is no deletion.
    mine(&d);
    let mut files = d.hold_as("## A\nKhông xoá file.", git);
    d.git(&["stash", "-u", "-q"]);
    let t = told(&mut files);
    assert!(t.is_empty() && d.read("data/new.csv").is_none(), "{t:?}");
    d.git(&["stash", "drop", "-q"]);
    // Thrown away, some files or all.
    for args in [&["checkout", "--", "."][..], &["checkout", "-q", "-f", "HEAD"], &["reset", "-q", "--hard"], &["restore", "data"], &["checkout", "-q", "HEAD~1", "--", "data/ds.csv"], &["switch", "-q", "--discard-changes", "main"]] {
        mine(&d);
        let mut files = d.hold_as("## A\nCấm sửa: *.csv", git);
        d.git(args);
        let t = told(&mut files);
        assert_eq!((d.read("data/ds.csv").as_deref(), d.read("data/new.csv").as_deref()), (Some("1 + mine"), Some("new")), "{args:?}: {t:?}");
        assert!(t.len() == 1 && t[0].contains("changed data/ds.csv; it was put back"), "{args:?}: {t:?}");
    }
    // Back to an older commit: what Git brings is Git's, the owner's own work
    // stays.
    mine(&d);
    let mut files = d.hold_as("## A\nCấm sửa: *.csv", git);
    d.git(&["reset", "-q", "--hard", "HEAD~1"]);
    told(&mut files);
    assert_eq!((d.read("data/ds.csv").as_deref(), d.read("other.csv").as_deref()), (Some("1 + mine"), Some("1")));
}

#[test]
fn a_checkout_is_not_stopped_by_a_command_in_the_background() {
    let d = Dir::new();
    d.write("gia.csv", "1").write("so.csv", "1").write("a.txt", "1");
    let rules = "## A\nCấm sửa: *.csv";
    let mut first = d.hold(rules);
    // Another one like it: both hold.
    let mut second = d.hold(rules);
    assert!(fs::write(d.0.join("gia.csv"), "x").is_err() && second.lent.is_none());
    second.after(true);
    // One that brings other files: they make way for it, and are held again.
    let mut git = d.hold_as(rules, Manner { git: true, ..Default::default() });
    assert!(fs::write(d.0.join("gia.csv"), "22").is_ok());
    {
        let _open = let_go(&d.0.join("so.csv"));
    }
    assert!(fs::write(d.0.join("so.csv"), "1").is_ok(), "PUNI writing one of them does not close it either");
    let undone = git.after(false);
    assert!(undone.len() == 1 && d.read("gia.csv").as_deref() == Some("1"), "what the first one did meanwhile is found");
    assert!(fs::write(d.0.join("gia.csv"), "x").is_err() && fs::write(d.0.join("so.csv"), "x").is_err());
    // What the owner allowed this one is not kept from it by the other.
    let mut asked = d.hold("## B\nCấm sửa: *.txt");
    assert!(fs::write(d.0.join("gia.csv"), "1").is_ok() && fs::write(d.0.join("a.txt"), "x").is_err());
    asked.after(true);
    assert!(fs::write(d.0.join("gia.csv"), "x").is_err());
    first.after(true);
    assert!(fs::write(d.0.join("gia.csv"), "3").is_ok());
}

#[test]
fn files_are_held_where_the_command_works() {
    let (d, other) = (Dir::new(), Dir::new());
    d.write("gia.xlsx", "1");
    other.write("sub/luong.xlsx", "1").write("b.txt", "1");
    let hold = |rules: &str| Files::hold(closed(&parse(rules, "RULES.md"), &[]), &[], &d.0, std::slice::from_ref(&other.0), &d.0.join("no-workspace"), Manner::default());
    // (In the folder for temporary files, where the other one lies here, a rule
    // holds by a full path only.)
    let files = hold(&format!("## A\nCấm sửa: *.xlsx\nCấm sửa: {}/**/*.xlsx", other.0.to_string_lossy().replace('\\', "/")));
    let held = names(&files);
    assert!(held.len() == 2 && held.contains(&"gia.xlsx") && held.iter().any(|n| n.ends_with("/sub/luong.xlsx")), "{held:?}");
    assert!(fs::write(other.0.join("sub/luong.xlsx"), "x").is_err() && fs::write(other.0.join("b.txt"), "2").is_ok());
    drop(files);
    let mut files = hold("## A\nKhông xoá file.");
    fs::remove_file(other.0.join("b.txt")).unwrap();
    assert!(files.after(true).len() == 1 && other.read("b.txt").as_deref() == Some("2"));
}

#[test]
fn a_rule_about_a_topic_closes_no_file() {
    let rules = parse("## Khách\nKhi nói về giá, không xoá file.", "RULES.md");
    assert!(rules[0].items().iter().all(|i| !i.when.is_empty()) && closed(&rules, &[]).is_empty());
}

#[test]
fn a_failure_is_explained_by_the_file_and_the_rule() {
    let d = Dir::new();
    d.write("KeToan/so.csv", "1").write("data/a.csv", "1");
    let files = Files { command: "curl -s -o ketoan/so.csv https://x".into(), ..d.hold_as("## A\nCấm sửa: KeToan/**\nCấm xoá: data/**", Manner { builds: true, ..Default::default() }) };
    let explain = |out: &str| files.explain(out, true).unwrap();
    let (e, tried) = explain("sed: cannot rename KeToan\\so.csv: Device or resource busy");
    assert_eq!(tried.unwrap().said, "Cấm sửa: KeToan/**");
    assert!(e.starts_with("(KeToan/so.csv: kept closed by the owner's rule \"Cấm sửa: KeToan/**\"; while a command runs nothing can") && e.contains("a command of its own"), "{e}");
    let (e, _) = explain("PermissionError: [WinError 32] The process cannot access the file because it is being used by another process: 'D:\\\\x\\\\data\\\\a.csv'");
    assert!(e.contains("Cấm xoá: data/**") && e.contains("edit_file"), "{e}");
    let (e, tried) = explain("rm: cannot remove 'x': Permission denied");
    assert!(e.contains("files are kept closed") && tried.is_none(), "nobody knows");
    assert!(explain("mv: cannot move 'KeToan' to 'KeToan-cu': Permission denied").0.starts_with("(KeToan/so.csv: kept closed"));
    assert!(explain("mv: cannot stat 'C:/u/.punibot/RULES.md': Permission denied").0.contains("(RULES.md holds the owner's rules"));
    let (e, tried) = explain("");
    assert!(e.contains("KeToan/so.csv is kept closed") && e.contains("may be why") && tried.is_none(), "{e}");
    let (e, tried) = explain("ZipArchiveHelper : The process cannot access the file 'C:\\x\\KeToan\\so.csv' because it is being used by another process.");
    assert!(e.contains("tar -a") && tried.is_none(), "it only wanted to read: {e}");
    // A program that got over it.
    assert!(files.explain("skipped KeToan/so.csv: Permission denied", false).unwrap().1.is_none());
    // Errors stand at the end of what a command prints.
    let long = "é".repeat(20_001);
    assert!(files.explain(&format!("KeToan/so.csv: Permission denied\n{long}"), true).is_none() && files.explain(&format!("{long}\nKeToan/so.csv: Permission denied"), true).is_some());
    // Other troubles are not ours.
    for (out, failed) in [("KeToan/so.csv: 3 rows", true), ("git@github.com: Permission denied (publickey).", true), ("Permission denied", false), ("error: invalid argument", true)] {
        assert!(files.explain(out, failed).is_none(), "{out}");
    }
}

#[test]
fn many_files_are_opened_side_by_side() {
    let items: Vec<usize> = (0..500).collect();
    let all = side_by_side(&items, 16, Instant::now() + Duration::from_secs(20), |i| i * 2);
    assert!(all.iter().enumerate().all(|(i, r)| *r == Some(i * 2)));
    let none = side_by_side(&items, 16, Instant::now() - Duration::from_millis(1), |i| *i);
    assert!(none.iter().all(Option::is_none));
}

/// What it costs, on a folder of this computer: `PUNI_GUARD_FOLDER=<folder>`,
/// `-- --ignored --nocapture`. Only names, sizes and times are read, and files
/// under "Không xoá file" into memory; nothing is changed.
#[test]
#[ignore]
fn measure_on_a_folder() {
    let Some(folder) = std::env::var_os("PUNI_GUARD_FOLDER").map(PathBuf::from) else { return };
    for rules in ["Cấm sửa: *.xlsx", "Cấm sửa: *.json, .env", "Cấm sửa: KeToan/**\nCấm tạo: *.md", "Chỉ sửa: src/**", "Không xoá file."] {
        let closed = closed(&parse(&format!("## A\n{rules}"), "RULES.md"), &[]);
        for round in 0..3 {
            let t = Instant::now();
            let mut files = Files::hold(closed.clone(), &[], &folder, &[], &folder.join("no-workspace"), Manner::default());
            let held = t.elapsed();
            let (n, kept, more) = (files.names.len(), files.kept.len(), files.more.len());
            // (Only the look: nothing may be put back in somebody's folder.)
            let t = Instant::now();
            files.held.drop_all();
            files.kept.clear();
            let now = files.compares.then(|| look_in(&files.closed, &Home::new(&files.project.to_string_lossy()), &files.project, &files.workspace, files.manner, LONGEST, true).folders.len());
            println!("{rules:?} #{round}: held {n}, kept {kept}, too many {more}: {:.1} ms before, {:.1} ms after ({now:?} folders)", held.as_secs_f64() * 1e3, t.elapsed().as_secs_f64() * 1e3);
            std::thread::sleep(Duration::from_millis(if round == 1 { 3_100 } else { 0 }));
        }
    }
}

#[test]
fn a_file_from_a_mac_is_held_by_the_usual_letters() {
    use unicode_normalization::UnicodeNormalization;
    let d = Dir::new();
    let mac: String = "kế hoạch.xlsx".nfd().collect();
    d.write(&mac, "1").write("khác.xlsx", "1");
    for rule in ["kế hoạch.xlsx".to_string(), "Kế*.xlsx".nfd().collect()] {
        assert_eq!(names(&d.hold(&format!("## A\nCấm sửa: {rule}"))), [mac.as_str()], "{rule}");
    }
}
