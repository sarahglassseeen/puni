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

    /// Whether Git got to the end of it.
    fn try_git(&self, args: &[&str]) -> Result<(), String> {
        let mut git = Command::new("git");
        let out = crate::proc::hide_std(&mut git).arg("-C").arg(&self.0).args(["-c", "user.name=t", "-c", "user.email=t@t", "-c", "core.autocrlf=false"]).args(args).output().unwrap();
        if out.status.success() { Ok(()) } else { Err(String::from_utf8_lossy(&out.stderr).into_owned()) }
    }

    #[track_caller]
    fn git(&self, args: &[&str]) {
        let done = self.try_git(args);
        assert!(done.is_ok(), "{args:?}: {done:?}");
    }

    fn remove(&self, name: &str) {
        fs::remove_file(self.0.join(name)).unwrap();
    }

    /// A repository with all that is there, whose line ends stay as they are:
    /// PUNI's own calls of Git go by what the PC has set, too.
    fn commit_all(&self) -> &Self {
        self.git(&["init", "-q", "-b", "main"]);
        self.git(&["config", "core.autocrlf", "false"]);
        self.git(&["add", "."]);
        self.git(&["commit", "-qm", "one"]);
        self
    }
}

impl Drop for Dir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// A build or a package manager, and nothing else.
const BUILD: Manner = Manner { free: true, builds: true, git: false, own: false, looks: false, unstashes: None, stashes: 0 };

fn problems(undone: &[Undone]) -> String {
    undone.iter().map(|u| format!("{}\n", u.violation.problem)).collect()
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

/// What a command had written in all by each of these times (in milliseconds
/// from now on), at work all the time.
fn notes(steps: &[(u64, u64)]) -> Diary {
    let (now, mut d) = (SystemTime::now(), Diary::default());
    for (i, (ms, bytes)) in (0u64..).zip(steps) {
        d.add(now + Duration::from_millis(*ms), Done { bytes: *bytes, writes: i, acts: 9 * i });
    }
    d
}

/// A command that has worked all the time and written so much.
fn busy(bytes: u64) -> Diary {
    notes(&[(0, 0), (5_000, bytes)])
}

/// What is undone of something that happens (`how`) while a command runs that
/// has done this.
fn beside(d: &Dir, rules: &str, diary: &dyn Fn() -> Diary, how: &dyn Fn()) -> Vec<Undone> {
    std::thread::sleep(Duration::from_millis(100));
    let mut files = d.hold_as(rules, BUILD);
    files.diary = Some(diary());
    std::thread::sleep(Duration::from_millis(50));
    how();
    files.after(true)
}

/// Where the notice says that a changed file lies now.
fn version(u: &Undone, file: &str) -> Option<String> {
    let place = u.violation.problem.split_once("lies in ").or(u.violation.problem.split_once("changed is in "))?.1.trim_end_matches(')');
    assert!(u.notice.contains(place) && u.notice.contains(file), "{}", u.notice);
    fs::read_to_string(Path::new(place).join(file)).ok()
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

/// A build that only waits, and the owner works meanwhile: what he saves stays
/// as he saved it. When a file went nobody can tell: it comes back, he hears that
/// it may have been he, and no rule counts as broken.
#[test]
fn what_the_owner_does_while_a_command_rests() {
    let wait = || std::thread::sleep(Duration::from_millis(80));
    let much = Done { bytes: 90_000, writes: 50, acts: 900 };
    for rules in ["## A\nKhông sửa thư mục docs.", "## A\nChỉ sửa: src/**", "## A\nKhông xoá file."] {
        let d = Dir::new();
        for f in ["docs/ghi-chu.md", "docs/nhap/a.txt", "docs/gia.md", "docs/khac/b.txt"] {
            d.write(f, "cu");
        }
        let mut files = d.hold_as(rules, BUILD);
        let mut diary = Diary::default();
        diary.add(SystemTime::now(), Done::default());
        diary.add(SystemTime::now(), much);
        wait();
        d.write("docs/ghi-chu.md", "MOI").remove("docs/nhap/a.txt");
        wait();
        diary.add(SystemTime::now(), much);
        // And now the command itself.
        wait();
        d.write("docs/gia.md", "HONG").remove("docs/khac/b.txt");
        wait();
        diary.add(SystemTime::now(), Done { bytes: 90_040, writes: 51, acts: 920 });
        files.diary = Some(diary);
        let undone = files.after(true);
        let told = problems(&undone);
        assert_eq!((d.read("docs/ghi-chu.md").as_deref(), d.read("docs/nhap/a.txt").as_deref(), d.read("docs/khac/b.txt").as_deref()), (Some("MOI"), Some("cu"), Some("cu")), "{rules}: {told}");
        // (Where nothing is deleted a change is none.)
        let (gia, n) = if rules.contains("xoá") { ("HONG", 2) } else { ("cu", 3) };
        assert!(d.read("docs/gia.md").as_deref() == Some(gia) && undone.len() == n && !told.contains("ghi-chu"), "{rules}: {told}");
        let maybe: Vec<&Undone> = undone.iter().filter(|u| !u.its).collect();
        assert!(maybe.len() == 1 && maybe[0].violation.problem.starts_with("docs/nhap/a.txt was deleted while this ran") && maybe[0].notice.contains("docs/nhap/a.txt"), "{rules}: {told}");
    }
    // A script deletes a file, and while it rests the owner touches the folder.
    let d = Dir::new();
    d.write("docs/a.md", "a").write("docs/b.md", "b").write("docs/x.txt", "x");
    let mut files = d.hold_as("## A\nKhông xoá file.", BUILD);
    let mut diary = Diary::default();
    diary.add(SystemTime::now(), Done::default());
    d.remove("docs/a.md");
    d.remove("docs/b.md");
    diary.add(SystemTime::now() + Duration::from_millis(40), much);
    std::thread::sleep(Duration::from_millis(120));
    fs::rename(d.0.join("docs/x.txt"), d.0.join("docs/y.txt")).unwrap();
    wait();
    diary.add(SystemTime::now(), much);
    files.diary = Some(diary);
    let undone = files.after(true);
    assert!(undone.len() == 1 && !undone[0].its && d.read("docs/a.md").as_deref() == Some("a") && d.read("docs/b.md").as_deref() == Some("b") && d.0.join("docs/y.txt").exists(), "{}", problems(&undone));
    // A command that has done nothing at all took nothing away.
    let mut files = d.hold_as("## A\nKhông xoá file.", BUILD);
    let mut diary = Diary::default();
    diary.add(SystemTime::now(), Done::default());
    wait();
    d.remove("docs/a.md");
    wait();
    diary.add(SystemTime::now(), Done::default());
    files.diary = Some(diary);
    assert!(files.after(true).is_empty() && d.read("docs/a.md").is_none());
}

/// The net may be closed while its command goes on. Of the moment since the last
/// note nobody knows anything: then it was the command.
#[test]
fn a_command_that_goes_on_has_told_until_its_last_note() {
    let d = Dir::new();
    let wait = || std::thread::sleep(Duration::from_millis(80));
    let much = Done { bytes: 90_000, writes: 50, acts: 900 };
    for (noted, left) in [(true, (0, "MOI")), (false, (1, "cu"))] {
        d.write("docs/a.md", "cu");
        let mut files = d.hold_as("## A\nKhông sửa thư mục docs.", BUILD);
        let mut diary = Diary::default();
        diary.add(SystemTime::now(), much);
        wait();
        d.write("docs/a.md", "MOI");
        wait();
        if noted {
            diary.add(SystemTime::now(), much);
        }
        files.diary = diary.told();
        let undone = files.after(true).len();
        assert_eq!((undone, d.read("docs/a.md").as_deref()), (left.0, Some(left.1)), "noted: {noted}");
    }
}

const DOCS: &str = "## A\nKhông sửa thư mục docs.";

/// The command was at work when a file was saved. Only what it cannot have
/// written is let be; how much it wrote then tells how sure that is.
#[test]
fn what_was_written_tells_who_changed_a_file() {
    let d = Dir::new();
    let old = "dong cu\n".repeat(400);
    let change = |diary: &dyn Fn() -> Diary, how: &dyn Fn()| {
        d.write("docs/a.md", &old).write("nhap/moi.md", &"moi\n".repeat(900));
        beside(&d, DOCS, diary, how)
    };
    let save = |t: &str| _ = d.write("docs/a.md", t);
    let is = |t: &str| d.read("docs/a.md").as_deref() == Some(t);
    // More is new in it than was written in all: somebody else saved it.
    let new = "moi\n".repeat(900);
    let undone = change(&|| busy(100), &|| save(&new));
    assert!(undone.is_empty() && is(&new), "{}", problems(&undone));
    let undone = change(&|| busy(5_000), &|| save(&new));
    assert!(undone.len() == 1 && undone[0].its && is(&old) && version(&undone[0], "docs/a.md").as_ref() == Some(&new), "{}", problems(&undone));
    // Enough for what is new, but not for the whole file, as nearly every program
    // saves it: then it may have been the owner. The rule holds all the same, and
    // he is told where his version is.
    let new = old.replacen("cu", "CU", 1);
    let undone = change(&|| busy(100), &|| save(&new));
    assert!(undone.len() == 1 && !undone[0].its && is(&old) && version(&undone[0], "docs/a.md").as_ref() == Some(&new), "{}", problems(&undone));
    // One that writes only what it adds.
    let undone = change(&|| busy(100), &|| save(&format!("{old}them\n")));
    assert!(undone.len() == 1 && undone[0].its && is(&old), "{}", problems(&undone));
    // What is moved there takes no writing at all.
    let undone = change(&|| busy(100), &|| fs::rename(d.0.join("nhap/moi.md"), d.0.join("docs/a.md")).unwrap());
    assert!(undone.len() == 1 && !undone[0].its && is(&old), "{}", problems(&undone));
}

/// A file that is copied over another one brings its own times along. They tell
/// nothing about when it came, nor does that something touches it later.
#[test]
fn what_is_copied_over_a_closed_file_is_undone() {
    let d = Dir::new();
    let env = || d.read(".env");
    d.write(".env", "KEY=that").write(".env.example", "KEY=mau");
    let copy = || _ = fs::copy(d.0.join(".env.example"), d.0.join(".env")).unwrap();
    let rules = "## A\nKhông sửa file .env.";
    let undone = beside(&d, rules, &|| busy(5_000), &copy);
    assert!(undone.len() == 1 && undone[0].its && env().as_deref() == Some("KEY=that"), "{}", problems(&undone));
    // The command rests, and a program that looks after the folder puts a mark on
    // the file.
    let rests = || {
        let mut diary = notes(&[(0, 0), (1, 5_000)]);
        diary.add(SystemTime::now() + Duration::from_secs(5), diary.total());
        diary
    };
    let mark = || {
        copy();
        std::thread::sleep(Duration::from_millis(50));
        let set = |on: bool| {
            let mut rights = fs::metadata(d.0.join(".env")).unwrap().permissions();
            rights.set_readonly(on);
            fs::set_permissions(d.0.join(".env"), rights).unwrap();
        };
        set(true);
        set(false);
    };
    let undone = beside(&d, rules, &rests, &mark);
    assert!(undone.len() == 1 && env().as_deref() == Some("KEY=that"), "{}", problems(&undone));
}

/// A table written row by row for some seconds, a video that is pressed and put
/// over the old one: its time is that of the last piece.
#[test]
fn what_is_written_for_a_while_is_undone() {
    let d = Dir::new();
    let (table, film) = ("SP;1000\n".repeat(400), large("a"));
    d.write("docs/gia.csv", &table).write("docs/quay.mp4", &film);
    // Nearly all of it was written before the last note.
    let diary = |all: u64| move || notes(&[(0, 0), (1, all), (5_000, all + 100)]);
    let undone = beside(&d, DOCS, &diary(5_000), &|| _ = d.write("docs/gia.csv", &"HONG\n".repeat(900)));
    assert!(undone.len() == 1 && d.read("docs/gia.csv") == Some(table), "{}", problems(&undone));
    let put = || {
        d.write("src/tam.mp4", &large("b"));
        fs::rename(d.0.join("src/tam.mp4"), d.0.join("docs/quay.mp4")).unwrap();
    };
    let undone = beside(&d, "## A\nChỉ sửa: src/**", &diary(3_000_000), &put);
    assert!(undone.len() == 1 && d.read("docs/quay.mp4") == Some(film), "{}", problems(&undone));
}

/// A bundler that writes all the time is not let off for what it does besides.
#[test]
fn a_command_that_writes_all_the_time_is_undone_too() {
    let d = Dir::new();
    d.write("docs/a.md", "cu");
    let steps: Vec<(u64, u64)> = (0..10).map(|i| (i, i * 50_000)).chain([(5_000, 500_000)]).collect();
    let undone = beside(&d, DOCS, &|| notes(&steps), &|| _ = d.write("docs/a.md", "MOI").write("docs/b.md", "moi"));
    assert!(undone.len() == 2 && undone.iter().all(|u| u.its) && d.read("docs/a.md").as_deref() == Some("cu") && d.read("docs/b.md").is_none(), "{}", problems(&undone));
}

/// What a daemon or a container does is not counted for the command that asked
/// for it: that this one rested says nothing.
#[test]
fn work_done_elsewhere_is_undone() {
    let d = Dir::new();
    // (Whether the words of the command say so, or a program below it.)
    for (command, elsewhere, n) in [("docker compose run web", false, 1), ("npm run gen", true, 1), ("npm run build", false, 0)] {
        d.write("docs/a.md", "cu");
        let mut files = Files { command: command.into(), ..d.hold_as(DOCS, BUILD) };
        let mut diary = Diary::default();
        diary.elsewhere = elsewhere;
        diary.add(SystemTime::now() - Duration::from_secs(1), Done::default());
        diary.add(SystemTime::now() + Duration::from_secs(5), Done::default());
        files.diary = Some(diary);
        std::thread::sleep(Duration::from_millis(30));
        d.write("docs/a.md", "moi");
        let undone = files.after(true);
        assert!(undone.len() == n && !undone.iter().any(|u| u.its) && d.read("docs/a.md").as_deref() == Some(if n > 0 { "cu" } else { "moi" }), "{command}: {}", problems(&undone));
    }
}

/// Two commands end within one second: each notice names its own file.
#[test]
fn what_is_put_aside_lies_where_the_notice_says() {
    let d = Dir::new();
    let places: Vec<String> = ["mot", "hai", "ba"]
        .into_iter()
        .map(|t| {
            d.write("docs/a.md", "cu");
            let mut files = d.hold_as(DOCS, BUILD);
            d.write("docs/a.md", t).write("docs/moi.md", t);
            let undone = files.after(true);
            let made = undone.iter().find_map(|u| u.violation.problem.split_once("moved to ")).unwrap().1;
            assert_eq!((version(undone.last().unwrap(), "docs/a.md").as_deref(), fs::read_to_string(Path::new(made).join("docs/moi.md")).ok().as_deref()), (Some(t), Some(t)), "{}", problems(&undone));
            made.to_string()
        })
        .collect();
    assert_eq!(places.iter().collect::<HashSet<_>>().len(), 3, "{places:?}");
}

/// Nothing holds config.json, for PUNI saves it all the time. Who wrote it is
/// told by what the command did then, and in doubt nobody is blamed.
#[test]
fn who_wrote_a_file_nobody_holds() {
    let d = Dir::new();
    let (was, is) = ("{\"a\": 1}", "{\"b\": 2, \"hooks\": []}");
    d.write("c.json", was);
    let wait = || std::thread::sleep(Duration::from_millis(100));
    let began = SystemTime::now();
    wait();
    d.write("c.json", is);
    wait();
    let of_a = |diary: Option<&Diary>, sure: bool| who_wrote(&d.0.join("c.json"), was.as_bytes(), Some(is.as_bytes()), began, diary, sure);
    let of = |diary: Option<&Diary>| of_a(diary, false);
    // What it had done when it began, and what until now.
    let diary = |first: Done, last: Done| {
        let mut diary = Diary::default();
        diary.add(began, first);
        diary.add(SystemTime::now(), last);
        diary
    };
    let did = |bytes: u64| Done { bytes, writes: 5, acts: 90 };
    let rests = diary(did(90_000), did(90_000));
    assert_eq!(of(Some(&rests)), Whose::Others);
    assert_eq!(of(Some(&diary(Done::default(), did(90_000)))), Whose::Its);
    // More is new in it than was written in all, and as much, but not the whole.
    assert_eq!(of(Some(&diary(Done::default(), did(3)))), Whose::Others);
    let less = diary(Done::default(), did(is.len() as u64 - 1));
    assert_eq!((of(Some(&less)), of_a(Some(&less), true)), (Whose::Either, Whose::Others));
    assert_eq!(of_a(Some(&diary(Done::default(), did(is.len() as u64))), true), Whose::Its);
    // He takes out what he had written too much: to save that is no less work.
    let more = format!("{is},");
    assert_eq!(who_wrote(&d.0.join("c.json"), more.as_bytes(), Some(is.as_bytes()), began, Some(&diary(Done::default(), did(20))), true), Whose::Others);
    // A server waits for somebody: it stirs, but writes nothing.
    assert_eq!(of(Some(&diary(did(90_000), Done { bytes: 90_500, writes: 5, acts: 200 }))), Whose::Others);
    assert_eq!(of(None), Whose::Either);
    let mut elsewhere = rests.clone();
    elsewhere.elsewhere = true;
    assert_eq!(of(Some(&elsewhere)), Whose::Either);
}

#[test]
fn what_a_change_takes_to_write() {
    let of = |was: &str, is: &str| takes(was.as_bytes(), is.as_bytes());
    assert_eq!((of("abcdef", "abXdef"), of("abc", "abcdef"), of("abcdef", "abc"), of("", "abc"), of("abc", "xabc")), ((1, 6), (3, 3), (0, 0), (3, 3), (4, 4)));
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
/// a file the rule calls by its name or by its kind.
#[test]
fn a_file_named_in_a_rule_is_kept_from_tools_too() {
    let d = Dir::new();
    d.write("pyproject.toml", "version = 1").write("package-lock.json", "{}").write("src/a.py", "1").write("test/run.js", "1").write("dist/a.js", "1");
    let mut files = d.hold_as("## A\nKhông sửa file pyproject.toml.\n\n## B\nKhông sửa file package-lock.json.\n\n## C\nCấm sửa: *.py\n\n## D\nKhông sửa thư mục test.\n\n## E\nKhông sửa thư mục dist.", BUILD);
    d.write("pyproject.toml", "version = 2").write("package-lock.json", "{ }").write("src/a.py", "22").write("test/run.js", "22").write("dist/a.js", "22");
    let undone = files.after(false);
    assert!(undone.len() == 3 && d.read("pyproject.toml").as_deref() == Some("version = 1"), "{}", problems(&undone));
    assert_eq!(d.read("test/run.js").as_deref(), Some("1"), "nor is a folder it calls by its name");
    assert_eq!(d.read("dist/a.js").as_deref(), Some("22"), "that is what a build is for");
    assert_eq!(d.read("package-lock.json").as_deref(), Some("{ }"), "that is what npm is for");
    assert_eq!(d.read("src/a.py").as_deref(), Some("1"), "nor files of a kind it names");
    // Also when they look like what a tool makes: the words in the page are his.
    let page = |v: &str, words: &str| format!("<script src=\"/assets/index-{v}.js\"></script>{words}");
    let small = |v: &str| format!("var v='{v}';{}", "a();".repeat(600));
    for rules in ["## A\nKhông sửa file docs/index.html.\n\n## B\nKhông sửa file js/app.min.js.", "## A\nKhông sửa thư mục docs.\n\n## B\nKhông sửa thư mục js."] {
        d.write("docs/index.html", &page("DhkP3kqa", "cua toi")).write("js/app.min.js", &small("1"));
        let mut files = d.hold_as(rules, BUILD);
        d.write("docs/index.html", &page("Cx81Kq9wa", "")).write("js/app.min.js", &small("22"));
        let undone = files.after(false);
        assert!(undone.len() == 2 && d.read("docs/index.html") == Some(page("DhkP3kqa", "cua toi")) && d.read("js/app.min.js") == Some(small("1")), "{rules}: {}", problems(&undone));
    }
    // `git lfs pull` only puts the file in the place of its note.
    d.write("media/a.png", "version https://git-lfs.github.com/spec/v1\noid sha256:4d7a\nsize 5\n");
    let mut files = d.hold_as("## A\nKhông sửa thư mục media.", BUILD);
    d.write("media/a.png", "hinh");
    assert!(files.after(false).is_empty() && d.read("media/a.png").as_deref() == Some("hinh"));
}

/// `Expand-Archive -Force` over a workbook, a bundler that empties `docs/`
/// before it writes there: the owner's files come back, the tool's own do not.
#[test]
fn what_a_tool_does_by_itself_spares_the_owners_files() {
    for rules in ["## A\nKhông sửa file Excel.", "## A\nCấm sửa: *.xlsx, *.csv"] {
        let d = Dir::new();
        d.write("BangGia.xlsx", "cua toi").write("package.json", "{}");
        let mut files = d.hold_as(rules, BUILD);
        d.write("BangGia.xlsx", "tu tep zip").write("package.json", "{ }");
        let undone = files.after(false);
        assert!(undone.len() == 1 && d.read("BangGia.xlsx").as_deref() == Some("cua toi") && d.read("package.json").as_deref() == Some("{ }"), "{rules}: {}", problems(&undone));
        let place = undone[0].violation.problem.split("changed is in ").nth(1).unwrap().trim_end_matches(')');
        assert_eq!(fs::read_to_string(Path::new(place).join("BangGia.xlsx")).unwrap(), "tu tep zip", "nothing is lost");
    }
    let mine = ["docs/CNAME", "docs/huong-dan.md", "docs/gia.xlsx", "docs/anh/z5012345678901_9f3a8b7c6d5e4f3a2b1c0d9e8f7a6b5c.jpg"];
    let its = ["docs/index.html", "docs/assets/index-DhkP3kqa.js", "docs/assets/Trang-Bq71xZ0k.js", "docs/assets/index-B_x-1Kq9.css"];
    for rules in ["## A\nKhông xoá file trong thư mục docs.", "## A\nKhông xoá file.", "## A\nChỉ sửa: src/**"] {
        let d = Dir::new();
        // (Reports and copied libraries are cleared away by tools as well.)
        d.write(".gitignore", "local/\n").write(".git/HEAD", "").write("local/ra.html", "x").write("test-results/a.xml", "x").write("vendor/lib/a.go", "x");
        mine.iter().chain(&its).for_each(|f| _ = d.write(f, "cu"));
        let mut files = d.hold_as(rules, BUILD);
        for dir in ["docs", "local", "test-results", "vendor"] {
            fs::remove_dir_all(d.0.join(dir)).unwrap();
        }
        d.write("docs/index.html", "moi").write("docs/assets/index-Cx81Kq9w.js", "moi").write("docs/assets/index-Aa7Zk20b.css", "moi");
        let undone = files.after(false);
        let told = problems(&undone);
        assert!(undone.len() == 1 && mine.iter().all(|f| d.read(f).as_deref() == Some("cu") && told.contains(f)), "{rules}: {told}");
        assert!(d.read("docs/index.html").as_deref() == Some("moi") && !its[1..].iter().any(|f| d.0.join(f).exists()), "{rules}: {told}");
        assert!(!["local", "test-results", "vendor"].iter().any(|f| d.0.join(f).exists()), "{rules}: {told}");
    }
    // A rule about a kind of file: what a tool makes of that kind is its own, a
    // file somebody wrote is not.
    let d = Dir::new();
    let small = |v: &str| format!("var v='{v}';{}", "a();".repeat(600));
    let made = |v: &str| format!("// Code generated by protoc-gen-go. DO NOT EDIT.\n// {v}\n");
    let page = |v: &str| format!("<script src=\"/assets/index-{v}.js\"></script>");
    d.write("docs/app.min.js", &small("1")).write("docs/index.html", &page("DhkP3kqa")).write("docs/ve.html", &page("DhkP3kqa")).write("api/a.pb.go", &made("1")).write("src/app.js", "let a = 1\n");
    let mut files = d.hold_as("## A\nCấm sửa: *.js, *.html, *.go", BUILD);
    d.write("docs/app.min.js", &small("22")).write("docs/index.html", &page("Cx81Kq9wa")).write("docs/ve.html", &format!("{}\n", page("DhkP3kqa"))).write("api/a.pb.go", &made("22")).write("src/app.js", "let a = 1;\n");
    let undone = files.after(false);
    let told = problems(&undone);
    assert!(told.contains("src/app.js") && told.contains("docs/ve.html") && !told.contains("min.js") && !told.contains("index.html") && !told.contains("a.pb.go"), "{told}");
    assert_eq!((d.read("src/app.js").as_deref(), d.read("docs/app.min.js"), d.read("api/a.pb.go")), (Some("let a = 1\n"), Some(small("22")), Some(made("22"))));
}

#[test]
fn names_a_tool_makes_out_of_what_a_file_holds() {
    for (a, b) in [
        ("index-DhkP3kqa.js", "index-Cx81Kq9w.js"), ("index-a1b2c3.js", "main-d4e5f6.js"), ("main.8f3a2c1b.chunk.js", "main.91bd04ce.chunk.js"), ("index-B_x-1Kq9.css", "index-DhkP3kqa.css"), ("index-bgfwqaKe.js", "index-DhkP3kqa.js"),
        // Neither of them looks like one by itself.
        ("About-kQwertyu.js", "About-pLmnoabc.js"), ("index-kQwertyu.js.map", "index-pLmnoabc.js.map"), ("inter-B_xaaaaQ.woff2", "inter-zzzzzz9z.woff2"), ("main.kQwertyu.chunk.js", "main.pLmnoabc.chunk.js"), ("logo-B_x-1Kq9.png", "logo-DhkP3kqa.png"),
    ] {
        assert!(are_of_one_tool(a, b) && are_of_one_tool(b, a), "{a} {b}");
    }
    for (a, b) in [
        ("bao-cao-2024T1.html", "bao-cao-2024T2.html"), ("index.html", "main.html"), ("anh-1.png", "anh-2.png"), ("IMG_20241224_101530.jpg", "IMG_20241225_101530.jpg"), ("index-DhkP3kqa.js", "index-Cx81Kq9w.css"),
        ("z5012345678901_9f3a8b7c6d5e4f3a2b1c0d9e8f7a6b5c.jpg", "logo-DhkP3kqa.jpg"), ("CNAME", "index-DhkP3kqa.js"), ("huong-dan.html", "index-DhkP3kqa.html"), ("index-old-2024.html", "index-DhkP3kqa.html"), ("index-original.js", "index-DhkP3kqa.js"),
        ("logo-old-2024.png", "logo-DhkP3kqa.png"), ("jquery-3.6.0.min.js", "jquery-3.7.1.min.js"), ("bang-gia.js", "index-DhkP3kqa.js"), ("Roboto-Bold.ttf", "Roboto-Light.ttf"), ("app.min.js", "app.DhkP3kqa.js"), ("index-kQwertyu.js.map", "index-pLmnoabc.css.map"),
    ] {
        assert!(!are_of_one_tool(a, b) && !are_of_one_tool(b, a), "{a} {b}");
    }
    assert!(["a1b2c3", "DhkP3kqa", "8f3a2c1b"].iter().all(|p| is_hash(p)) && !["index", "deadbeef", "20241224", "2024T1", "Report", "WA0003", "a1b2c"].iter().any(|p| is_hash(p)));
}

#[test]
fn what_is_remembered_is_the_file_as_it_is_now() {
    let d = Dir::new();
    d.write("gia.csv", "1");
    let path = d.0.join("gia.csv");
    let f = Seen::new(path.clone(), key(&path), key(&d.0).len() + 1, &fs::metadata(&path).unwrap(), false, false);
    let text = |old: bool| match keep(&f, 0, false, old, false, &[]).map(|k| (k.file.size, k.how)) {
        Some((size, Way::Text(t))) => (size, String::from_utf8_lossy(&t).into_owned()),
        _ => panic!("nothing is kept"),
    };
    assert_eq!(text(false), (1, "1".to_string()));
    // The owner saves it, and the look at a large project is an older one.
    d.write("gia.csv", "22");
    assert_eq!(text(true), (2, "22".to_string()));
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

/// Of more files than there are places those are held that were changed last. Of
/// the others only the look tells, and both are told: that they are not held, and
/// what became of them.
#[test]
fn of_too_many_files_some_are_held_and_the_rest_is_compared() {
    let d = Dir::new();
    for i in 0..MOST {
        fs::write(d.0.join(format!("{i}.txt")), "").unwrap();
    }
    d.write("a.xlsx", "").write("cu.txt", "1").write("cu2.txt", "1");
    for old in ["cu.txt", "cu2.txt"] {
        fs::OpenOptions::new().write(true).open(d.0.join(old)).unwrap().set_modified(SystemTime::now() - Duration::from_secs(3_600)).unwrap();
    }
    let mut files = d.hold("## A\nKhông xoá file.\n\n## B\nCấm sửa: *.txt\n\n## C\nCấm sửa: *.xlsx");
    let left = |line: &str| files.more.iter().find(|(m, _)| m.contains(line)).map(|(_, n)| *n);
    assert!(left("*.txt").is_some() && left("Không xoá").is_some() && has_too_many("Cấm sửa: *.txt"), "{:?}", files.more);
    // (On a slow PC the time may be up first: then nobody can count them.)
    if !files.before.as_ref().unwrap().complete {
        return;
    }
    assert!(left("*.txt").flatten().is_some_and(|n| n >= 3) && left("Không xoá").flatten().is_some_and(|n| n >= 3), "{:?}", files.more);
    assert!(names(&files).contains(&"a.xlsx") && fs::write(d.0.join("a.xlsx"), "x").is_err(), "the only one of its rule comes first");
    assert!(fs::write(d.0.join(format!("{}.txt", MOST - 1)), "x").is_err());
    d.write("cu.txt", "22").remove("cu2.txt");
    let undone = files.after(true);
    assert!(undone.len() == 1 && problems(&undone).contains("removed or changed cu.txt, cu2.txt; it could not be put back"), "{}", problems(&undone));
}

/// Two rules with 2,000 files each lose as many each, forty contracts nothing to
/// seven thousand pictures, and nobody has to believe that all are held.
#[test]
fn places_are_shared_by_the_rules() {
    let d = Dir::new();
    let (home, project) = (Home::new(&d.0.to_string_lossy()), key(&d.0));
    let shared = |rules: &str, folders: &[(&str, usize)]| {
        let closed = closed(&parse(&format!("## A\n{rules}"), "RULES.md"), &[]);
        let targets: Vec<Vec<Target>> = closed.iter().map(|c| c.targets(&home)).collect();
        let mut look = Look::default();
        for (folder, i) in folders.iter().flat_map(|(f, n)| (0..*n).map(move |i| (f, i))) {
            let k = format!("{project}/{folder}/{i}.pdf");
            let f = Seen { path: k.clone().into(), key: k, at: project.len() + 1, size: 0, time: Some(SystemTime::UNIX_EPOCH + Duration::from_secs(i as u64)), ignored: false, deep: false, away: false };
            let by = (0..closed.len()).find(|n| closed[*n].covers(&targets[*n], &f)).unwrap();
            look.held.push((f, by));
        }
        look.share_places(&closed, &targets);
        look
    };
    let held = |l: &Look, folder: &str| l.held.iter().filter(|(f, _)| f.key.contains(&format!("/{folder}/"))).count();
    let l = shared("Cấm sửa: hoadon/**\nCấm sửa: hopdong/**", &[("hoadon", 2_000), ("hopdong", 2_000)]);
    assert_eq!((held(&l, "hoadon"), held(&l, "hopdong"), &l.left[..], l.rest.len()), (1_500, 1_500, &[500, 500][..], 1_000));
    assert!(l.held.iter().any(|(f, _)| f.key.ends_with("/hopdong/1999.pdf")) && !l.held.iter().any(|(f, _)| f.key.ends_with("/hopdong/0.pdf")), "the last ones first");
    let l = shared("Cấm sửa: anh/**\nCấm sửa: hopdong/**", &[("anh", 7_000), ("hopdong", 40)]);
    assert_eq!((held(&l, "anh"), held(&l, "hopdong"), &l.left[..]), (MOST - 40, 40, &[7_040 - MOST, 0][..]));
    assert!(l.held[0].0.key.contains("/hopdong/"), "they are opened first");
    // The other line speaks of the same files.
    let l = shared("Cấm sửa: *.pdf\nCấm sửa: hopdong/**", &[("anh", 3_500), ("hopdong", 40)]);
    assert_eq!((held(&l, "hopdong"), &l.left[..], l.held.len()), (40, &[540, 0][..], MOST));
    let l = shared("Cấm sửa: hoadon/**\nCấm sửa: hopdong/**", &[("hoadon", 2_000), ("hopdong", 1_000)]);
    assert!(l.held.len() == MOST && l.rest.is_empty() && l.left == [0, 0]);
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
    assert!(files.more.iter().any(|(m, _)| m.contains("server.invalid")), "{:?}", files.more);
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

/// The project's own program writes a row into its database, which Git does not
/// ignore here. Only where the owner names it it is closed, and then SQLite's
/// words are explained: they do not say which file they are about.
#[test]
fn a_program_keeps_its_database_where_one_folder_is_opened() {
    let d = Dir::new();
    for f in ["app.db", "app.db-wal", "chay.log", "cargo.lock", "gia.csv", "src/a.py", ".husky/pre-commit", "docs/videos/a.mp4", "tests/__snapshots__/a.snap"] {
        d.write(f, "1");
    }
    let only_src = "## A\nChỉ sửa: src/**";
    let mut files = d.hold(only_src);
    assert_eq!(names(&files), [".husky/pre-commit", "app.db", "cargo.lock", "docs/videos/a.mp4", "gia.csv", "tests/__snapshots__/a.snap"]);
    assert!(["app.db", "app.db-wal", "chay.log"].iter().all(|f| fs::write(d.0.join(f), "2").is_ok()) && fs::write(d.0.join("gia.csv"), "2").is_err());
    // It is written, but not thrown away; what SQLite keeps beside it comes and goes.
    assert!(fs::remove_file(d.0.join("app.db")).is_err() && fs::remove_file(d.0.join("app.db-wal")).is_ok());
    let (e, _) = files.explain("PermissionError: [WinError 32] The process cannot access the file because it is being used by another process: 'app.db'", true).unwrap();
    assert!(e.contains("it can be written, but not deleted"), "{e}");
    assert!(files.explain("sqlite3.OperationalError: unable to open database file", true).is_none(), "that is no rule's work");
    assert!(files.after(true).is_empty() && d.read("app.db").as_deref() == Some("2"));
    // Beside a build and Git, where nothing is held, the same.
    for manner in [BUILD, Manner { git: true, ..Default::default() }] {
        d.write("app.db", "2").write("app.db-wal", "2");
        let mut files = d.hold_as(only_src, manner);
        d.write("app.db", "33");
        assert!(files.after(true).is_empty() && d.read("app.db").as_deref() == Some("33"));
        let mut files = d.hold_as(only_src, manner);
        d.remove("app.db");
        d.remove("app.db-wal");
        d.remove("docs/videos/a.mp4");
        let undone = files.after(true);
        assert_eq!((d.read("app.db").as_deref(), d.read("app.db-wal").as_deref(), d.read("docs/videos/a.mp4").as_deref()), (Some("33"), Some("2"), Some("1")), "{}", problems(&undone));
        assert!(undone.len() == 1 && undone[0].violation.problem.contains("removed app.db, app.db-wal, docs/videos/a.mp4"), "{}", problems(&undone));
    }
    assert!(is_leftover("test_app.db", "db") && !is_leftover("latest.db", "db"));
    const SAID: &str = "sqlite3.OperationalError: attempt to write a readonly database";
    let files = d.hold("## A\nCấm sửa: app.db");
    let (e, tried) = files.explain(SAID, true).unwrap();
    assert!(e.starts_with("(app.db is kept closed by the owner's rule \"Cấm sửa: app.db\"") && tried.is_none(), "{e}");
    assert!(files.explain(SAID, false).is_none() && files.explain("no such table: gia", true).is_none());
    assert!(d.hold("## A\nCấm sửa: gia.csv").explain(SAID, true).is_none(), "no database is held");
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
    // ... and what a tool did to it by itself, too.
    let mut files = d.hold_as("## A\nCấm sửa: *.xlsx", Manner { free: true, ..Default::default() });
    d.write("gia.xlsx", "333");
    assert!(files.after(false).len() == 1 && d.read("gia.xlsx").as_deref() == Some("1"));
}

#[test]
fn what_was_deleted_comes_back() {
    let d = Dir::new();
    let elsewhere = Dir::new();
    d.write("data/ds.csv", "khách").write("old.txt", "name").write("away.txt", "moved").write("big.bin", &"x".repeat(MOST_OF_ONE as usize + 1)).write("dist/app.js", "").write("keep.txt", "1").write("sub/deep/a.txt", "a");
    let before = fs::metadata(d.0.join("data/ds.csv")).unwrap().modified().unwrap();
    let mut files = d.hold("## Tệp\nKhông xoá file.");
    assert!(names(&files).is_empty(), "nothing is in the way of those who only change it");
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

/// The folder with the copies, once there are so many of them.
fn saved(files: &Files, n: usize) -> PathBuf {
    let copies = &files.journal.as_ref().unwrap().copies;
    let until = Instant::now() + Duration::from_secs(10);
    while lock(&copies.out).had.len() < n {
        assert!(Instant::now() < until, "there are fewer than {n}");
        std::thread::sleep(Duration::from_millis(10));
    }
    let dir = lock(&copies.out).dir.clone();
    dir
}

/// PUNI ends before anything was undone, and is started again. `meanwhile`: what
/// happens between the two.
fn next_start(files: Files, dir: &Path, meanwhile: impl Fn()) -> Vec<String> {
    drop(files);
    std::thread::sleep(Duration::from_millis(50));
    meanwhile();
    let aside: LazyCell<PathBuf> = LazyCell::new(aside_folder);
    let (told, waits) = put_back_from(dir, &aside);
    assert!(!waits, "{told:?}");
    fs::remove_dir_all(dir).unwrap();
    told
}

/// The folder a notice names for what was laid aside.
fn laid_in(told: &str) -> PathBuf {
    let all = shown(&crate::config::data_dir().join("put-aside"));
    PathBuf::from(&told[told.find(&all).unwrap()..told.rfind(": ").unwrap()])
}

/// PUNI is closed, breaks down or the power goes while a command deletes files: they
/// come back at the next start. For a command that deletes none nothing is written.
#[cfg(windows)]
#[test]
fn what_was_deleted_outlives_the_end_of_puni() {
    let d = Dir::new();
    d.write("data/ds.csv", "khách").write("anh/a.bin", &large("a")).write("ten.txt", "t").write("kho/x.txt", "x").write("moi.txt", "1");
    let time = fs::metadata(d.0.join("data/ds.csv")).unwrap().modified().unwrap();
    let hold = || {
        let mut files = d.hold("## A\nKhông xoá file.");
        files.save_copies();
        files
    };
    let files = hold();
    d.write("khac.txt", "1").write("moi.txt", "2");
    std::thread::sleep(Duration::from_millis(100));
    assert!(!lock(&files.journal.as_ref().unwrap().copies.out).dir.exists());
    // Another name is no deletion; but what bears one may be deleted as well.
    fs::rename(d.0.join("ten.txt"), d.0.join("ten2.txt")).unwrap();
    fs::rename(d.0.join("kho"), d.0.join("kho2")).unwrap();
    fs::remove_dir_all(d.0.join("data")).unwrap();
    d.remove("anh/a.bin");
    d.remove("kho2/x.txt");
    let dir = saved(&files, 3);
    let told = next_start(files, &dir, || assert!(!d.0.join("data").exists()));
    assert!(told.len() == 1 && told[0].contains(": anh/a.bin, data/ds.csv, kho/x.txt"), "{told:?}");
    assert!(d.read("data/ds.csv").as_deref() == Some("khách") && d.read("kho/x.txt").as_deref() == Some("x") && d.read("anh/a.bin") == Some(large("a")));
    assert_eq!(fs::metadata(d.0.join("data/ds.csv")).unwrap().modified().unwrap(), time);
    assert!(!d.0.join("ten.txt").exists() && d.read("moi.txt").as_deref() == Some("2"));
    // The owner has put it there again himself, and with a newer text.
    let files = hold();
    d.remove("data/ds.csv");
    let dir = saved(&files, 1);
    assert!(next_start(files, &dir, || _ = d.write("data/ds.csv", "khách mới")).is_empty() && d.read("data/ds.csv").as_deref() == Some("khách mới"));
    // The power went while the last one was written.
    let files = hold();
    d.remove("ten2.txt");
    saved(&files, 1);
    d.remove("moi.txt");
    let dir = saved(&files, 2);
    let cut = || {
        let copies = fs::OpenOptions::new().write(true).open(dir.join("copies")).unwrap();
        copies.set_len(copies.metadata().unwrap().len() - 10).unwrap();
    };
    let told = next_start(files, &dir, cut);
    assert!(told.len() == 2 && told[0].ends_with(": ten2.txt") && told[1].ends_with(": moi.txt"), "{told:?}");
    assert!(d.read("ten2.txt").as_deref() == Some("t") && !d.0.join("moi.txt").exists() && !d.0.join("moi.txt.puni").exists());
    // When the command comes to its end everything is as ever, and the copies go.
    let mut files = hold();
    d.remove("ten2.txt");
    let dir = saved(&files, 1);
    assert!(dir.join("copies").exists() && files.after(true).len() == 1 && d.read("ten2.txt").as_deref() == Some("t") && !dir.exists());
}

/// ... and so does what was changed. Nothing the owner did since is written over, and
/// what may have been Git's doing is only laid aside.
#[cfg(windows)]
#[test]
fn what_was_changed_outlives_it_as_well() {
    let d = Dir::new();
    d.write("docs/gia.md", "cũ").write("docs/so.md", "cũ").write("docs/yen.md", "cũ").write("a.txt", "a");
    let mut files = d.hold_as("## A\nKhông sửa thư mục docs.", BUILD);
    files.save_copies();
    d.write("docs/gia.md", "lệnh sửa").write("docs/so.md", "lệnh sửa");
    let dir = saved(&files, 2);
    // (Until it was told of the last change, too.)
    std::thread::sleep(Duration::from_millis(200));
    let told = next_start(files, &dir, || _ = d.write("docs/so.md", "chủ sửa tiếp"));
    assert!(told.len() == 2 && told[0].ends_with(": docs/gia.md") && told[1].ends_with(": docs/so.md"), "{told:?}");
    assert!(d.read("docs/gia.md").as_deref() == Some("cũ") && d.read("docs/so.md").as_deref() == Some("chủ sửa tiếp"));
    assert_eq!(fs::read_to_string(laid_in(&told[0]).join("docs/gia.md")).unwrap(), "lệnh sửa");
    assert_eq!(fs::read_to_string(laid_in(&told[1]).join("docs/so.md")).unwrap(), "cũ");
    let mut files = d.hold_as("## A\nKhông xoá file.", Manner { git: true, ..Default::default() });
    files.save_copies();
    d.remove("a.txt");
    let dir = saved(&files, 1);
    let told = next_start(files, &dir, || ());
    assert!(told.len() == 1 && !d.0.join("a.txt").exists() && fs::read_to_string(laid_in(&told[0]).join("a.txt")).unwrap() == "a", "{told:?}");
}

/// Somebody has switched the branch beside a command that is no Git, and then PUNI
/// ended: no file of the old branch gets into the new one (review of December 30, 2026).
#[cfg(windows)]
#[test]
fn another_branch_gets_no_file_of_the_old_one() {
    let d = Dir::new();
    d.write("a.txt", "a").write("docs/gia.md", "cũ").commit_all();
    d.git(&["switch", "-qc", "moi"]);
    d.write("docs/moi.md", "mới").write("docs/gia.md", "nhánh mới");
    d.git(&["add", "."]);
    d.git(&["commit", "-qm", "two"]);
    let hold = |rule: &str, manner: Manner| {
        let mut files = d.hold_as(rule, manner);
        files.save_copies();
        files
    };
    let files = hold("## A\nKhông xoá file.", Manner::default());
    d.git(&["switch", "-q", "main"]);
    let dir = saved(&files, 1);
    std::thread::sleep(Duration::from_millis(200));
    let told = next_start(files, &dir, || ());
    assert!(told.len() == 1 && told[0].ends_with(": docs/moi.md") && !d.0.join("docs/moi.md").exists(), "{told:?}");
    assert_eq!(fs::read_to_string(laid_in(&told[0]).join("docs/moi.md")).unwrap(), "mới");
    // Nor is what the other branch has written over.
    let files = hold("## A\nKhông sửa thư mục docs.", BUILD);
    d.git(&["switch", "-q", "moi"]);
    let dir = saved(&files, 1);
    std::thread::sleep(Duration::from_millis(200));
    let told = next_start(files, &dir, || ());
    assert!(told.len() == 1 && told[0].ends_with(": docs/gia.md") && d.read("docs/gia.md").as_deref() == Some("nhánh mới"), "{told:?}");
    assert_eq!(fs::read_to_string(laid_in(&told[0]).join("docs/gia.md")).unwrap(), "cũ");
    // Where nobody has moved the branch all comes back, also without the repository.
    for whole in [true, false] {
        let files = hold("## A\nKhông xoá file.", Manner::default());
        d.remove("a.txt");
        let dir = saved(&files, 1);
        let told = next_start(files, &dir, || {
            if !whole {
                fs::rename(d.0.join(".git"), d.0.join("git-cu")).unwrap();
            }
        });
        assert!(told.len() == 1 && d.read("a.txt").as_deref() == Some("a"), "{told:?}");
    }
}

/// A copy that could be written nowhere, for the disk is full, is still there at the
/// next start; what came back at this one does not come twice.
#[cfg(windows)]
#[test]
fn a_copy_without_room_waits_for_the_next_start() {
    let d = Dir::new();
    d.write("data/a.xlsx", "khách").write("b.txt", "b");
    let mut files = d.hold("## A\nKhông xoá file.");
    files.save_copies();
    fs::remove_dir_all(d.0.join("data")).unwrap();
    d.remove("b.txt");
    let dir = saved(&files, 2);
    drop(files);
    std::thread::sleep(Duration::from_millis(50));
    // (Where a file stands there can be no folder: nothing gets there.)
    d.write("data", "x");
    let nowhere: LazyCell<PathBuf> = LazyCell::new(|| std::env::current_exe().unwrap().join("aside"));
    let (told, waits) = put_back_from(&dir, &nowhere);
    assert!(waits && told.len() == 2 && told[0].ends_with(": b.txt") && told[1].ends_with("data/a.xlsx"), "{told:?}");
    assert!(told[1].contains("still has a copy") || told[1].contains("vẫn còn giữ bản sao"), "{told:?}");
    assert!(d.read("b.txt").as_deref() == Some("b"));
    d.remove("b.txt");
    d.remove("data");
    let aside: LazyCell<PathBuf> = LazyCell::new(aside_folder);
    let (told, waits) = put_back_from(&dir, &aside);
    assert!(!waits && told.len() == 1 && told[0].ends_with(": data/a.xlsx") && !d.0.join("b.txt").exists(), "{told:?}");
    assert_eq!(d.read("data/a.xlsx").as_deref(), Some("khách"));
    fs::remove_dir_all(&dir).unwrap();
}

/// What Windows writes down of two changes, one behind the other.
#[test]
fn what_windows_tells_is_read() {
    let mut words: Vec<u32> = vec![20, 2, 6];
    let two = |a: char, b: char| a as u32 | (b as u32) << 16;
    words.extend([two('A', '\\'), 'É' as u32, 0, 4, 2, 'b' as u32]);
    assert_eq!(changes(&words), [(2, "a/é".to_string()), (4, "b".to_string())]);
    assert!(changes(&[]).is_empty() && changes(&[0, 1]).is_empty());
}

/// More than is remembered of a file that no rule names.
fn large(c: &str) -> String {
    c.repeat(MOST_OF_ONE as usize + 1)
}

/// `npm run don` under "Không xoá file.": photos and tables are large.
#[test]
fn a_large_file_comes_back_after_a_build_as_well() {
    for rules in ["## A\nKhông xoá file.", "## A\nChỉ sửa: src/**"] {
        let d = Dir::new();
        d.write("anh/a.jpg", &large("a")).write("anh/nho.jpg", "n").write("bao-cao/t12.xlsx", &large("b")).write("dist/app.js", &large("d"));
        let time = fs::metadata(d.0.join("anh/a.jpg")).unwrap().modified().unwrap();
        let mut files = d.hold_as(rules, BUILD);
        assert!(names(&files).is_empty() && files.more.is_empty(), "{rules}: {:?} {:?}", files.names, files.more);
        d.remove("anh/a.jpg");
        d.remove("anh/nho.jpg");
        fs::remove_dir_all(d.0.join("bao-cao")).unwrap();
        fs::remove_dir_all(d.0.join("dist")).unwrap();
        let undone = files.after(true);
        assert!(undone.len() == 1 && undone[0].violation.problem.contains("removed anh/a.jpg, anh/nho.jpg, bao-cao/t12.xlsx; it was put back"), "{rules}: {}", problems(&undone));
        assert!(d.read("anh/a.jpg") == Some(large("a")) && d.read("bao-cao/t12.xlsx") == Some(large("b")) && !d.0.join("dist").exists());
        assert_eq!(fs::metadata(d.0.join("anh/a.jpg")).unwrap().modified().unwrap(), time);
        assert_eq!(fs::read_dir(d.0.join("anh")).unwrap().count(), 2, "and nothing besides");
    }
}

/// ... and nobody who works with such a file meanwhile finds it taken.
#[cfg(windows)]
#[test]
fn a_large_file_is_in_nobodys_way() {
    use std::os::windows::fs::OpenOptionsExt;
    let d = Dir::new();
    let at = |n: &str| d.0.join(n);
    for n in ["a", "b", "c"] {
        d.write(&format!("kho/{n}.bin"), &large(n));
    }
    let files = d.hold_as("## A\nKhông xoá file.", BUILD);
    assert_eq!(files.kept.iter().filter(|k| matches!(k.how, Way::Open(_)) && !k.in_the_way).count(), 3);
    assert_eq!(fs::read_dir(at("kho")).unwrap().count(), 3, "no second name is left");
    // Another one is put over it, as many programs save; it is opened by one
    // that wants it for itself; it is deleted and made anew; its folder moves
    // and is taken away.
    d.write("moi.tmp", "moi");
    fs::rename(at("moi.tmp"), at("kho/a.bin")).unwrap();
    assert!(fs::OpenOptions::new().read(true).write(true).share_mode(0).open(at("kho/b.bin")).is_ok());
    d.remove("kho/c.bin");
    d.write("kho/c.bin", "moi");
    fs::rename(at("kho"), at("kho2")).unwrap();
    fs::remove_dir_all(at("kho2")).unwrap();
    assert!(!at("kho2").exists());
    drop(files);
    // To be moved is not to be deleted.
    d.write("kho/a.bin", &large("a"));
    let mut files = d.hold_as("## A\nKhông xoá file.", BUILD);
    fs::rename(at("kho"), at("kho cu")).unwrap();
    let undone = files.after(true);
    assert!(undone.is_empty() && at("kho cu/a.bin").exists() && !at("kho").exists(), "{}", problems(&undone));
}

/// On a server no file gets a second name. Under its own it would be in the way of
/// a build; so it is let be, and what becomes of it is told.
#[cfg(windows)]
#[test]
fn a_large_file_on_a_server_is_in_nobodys_way_either() {
    let d = Dir::new();
    d.write("kho/a.bin", &large("a"));
    let far = PathBuf::from(format!(r"\\localhost\{}", d.0.display()).replacen(':', "$", 1));
    let path = far.join("kho").join("a.bin");
    // (Not everybody reaches his own PC that way.)
    let Ok(meta) = fs::metadata(&path) else { return };
    let f = Seen::new(path.clone(), key(&path), key(&far).len() + 1, &meta, false, false);
    let kept = |free: bool| keep(&f, 0, true, false, free, &[]).unwrap();
    let k = kept(true);
    assert!(matches!(k.how, Way::Not) && !k.in_the_way && k.became(How::Write) == Became::Same);
    d.write("kho/a.bin", "moi");
    assert!(k.became(How::Write) == Became::Other && k.became(How::Gone) == Became::Same);
    fs::rename(d.0.join("kho/a.bin"), d.0.join("kho/b.bin")).unwrap();
    assert!(k.became(How::Gone) == Became::Gone && k.is_in(&far.join("kho").join("b.bin")), "it only has another name");
    fs::rename(d.0.join("kho/b.bin"), d.0.join("kho/a.bin")).unwrap();
    // Beside any other command it is held under its own.
    assert!(matches!(kept(false), Kept { how: Way::Open(_), in_the_way: true, .. }));
}

/// What was written into a file too large to remember cannot be taken back, and
/// that is said. Where another file was put in its place it can.
#[test]
fn what_cannot_be_given_back_is_told() {
    let d = Dir::new();
    let rules = "## A\nChỉ sửa: src/**";
    d.write("kho/a.bin", &large("a")).write("src/x.js", "1");
    let mut files = d.hold_as(rules, BUILD);
    std::thread::sleep(Duration::from_millis(50));
    std::io::Write::write_all(&mut fs::OpenOptions::new().write(true).open(d.0.join("kho/a.bin")).unwrap(), b"hong").unwrap();
    let undone = files.after(true);
    assert!(undone.len() == 1 && undone[0].its && undone[0].violation.problem.contains("changed kho/a.bin; it could not be put back") && undone[0].notice.contains("kho/a.bin"), "{}", problems(&undone));
    let now = d.read("kho/a.bin").unwrap();
    assert!(now.starts_with("honga"));
    let mut files = d.hold_as(rules, BUILD);
    d.write("moi.tmp", "moi");
    fs::rename(d.0.join("moi.tmp"), d.0.join("kho/a.bin")).unwrap();
    let undone = files.after(true);
    assert!(undone.len() == 1 && undone[0].violation.problem.contains("changed kho/a.bin; it was put back") && d.read("kho/a.bin") == Some(now), "{}", problems(&undone));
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

fn no_git() -> bool {
    Command::new("git").arg("--version").output().is_err()
}

/// Twenty lines; what the second and the eighteenth say.
fn table(second: &str, last: &str) -> String {
    let line = |i: usize| match i {
        2 => format!("2 {second}\n"),
        18 => format!("18 {last}\n"),
        _ => format!("{i}\n"),
    };
    (1..=20).map(line).collect()
}

/// On another branch somebody changed a table in KeToan, made a file there and
/// deleted one; here another line of the table was changed. Both have changed
/// `app.js`, so that no merge gets to its end.
fn two_sides() -> Dir {
    let d = Dir::new();
    d.write("KeToan/so.txt", &table("x", "x")).write("KeToan/cu.txt", "cu\n").write("app.js", "gia = 1\n").commit_all();
    d.git(&["switch", "-qc", "ban"]);
    d.write("KeToan/so.txt", &table("cua ban", "x")).write("KeToan/moi.txt", "moi\n").write("app.js", "gia = 2\n").remove("KeToan/cu.txt");
    d.git(&["add", "-A"]);
    d.git(&["commit", "-qm", "two"]);
    d.git(&["switch", "-q", "main"]);
    d.write("KeToan/so.txt", &table("x", "o day")).write("app.js", "gia = 3\n");
    d.git(&["commit", "-qam", "three"]);
    d
}

const KE_TOAN: &str = "## A\nKhông sửa thư mục KeToan.";
const PLAIN_GIT: Manner = Manner { git: true, free: true, builds: false, own: false, looks: false, unstashes: None, stashes: 0 };

/// A conflict in one file, and what others wrote in all the rest is brought all
/// the same: to take it back would throw it out of the merge without a word.
#[test]
fn what_git_brought_stays_when_it_stops_half_way() {
    if no_git() {
        return;
    }
    let ways: [(&[&str], &[&str]); 5] = [
        (&["merge", "-q", "ban"], &["merge", "--abort"]),
        (&["pull", "-q", "--no-rebase", ".", "ban"], &["merge", "--abort"]),
        (&["cherry-pick", "ban"], &["cherry-pick", "--abort"]),
        (&["rebase", "-q", "ban"], &["rebase", "--abort"]),
        (&["merge", "-q", "--squash", "ban"], &["reset", "-q", "--merge"]),
    ];
    let state = |d: &Dir| (d.read("KeToan/so.txt"), d.read("KeToan/moi.txt").is_some(), d.read("KeToan/cu.txt").is_some());
    for (i, (way, back)) in ways.into_iter().enumerate() {
        // (Whether only Git ran, or something else behind it.)
        let code = i % 2 == 1;
        let d = two_sides();
        let mut files = d.hold_as(KE_TOAN, PLAIN_GIT);
        assert!(d.try_git(way).is_err(), "{way:?} stops");
        let undone = files.after(code);
        assert!(undone.is_empty() && state(&d) == (Some(table("cua ban", "o day")), true, false), "{way:?}: {}", problems(&undone));
        // Given up, everything is as it was.
        let mut files = d.hold_as(KE_TOAN, PLAIN_GIT);
        d.git(back);
        let undone = files.after(code);
        assert!(undone.is_empty() && state(&d) == (Some(table("x", "o day")), false, true), "{back:?}: {}", problems(&undone));
    }
    // Patches one after the other, and what takes back an older commit.
    let d = two_sides();
    d.git(&["format-patch", "-q", "-1", "ban", "-o", ".git"]);
    let mut files = d.hold_as(KE_TOAN, Manner { git: true, ..Default::default() });
    assert!(d.try_git(&["am", "-q", "-3", ".git/0001-two.patch"]).is_err());
    let undone = files.after(true);
    assert!(undone.is_empty() && state(&d) == (Some(table("cua ban", "o day")), true, false), "am: {}", problems(&undone));
    let d = two_sides();
    d.write("KeToan/so.txt", &table("x", "khac")).write("app.js", "gia = 4\n");
    d.git(&["commit", "-qam", "four"]);
    d.write("app.js", "gia = 5\n");
    d.git(&["commit", "-qam", "five"]);
    let mut files = d.hold_as(KE_TOAN, PLAIN_GIT);
    assert!(d.try_git(&["revert", "--no-edit", "HEAD~1"]).is_err());
    let undone = files.after(false);
    assert!(undone.is_empty() && d.read("KeToan/so.txt") == Some(table("x", "o day")), "revert: {}", problems(&undone));
}

/// A pull may clear up behind itself (`git gc --auto`), and that throws the old
/// lines of the log away by which it is known what Git has brought.
#[test]
fn what_git_brought_is_known_when_its_log_was_cut() {
    if no_git() {
        return;
    }
    let d = two_sides();
    d.git(&["reset", "-q", "--hard", "HEAD~1"]);
    let log = d.0.join(".git/logs/HEAD");
    let before = fs::read(&log).unwrap();
    let mut files = d.hold_as(KE_TOAN, PLAIN_GIT);
    d.git(&["merge", "-q", "ban"]);
    fs::write(&log, &fs::read(&log).unwrap()[before.len()..]).unwrap();
    let undone = files.after(false);
    assert!(undone.is_empty() && d.read("KeToan/so.txt") == Some(table("cua ban", "x")) && d.read("KeToan/cu.txt").is_none(), "{}", problems(&undone));
}

/// What a script does behind it in the same line is no work of Git's: the file
/// is again as the merge made it, in the folder and where it waits for the
/// commit.
#[test]
fn what_is_changed_behind_a_merge_that_stopped_is_undone() {
    if no_git() {
        return;
    }
    let git = Manner { git: true, ..Default::default() };
    for staged in [false, true] {
        let d = two_sides();
        let merged = table("cua ban", "o day");
        let mut files = d.hold_as(KE_TOAN, git);
        assert!(d.try_git(&["merge", "-q", "ban"]).is_err());
        d.write("KeToan/so.txt", &table("SAI", "o day"));
        if staged {
            d.git(&["add", "KeToan/so.txt"]);
        }
        let undone = files.after(true);
        assert!(undone.len() == 1 && undone[0].violation.problem.contains("changed KeToan/so.txt"), "{}", problems(&undone));
        d.git(&["diff", "--quiet", "AUTO_MERGE", "--", "KeToan"]);
        d.git(&["diff", "--cached", "--quiet", "AUTO_MERGE", "--", "KeToan"]);
        // What the usual end of it commits is what others wrote.
        d.git(&["add", "-A"]);
        d.git(&["commit", "-qm", "merged"]);
        d.git(&["diff", "--quiet", "HEAD", "--", "KeToan"]);
        assert_eq!((d.read("KeToan/so.txt"), d.read("KeToan/moi.txt").is_some(), d.read("KeToan/cu.txt")), (Some(merged), true, None));
    }
    // A merge that is refused brings nothing, though Git notes what it would
    // have been.
    let d = two_sides();
    let mine = table("cua toi", "o day");
    d.write("KeToan/so.txt", &mine);
    let mut files = d.hold_as(KE_TOAN, git);
    assert!(d.try_git(&["merge", "-q", "ban"]).is_err());
    d.write("KeToan/so.txt", "SAI");
    let undone = files.after(true);
    assert!(undone.len() == 1 && d.read("KeToan/so.txt") == Some(mine), "{}", problems(&undone));
}

/// The owner had put his work away, and has it back: Git has thrown the stash
/// away by then.
#[test]
fn what_comes_out_of_the_stash_stays() {
    if no_git() {
        return;
    }
    let mine = table("x", "cua toi");
    let put_away = || {
        let d = Dir::new();
        d.write("KeToan/so.txt", &table("x", "x")).write("src/a.txt", "a").commit_all();
        d.write("KeToan/so.txt", &mine).write("KeToan/nhap.txt", "nhap");
        d.git(&["stash", "-u", "-q"]);
        assert!(d.read("KeToan/so.txt") == Some(table("x", "x")) && d.read("KeToan/nhap.txt").is_none());
        d
    };
    let takes_out = |manner: Manner| Manner { unstashes: Some(0), ..manner };
    let git = Manner { git: true, ..Default::default() };
    // (With something else behind it, or alone.)
    for (args, code) in [(["stash", "pop", "-q"], false), (["stash", "apply", "-q"], true)] {
        for rules in [KE_TOAN, "## A\nKhông sửa file so.txt.", "## A\nChỉ sửa: src/**"] {
            let d = put_away();
            let mut files = d.hold_as(rules, takes_out(PLAIN_GIT));
            d.git(&args);
            let undone = files.after(code);
            assert!(undone.is_empty() && d.read("KeToan/so.txt").as_ref() == Some(&mine) && d.read("KeToan/nhap.txt").is_some(), "{args:?}, {rules}: {}", problems(&undone));
        }
    }
    // The older one of two.
    let d = put_away();
    d.write("src/a.txt", "b");
    d.git(&["stash", "-q"]);
    let mut files = d.hold_as(KE_TOAN, Manner { unstashes: Some(1), ..PLAIN_GIT });
    d.git(&["stash", "apply", "-q", "stash@{1}"]);
    let undone = files.after(true);
    assert!(undone.is_empty() && d.read("KeToan/so.txt").as_ref() == Some(&mine) && d.read("KeToan/nhap.txt").is_some(), "{}", problems(&undone));
    // Committed in the same line.
    let d = put_away();
    let mut files = d.hold_as(KE_TOAN, takes_out(git));
    d.git(&["stash", "pop", "-q"]);
    d.git(&["commit", "-qam", "x"]);
    let undone = files.after(true);
    assert!(undone.is_empty() && d.read("KeToan/so.txt").as_ref() == Some(&mine), "{}", problems(&undone));
    // What a script does to it then is undone, and his work is still there.
    let d = put_away();
    let mut files = d.hold_as(KE_TOAN, takes_out(git));
    d.git(&["stash", "pop", "-q"]);
    d.write("KeToan/so.txt", "SAI");
    let undone = files.after(true);
    assert!(undone.len() == 1 && d.read("KeToan/so.txt").as_ref() == Some(&mine), "{}", problems(&undone));
    // Thrown away it was not taken out: the file is what it was before.
    let d = put_away();
    let mut files = d.hold_as(KE_TOAN, git);
    d.git(&["stash", "drop", "-q"]);
    d.write("KeToan/so.txt", "SAI");
    let undone = files.after(true);
    assert!(undone.len() == 1 && d.read("KeToan/so.txt") == Some(table("x", "x")), "{}", problems(&undone));
}

/// `npm run build && git stash -u && git stash pop`: what a script changes goes
/// into the stash and comes out again. That does not make it the owner's work.
#[test]
fn what_goes_through_a_stash_of_the_same_line_is_undone() {
    if no_git() {
        return;
    }
    let old = table("x", "x");
    let d = Dir::new();
    d.write("KeToan/so.txt", &old).commit_all();
    let through = |d: &Dir| {
        let mut files = d.hold_as(KE_TOAN, Manner { unstashes: Some(0), stashes: 1, ..PLAIN_GIT });
        d.write("KeToan/so.txt", "HONG\n").write("KeToan/moi.txt", "moi\n");
        d.git(&["add", "-A"]);
        d.git(&["stash", "-q"]);
        d.git(&["stash", "pop", "-q"]);
        assert_eq!(d.read("KeToan/so.txt").as_deref(), Some("HONG\n"));
        files.after(true)
    };
    let undone = through(&d);
    assert!(undone.len() == 2 && undone.iter().all(|u| u.its) && d.read("KeToan/so.txt").as_ref() == Some(&old) && d.read("KeToan/moi.txt").is_none(), "{}", problems(&undone));
    // With work of the owner's in the file his text comes back, not the last commit.
    d.git(&["reset", "-q", "--hard"]);
    let mine = table("x", "cua toi, chua commit");
    d.write("KeToan/so.txt", &mine);
    let undone = through(&d);
    assert!(undone.len() == 2 && d.read("KeToan/so.txt").as_ref() == Some(&mine), "{}", problems(&undone));
    // An older entry of his is about the same file: that one stays where it is.
    d.git(&["reset", "-q", "--hard"]);
    let older = table("x", "cua toi, tu truoc");
    d.write("KeToan/so.txt", &older);
    d.git(&["stash", "-q"]);
    let undone = through(&d);
    assert!(undone.len() == 2 && d.read("KeToan/so.txt").as_ref() == Some(&old), "{}", problems(&undone));
    // `git stash -u; git stash apply stash@{1}`: his older one, which was number 0
    // before. And with nothing to put away it still is.
    for (entry, new) in [("stash@{1}", true), ("stash@{0}", false)] {
        d.git(&["reset", "-q", "--hard"]);
        let mut files = d.hold_as(KE_TOAN, Manner { unstashes: Some(usize::from(new)), stashes: 1, ..PLAIN_GIT });
        if new {
            d.write("ghi.txt", "x");
        }
        d.git(&["stash", "-u", "-q"]);
        d.git(&["stash", "apply", "-q", entry]);
        let undone = files.after(true);
        assert!(undone.is_empty() && d.read("KeToan/so.txt").as_ref() == Some(&older), "{entry}: {}", problems(&undone));
        if new {
            d.git(&["stash", "drop", "-q"]);
        }
    }
}

/// The chat works in a folder that only holds the repository (as this one may
/// hold several), or it is a submodule: what the owner has not committed there
/// is as much his.
#[test]
fn work_in_a_repository_below_the_chats_folder_stays_too() {
    if no_git() {
        return;
    }
    let mine = |t: String| t.replace("10\n", "10 cua toi\n");
    let chat = Dir::new();
    let make = |name: &str| {
        let d = Dir(chat.0.join(name));
        fs::create_dir_all(&d.0).unwrap();
        d.write("KeToan/so.txt", &table("x", "x")).commit_all();
        d.git(&["switch", "-qc", "ban"]);
        d.write("KeToan/so.txt", &table("cua ban", "x"));
        d.git(&["commit", "-qam", "two"]);
        d.git(&["switch", "-q", "main"]);
        d.write("KeToan/so.txt", &mine(table("x", "x")));
        d
    };
    let (app, other) = (make("app"), make("khach/web"));
    let pull = |d: &Dir| d.git(&["pull", "-q", "--autostash", "--no-rebase", ".", "ban"]);
    for d in [&app, &other] {
        let mut files = chat.hold_as(KE_TOAN, PLAIN_GIT);
        assert_eq!(files.unsaved.len(), 2, "his lines are known in both: {:?}", files.unsaved);
        pull(d);
        let undone = files.after(false);
        assert!(undone.is_empty() && d.read("KeToan/so.txt") == Some(mine(table("cua ban", "x"))), "{}", problems(&undone));
    }
    // A script writes into the file behind it, or takes something out: his text
    // comes back.
    let without_his = table("cua ban", "x").replace("10\n", "");
    for spoilt in ["SAI", "", without_his.as_str()] {
        app.git(&["reset", "-q", "--hard", "ban~1"]);
        app.write("KeToan/so.txt", &mine(table("x", "x")));
        let mut files = chat.hold_as(KE_TOAN, Manner { git: true, ..Default::default() });
        pull(&app);
        app.write("KeToan/so.txt", spoilt);
        let undone = files.after(true);
        assert!(undone.len() == 1 && app.read("KeToan/so.txt") == Some(mine(table("x", "x"))), "{spoilt:?}: {}", problems(&undone));
    }
}

/// A closed folder the rule names by its full path, elsewhere on the disk and in
/// a repository: what a build does to it is undone, also what the owner has not
/// committed. (The rule may spell it in small letters; Git tells them apart.)
#[test]
fn a_closed_folder_elsewhere_in_a_repository_comes_back() {
    if no_git() {
        return;
    }
    let (d, books) = (Dir::new(), Dir::new());
    books.write("KeToan/gia.csv", "sp;1\n").write("KeToan/cu.csv", "cu\n").commit_all();
    let place = books.0.join("KeToan").to_string_lossy().into_owned();
    for (folder, mine) in [(place.clone(), "sp;1\n"), (place.clone(), "sp;1\nchua commit\n"), (place.to_lowercase(), "sp;1\nchua commit\n")] {
        for manner in [BUILD, PLAIN_GIT] {
            books.write("KeToan/gia.csv", mine);
            let mut files = d.hold_as(&format!("## A\nCấm sửa: {folder}"), manner);
            assert!(files.stands.contains_key(&key(&books.0)), "{:?}", files.stands.keys());
            books.write("KeToan/gia.csv", "HONG").remove("KeToan/cu.csv");
            let undone = files.after(true);
            assert!(undone.len() == 2 && !problems(&undone).contains("could not"), "{folder}: {}", problems(&undone));
            assert_eq!((books.read("KeToan/gia.csv").as_deref(), books.read("KeToan/cu.csv").as_deref()), (Some(mine), Some("cu\n")), "{folder}");
        }
    }
}

/// `mklink /J KeToan D:\SoSach2026`: what lies behind the link is the folder the
/// rule names. It is held, compared and given back as any other.
#[cfg(windows)]
#[test]
fn a_closed_folder_may_be_a_link() {
    let (d, books) = (Dir::new(), Dir::new());
    books.write("gia.csv", "1").write("2026/luong.csv", "2");
    let mut made = Command::new("cmd");
    assert!(crate::proc::hide_std(&mut made).args(["/c", "mklink", "/J"]).arg(d.0.join("KeToan")).arg(&books.0).output().unwrap().status.success());
    let mut files = d.hold(KE_TOAN);
    assert_eq!(names(&files).len(), 2, "{:?}", names(&files));
    assert!(fs::write(d.0.join("KeToan/gia.csv"), "x").is_err() && fs::write(books.0.join("2026/luong.csv"), "x").is_err());
    d.write("KeToan/moi.csv", "x");
    let undone = files.after(true);
    assert!(undone.len() == 1 && books.read("moi.csv").is_none(), "{}", problems(&undone));
    let mut files = d.hold_as(KE_TOAN, BUILD);
    d.write("KeToan/gia.csv", "HONG").remove("KeToan/2026/luong.csv");
    let undone = files.after(true);
    assert!(undone.len() == 2 && books.read("gia.csv").as_deref() == Some("1") && books.read("2026/luong.csv").as_deref() == Some("2"), "{}", problems(&undone));
    fs::remove_dir(d.0.join("KeToan")).unwrap();
}

/// `--autostash`: what the owner had not committed is put away and comes back,
/// at once or when the merge is over.
#[test]
fn what_git_puts_off_is_still_the_owners() {
    if no_git() {
        return;
    }
    let own = |t: String| t.replace("10\n", "10 cua toi\n");
    // It goes through, and somebody else's line stands beside his.
    let d = two_sides();
    d.git(&["reset", "-q", "--hard", "HEAD~1"]);
    d.write("KeToan/so.txt", &own(table("x", "x")));
    let mut files = d.hold_as(KE_TOAN, PLAIN_GIT);
    d.git(&["pull", "-q", "--autostash", "--no-rebase", ".", "ban"]);
    let undone = files.after(false);
    assert!(undone.is_empty() && d.read("KeToan/so.txt") == Some(own(table("cua ban", "x"))), "{}", problems(&undone));
    // It stops: his line is away for now, and back when the merge is given up.
    for (way, back) in [(["rebase", "-q", "--autostash", "ban"], ["rebase", "--abort"]), (["merge", "-q", "--autostash", "ban"], ["merge", "--abort"])] {
        let d = two_sides();
        d.write("KeToan/so.txt", &own(table("x", "o day")));
        let mut files = d.hold_as(KE_TOAN, PLAIN_GIT);
        assert!(d.try_git(&way).is_err());
        let undone = files.after(false);
        assert!(undone.is_empty() && d.read("KeToan/so.txt") == Some(table("cua ban", "o day")), "{way:?}: {}", problems(&undone));
        let mut files = d.hold_as(KE_TOAN, PLAIN_GIT);
        d.git(&back);
        let undone = files.after(false);
        assert!(undone.is_empty() && d.read("KeToan/so.txt") == Some(own(table("x", "o day"))), "{back:?}: {}", problems(&undone));
    }
}

/// What he had not committed and what a colleague wrote do not go together: both
/// stand in the file, in some settings with what was there before them, and that
/// is Git's doing. A line of a script in it is not.
#[test]
fn a_conflict_with_the_owners_work_is_left_to_him() {
    if no_git() {
        return;
    }
    let mine = table("cua toi", "x");
    for (style, more) in [("merge", ""), ("diff3", ""), ("diff3", "HONG\n")] {
        let d = two_sides();
        d.git(&["reset", "-q", "--hard", "HEAD~1"]);
        d.git(&["config", "merge.conflictStyle", style]);
        d.write("KeToan/so.txt", &mine);
        let mut files = d.hold_as(KE_TOAN, Manner { git: true, ..Default::default() });
        // (The pull itself is through then; whether Git calls that a success differs.)
        let _ = d.try_git(&["pull", "-q", "--autostash", "--no-rebase", ".", "ban"]);
        let left = d.read("KeToan/so.txt").unwrap();
        assert!(left.contains("<<<<<<< ") && left.contains("cua ban") && left.contains("|||||||") == (style == "diff3"), "{left}");
        let left = left.replace("=======\n", &format!("{more}=======\n"));
        d.write("KeToan/so.txt", &left);
        let undone = files.after(true);
        let (told, wanted) = if more.is_empty() { (0, &left) } else { (1, &mine) };
        assert!(undone.len() == told && d.read("KeToan/so.txt").as_ref() == Some(wanted), "{style}: {}", problems(&undone));
    }
}

/// An editor asks Git something at the moment a file is to be given back, and
/// Git refuses to touch it: what a colleague wrote in it comes back all the same.
/// Where it cannot be had it is said that it is missing.
#[test]
fn what_git_brought_comes_back_without_the_index() {
    if no_git() {
        return;
    }
    for refuses in [false, true] {
        let d = two_sides();
        d.git(&["reset", "-q", "--hard", "HEAD~1"]);
        let mut files = d.hold_as(KE_TOAN, Manner { git: true, ..Default::default() });
        d.git(&["merge", "-q", "ban"]);
        d.write("KeToan/so.txt", "SAI");
        if refuses {
            d.write(".git/info/attributes", "so.txt filter=x\n");
            for (name, value) in [("filter.x.required", "true"), ("filter.x.clean", "cat"), ("filter.x.smudge", "false")] {
                d.git(&["config", name, value]);
            }
        } else {
            d.write(".git/index.lock", "");
        }
        let undone = files.after(true);
        let (told, is) = if refuses { ("Git brought a new state of KeToan/so.txt", table("x", "x")) } else { ("changed KeToan/so.txt; it was put back", table("cua ban", "x")) };
        assert!(undone.len() == 1 && undone[0].violation.problem.contains(told) && d.read("KeToan/so.txt") == Some(is), "{}", problems(&undone));
    }
}

/// `sleep 8; ls KeToan` while a script goes on in the background: that one is
/// kept from the files all the same.
#[test]
fn a_command_that_only_looks_frees_nothing() {
    let d = Dir::new();
    d.write("KeToan/so.csv", "1");
    let first = d.hold(KE_TOAN);
    let write = |t: &str| fs::write(d.0.join("KeToan/so.csv"), t);
    // Nothing is closed for either of them: this one looks, that one may.
    let beside = |manner: Manner| Files::hold(Vec::new(), &[], &d.0, &[], &d.0.join("no-workspace"), manner);
    let looks = beside(Manner { looks: true, ..Default::default() });
    assert!(looks.lent.is_none() && looks.keeps().is_none() && write("x").is_err());
    drop(looks);
    let allowed = beside(Manner::default());
    assert!(write("2").is_ok(), "what the owner allowed a command it gets");
    drop(allowed);
    assert!(write("x").is_err());
    // What goes on in the same command is kept from the same files.
    let (closed, elsewhere, manner, _) = first.keeps().unwrap();
    drop(first);
    assert!(write("3").is_ok());
    let mut again = Files::hold(closed, &[], &d.0, &elsewhere, &d.0.join("no-workspace"), Manner { looks: true, ..manner });
    assert!(write("x").is_err());
    again.after(true);
    assert!(again.keeps().is_none() && write("4").is_ok(), "once let go of it is free");
}

/// A checkout is let at files a script in the background is kept from. What
/// that one does to them meanwhile is not taken for the owner's work.
#[test]
fn what_runs_beside_a_checkout_is_asked_as_well() {
    let d = Dir::new();
    let wait = || std::thread::sleep(Duration::from_millis(80));
    for (acts, left) in [(5u64, "1"), (0, "2")] {
        d.write("KeToan/so.csv", "1");
        let first = d.hold(KE_TOAN);
        let its: Arc<Mutex<Diary>> = Arc::default();
        first.held.follow(its.clone());
        let mut git = d.hold_as(KE_TOAN, Manner { git: true, ..Default::default() });
        // (The checkout itself did nothing at that moment.)
        let mut diary = Diary::default();
        diary.add(SystemTime::now(), Done::default());
        lock(&its).add(SystemTime::now(), Done::default());
        wait();
        d.write("KeToan/so.csv", "2");
        wait();
        let done = Done { bytes: acts, writes: acts.min(1), acts };
        lock(&its).add(SystemTime::now(), done);
        diary.add(SystemTime::now(), Done::default());
        git.diary = Some(diary);
        let undone = git.after(false);
        assert_eq!((undone.len(), d.read("KeToan/so.csv").as_deref()), (usize::from(acts > 0), Some(left)), "{}", problems(&undone));
        drop((git, first));
    }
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
fn a_rule_about_a_topic_closes_files_all_the_same() {
    let rules = parse("## Khách\nKhi nói về giá, không xoá file.", "RULES.md");
    assert!(rules[0].items().iter().all(|i| i.when.is_empty()) && closed(&rules, &[]).len() == 1);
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
