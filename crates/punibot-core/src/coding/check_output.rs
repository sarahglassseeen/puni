//! What a project check printed, taken apart into problems. The first ones go
//! to the model whole (file, line, message, code excerpt); progress lines and
//! warnings do not go at all. The formats of rustc, tsc, MSBuild, Go, clang,
//! ESLint, Python, pytest, libtest, Vitest, Jest and Deno are told by their
//! shape, not by the command, so a check behind `npm run` or `make` reads the
//! same.

use regex::Regex;
use std::collections::HashSet;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

/// Characters of a check's output the model gets.
pub const MAX_SHAPED: usize = 6_000;

macro_rules! pattern {
    ($name:ident, $re:expr) => {
        static $name: LazyLock<Regex> = LazyLock::new(|| Regex::new($re).expect("pattern"));
    };
}

// `src/a.go:3:5: text`, `src/a.ts(3,5): error TS1: text`, `src/a.ts:3:5 - error TS1: text`.
pattern!(ROW, r#"^\s*(?:\S+\.exe: |vet: )?((?:[A-Za-z]:)?[^\s:*?"<>|(][^:*?"<>|(]*\.[A-Za-z]\w{0,9})(?::(\d+)(?::\d+)?(?::| -)|\((\d+)(?:,\d+)*\) ?:) (\w*)"#);
pattern!(BLOCK, r"^(?:error(?:\[\w+\])?: |error TS\d+: |ERROR: |TS\d+ \[ERROR\]: |\*\*\* Error compiling |Traceback \(most recent call last\):|[\w.]+ ?: (?:fatal )?error ?\w*: )");
// The last line of a Python or JavaScript error: part of what stands above it.
pattern!(EXCEPTION, r"^(?:[A-Za-z_][\w.]*)?(?:Error|Exception)(?:: |$)");
pattern!(NODE_AT, r#"^(?:file:///)?(?:[A-Za-z]:)?[^\s:*?"<>|][^:*?"<>|]*\.\w+:\d+$"#);
pattern!(WARNING, r"^warning(?:\[\w+\])?: ");
pattern!(TEST, r"^(?:---- .+ stdout ----$|\s*--- FAIL: |_{3,} .+ _{3,}$|\s*FAIL\s+\S|\s*● .|(?:FAIL|ERROR): \S+ \()");
pattern!(TEST_END, r"^(?:failures:|test result: |={5,}|\s*⎯{3,}|FAIL\s*$|FAIL\t|ok\s+\S+\t|PASS$|Test Suites: |Tests: |\s+Test Files\s|Ran \d+ tests?)");
// ESLint: the file alone on a line, its problems indented below.
pattern!(FILE_LINE, r#"^(?:[A-Za-z]:)?[^\s:*?"<>|][^:*?"<>|]*\.\w+$"#);
pattern!(LINT_ROW, r"^\s+\d+:\d+\s+(error|warning)\s");
// Only counts what the blocks above it said.
pattern!(SUMMARY, r#"^error: (?:could not compile|aborting due to|test failed|build failed|script "|recipe |\d+ target)"#);
pattern!(NOISE, r"^\s*(?:(?:Compiling|Checking|Finished|Downloading|Downloaded|Updating|Locking|Blocking|Building|Running|Fresh|Documenting|Installing|Adding|Resolving|Resolved|Progress:|Packages:) .*|> .*|\$ .*|npm (?:notice|warn|WARN) .*|\[(?:\d+ (?:earlier progress|more) lines|the line above) .*|Some errors have detailed explanations.*|For more information about .*)$");
pattern!(POSITION, r"(?::\d+){1,2}\b|\(\d+(?:,\d+)*\)|\bline \d+|\b\d+(?:\.\d+)?\s?m?s\b");

#[derive(Debug, Clone, Copy, PartialEq)]
enum Kind {
    /// rustc's way: an empty line ends it.
    Block,
    /// One line, and indented ones below it.
    Row,
    /// A failed test, up to the next one.
    Test,
}

/// What a line begins (`rest`: the lines below it): a problem, or a warning
/// nobody asked for.
fn begins(line: &str, rest: &[&str]) -> Option<(Kind, bool)> {
    if TEST.is_match(line) {
        return Some((Kind::Test, true));
    }
    if let Some(c) = ROW.captures(line) {
        let word = c.get(4).map_or("", |m| m.as_str()).to_lowercase();
        let pretty = line.contains(" - error ");
        // Python calls its warnings DeprecationWarning, UserWarning …
        let wanted = !(word.ends_with("warning") || matches!(word.as_str(), "info" | "message" | "remark" | "hint"));
        return Some((if pretty { Kind::Block } else { Kind::Row }, wanted));
    }
    // Node names the place first, then shows the code with a mark below it.
    if BLOCK.is_match(line) || (NODE_AT.is_match(line) && rest.iter().take(4).any(|l| l.trim_start().starts_with('^'))) {
        return Some((Kind::Block, true));
    }
    if WARNING.is_match(line) {
        return Some((Kind::Block, false));
    }
    if FILE_LINE.is_match(line) && rest.first().is_some_and(|n| LINT_ROW.is_match(n)) {
        return Some((Kind::Row, true));
    }
    None
}

fn is_note(line: &str) -> bool {
    ROW.captures(line).and_then(|c| c.get(4)).is_some_and(|w| w.as_str().eq_ignore_ascii_case("note"))
}

/// The problems of an output in their order, equal ones once, and the number
/// of warnings left out.
fn read(output: &str) -> (Vec<String>, usize) {
    let lines: Vec<&str> = output.lines().map(str::trim_end).collect();
    let mut out: Vec<String> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    let mut warnings = 0;
    let mut cur: Option<(Kind, bool, Vec<&str>)> = None;
    let mut close = |cur: &mut Option<(Kind, bool, Vec<&str>)>| {
        let Some((_, wanted, mut block)) = cur.take() else { return };
        while block.last().is_some_and(|l| l.trim().is_empty()) {
            block.pop();
        }
        let summary = SUMMARY.is_match(block[0]) && !block.iter().any(|l| l.starts_with("Caused by"));
        let text = block.join("\n");
        if wanted && !summary && seen.insert(text.clone()) {
            out.push(text);
        } else if !wanted && !block[0].contains(" generated ") && !block[0].contains("build failed") {
            warnings += 1;
        }
    };
    for (i, &line) in lines.iter().enumerate() {
        let rest = &lines[i + 1..];
        if let Some((kind, _, block)) = &mut cur {
            let goes_on = match kind {
                Kind::Test if TEST_END.is_match(line) || SUMMARY.is_match(line) => false,
                // Headings right after each other ("FAIL a.test.js", "● adds") are one.
                Kind::Test => !TEST.is_match(line) || block.iter().all(|l| l.trim().is_empty() || TEST.is_match(l)),
                Kind::Row => line.starts_with([' ', '\t']) && !ROW.is_match(line) || is_note(line),
                Kind::Block if line.is_empty() => rest.iter().find(|l| !l.is_empty()).is_some_and(|n| {
                    n.starts_with([' ', '\t']) && !ROW.is_match(n) || n.starts_with("Caused by") || n.starts_with(|c: char| c.is_ascii_digit()) || EXCEPTION.is_match(n)
                }),
                Kind::Block => begins(line, rest).is_none(),
            };
            if goes_on {
                block.push(line);
                continue;
            }
            close(&mut cur);
        }
        if line.is_empty() || TEST_END.is_match(line) {
            continue;
        }
        if let Some((kind, wanted)) = begins(line, rest).or_else(|| EXCEPTION.is_match(line).then_some((Kind::Block, true))) {
            cur = Some((kind, wanted, vec![line]));
        }
    }
    close(&mut cur);
    (out, warnings)
}

/// The problems a check reported; empty when its output has no known shape.
pub fn problems(output: &str) -> Vec<String> {
    read(output).0
}

/// Output without progress lines, for a check whose problems cannot be told apart.
fn cleaned(output: &str) -> String {
    let mut out: Vec<&str> = Vec::new();
    for l in output.lines().map(str::trim_end) {
        if NOISE.is_match(l) || (l.is_empty() && out.last().is_none_or(|p| p.is_empty())) {
            continue;
        }
        out.push(l);
    }
    out.join("\n").trim().to_string()
}

/// Keeps the start and the end of a long text (errors usually come first, the
/// summary last).
pub fn clip_output(text: &str, max: usize) -> String {
    let total = text.chars().count();
    if total <= max {
        return text.to_string();
    }
    let head: String = text.chars().take(max * 2 / 3).collect();
    let tail: String = text.chars().skip(total - max / 3).collect();
    format!("{head}\n[... {} characters omitted ...]\n{tail}", total - max * 2 / 3 - max / 3)
}

/// A problem in one line: its message and where it is.
pub fn headline(problem: &str) -> String {
    let first = problem.lines().map(str::trim).find(|l| !l.is_empty()).unwrap_or("");
    let at = problem.lines().find_map(|l| l.trim_start().strip_prefix("--> ")).map(|p| format!(" ({})", p.trim())).unwrap_or_default();
    let mut line: String = first.chars().take(220).collect();
    line.push_str(&at);
    line
}

/// The first problems whole, as many as fit; of the others only what and where.
pub fn fit(problems: &[&str], max: usize) -> String {
    let mut out: Vec<String> = Vec::new();
    let mut left = max;
    let mut i = 0;
    while i < problems.len() {
        // Room for the names of the ones that will not fit.
        let reserve = if i + 1 < problems.len() { (max / 8).min(600) } else { 0 };
        let room = left.saturating_sub(reserve);
        let p = if i == 0 { clip_output(problems[0], room.saturating_sub(40)) } else { problems[i].to_string() };
        let n = p.chars().count() + 2;
        if i > 0 && n > room {
            break;
        }
        left = left.saturating_sub(n);
        out.push(p);
        i += 1;
    }
    let mut rest: Vec<String> = Vec::new();
    while i < problems.len() {
        let line = format!("- {}", headline(problems[i]));
        let n = line.chars().count() + 1;
        if n + 60 > left {
            break;
        }
        left -= n;
        rest.push(line);
        i += 1;
    }
    if !rest.is_empty() {
        out.push(format!("Also:\n{}", rest.join("\n")));
    }
    if i < problems.len() {
        out.push(format!("(+{} more)", problems.len() - i));
    }
    out.join("\n\n")
}

/// A check's output for the model.
pub fn shape_output(output: &str) -> String {
    let (all, warnings) = read(output);
    if all.is_empty() {
        return clip_output(&cleaned(output), MAX_SHAPED);
    }
    let mut text = fit(&all.iter().map(String::as_str).collect::<Vec<_>>(), MAX_SHAPED - 40);
    if warnings > 0 {
        text.push_str(&format!("\n\n({warnings} warning(s) not shown)"));
    }
    text
}

/// The check could not do its work for a reason outside the code: its tool is
/// not installed, the network is down, another program holds a file. Judged by
/// the last lines: what a shell or a launcher says comes at the end.
pub fn toolchain_missing(output: &str) -> bool {
    const SIGNS: &[&str] = &[
        "is not recognized as",
        "commandnotfoundexception",
        "command not found",
        "exit code: 9009",
        "exit code: 127",
        "python was not found; run without arguments",
        "could not determine executable to run",
        "npx canceled due to missing packages",
        "linker `link.exe` not found",
        "no default is configured",
        "error: no such command",
        "no .net sdks were found",
        "a compatible .net sdk was not found",
        "executable file not found in %path%",
        // No network.
        "could not resolve host",
        " enotfound",
        "dial tcp: lookup",
        "error: failed to download",
        // The program under test still runs, or a virus scanner is slow.
        "being used by another process",
        "(os error 32)",
        "lnk1104",
    ];
    let last: Vec<String> = output.lines().rev().filter(|l| !l.trim().is_empty()).take(12).map(str::to_lowercase).collect();
    let says = |s: &str| last.iter().any(|l| l.contains(s));
    SIGNS.iter().any(|s| says(s))
        // "python.exe: No module named pytest", but not a failed import.
        || last.iter().any(|l| l.contains(": no module named ") && !l.contains("error: no module named "))
        || (says("toolchain '") && says("is not installed"))
        || (says("failed to remove file") && says("access is denied"))
}

/// Whether `text` names `file`: by its path or the end of it (`src/a.rs` for
/// `C:\p\src\a.rs`), with either slash.
pub fn names_file(text: &str, file: &Path) -> bool {
    let norm = |s: &str| {
        let s = s.replace('\\', "/");
        if cfg!(windows) {
            s.to_lowercase()
        } else {
            s
        }
    };
    let path = norm(&crate::workspaces::clean_win_path(file));
    let text = norm(text);
    let (folders, name) = path.rsplit_once('/').unwrap_or(("", &path));
    if name.is_empty() {
        return false;
    }
    let part = |c: char| c.is_alphanumeric() || matches!(c, '_' | '-');
    text.match_indices(name).any(|(i, _)| {
        let mut after = text[i + name.len()..].chars();
        // "a.rs" is not in "a.rst" or "a.rs.bak".
        let longer = match after.next() {
            Some('.') => after.next().is_some_and(part),
            c => c.is_some_and(part),
        };
        !longer && same_folders(&text[..i], folders, part)
    })
}

/// Whether the folders written right before a file name are those of its path,
/// as far as they are written.
fn same_folders(mut text: &str, folders: &str, part: impl Fn(char) -> bool) -> bool {
    let mut folders = folders.rsplit('/');
    loop {
        let Some(rest) = text.strip_suffix('/') else {
            return !text.chars().next_back().is_some_and(|c| part(c) || c == '.');
        };
        let Some(folder) = folders.next() else { return true };
        match rest.strip_suffix(folder) {
            Some(r) => text = r,
            // "./a.rs", "../a.rs" or the start of the text: no other folder is named.
            None => return !rest.chars().next_back().is_some_and(|c| part(c)),
        }
    }
}

/// The places a problem points at: file as written, 1-based line.
fn places(problem: &str) -> Vec<(String, usize)> {
    problem
        .lines()
        .filter_map(|l| {
            let c = ROW.captures(l)?;
            let line = c.get(2).or_else(|| c.get(3))?.as_str().parse().ok()?;
            Some((c[1].to_string(), line))
        })
        .take(4)
        .collect()
}

/// The source lines a problem points at, for formats that do not print them
/// (`Expected 3 arguments, but got 2.` says nothing about which function).
pub fn code_at(problem: &str, root: &Path) -> String {
    let mut out = String::new();
    for (file, line) in places(problem) {
        let file = PathBuf::from(&file);
        let path = if file.is_absolute() { file } else { root.join(file) };
        if std::fs::metadata(&path).is_ok_and(|m| m.len() < 2_000_000) {
            if let Some(l) = std::fs::read(&path).ok().and_then(|b| String::from_utf8_lossy(&b).lines().nth(line.saturating_sub(1)).map(str::to_string)) {
                out.push_str(&l);
                out.push('\n');
            }
        }
    }
    out
}

/// Whether a problem says which file it is in.
pub fn has_place(problem: &str) -> bool {
    problem.lines().any(|l| {
        let t = l.trim_start();
        t.starts_with("--> ") || t.starts_with("::: ") || ROW.is_match(l) || NODE_AT.is_match(t) || (t.starts_with("File \"") && t.contains("\", line ")) || t.contains(" panicked at ")
    }) || (FILE_LINE.is_match(problem.lines().next().unwrap_or("")) && problem.lines().nth(1).is_some_and(|l| LINT_ROW.is_match(l)))
}

/// Recognises a problem in a later run, when its lines have moved.
pub fn fingerprint(problem: &str) -> u64 {
    let mut h = DefaultHasher::new();
    for l in problem.lines().filter(|l| !l.trim().is_empty()) {
        // The excerpt changes with the code around it.
        let excerpt = l.split_once('|').is_some_and(|(n, _)| n.trim().bytes().all(|b| b.is_ascii_digit()));
        if !excerpt {
            POSITION.replace_all(l.trim(), "#").hash(&mut h);
        }
    }
    h.finish()
}

#[cfg(test)]
mod tests {
    use super::*;

    const CARGO: &str = r"   Compiling demo v0.1.0 (C:\p)
warning: unused variable: `q`
 --> src\a.rs:5:9
  |
5 |     let q = 1;
  |         ^ help: if this is intentional, prefix it with an underscore: `_q`
  |
  = note: `#[warn(unused_variables)]` on by default

error[E0061]: this function takes 3 arguments but 2 arguments were supplied
 --> src\b.rs:2:31
  |
2 | pub fn twice(v: i32) -> i32 { add(v, v) }
  |                               ^^^------ argument #3 of type `i32` is missing
  |
note: function defined here
 --> src\a.rs:1:8
  |
1 | pub fn add(x: i32, y: i32, z: i32) -> i32 { x + y + z }
  |        ^^^                 ------

error[E0609]: no field `x` on type `&Point`
 --> src\b.rs:3:33
  |
3 | pub fn px(p: &Point) -> i32 { p.x }
  |                                 ^ unknown field

Some errors have detailed explanations: E0061, E0609.
For more information about an error, try `rustc --explain E0061`.
warning: `demo` (lib) generated 1 warning
error: could not compile `demo` (lib) due to 2 previous errors; 1 warning emitted
";

    #[test]
    fn rustc_errors_stay_whole_and_the_rest_goes() {
        let p = problems(CARGO);
        assert_eq!(p.len(), 2, "{p:#?}");
        assert!(p[0].starts_with("error[E0061]") && p[0].contains("add(v, v)") && p[0].ends_with("------"), "{}", p[0]);
        let shaped = shape_output(CARGO);
        assert!(shaped.starts_with("error[E0061]") && shaped.contains("^ unknown field") && shaped.ends_with("(1 warning(s) not shown)"), "{shaped}");
        for gone in ["Compiling", "unused variable", "could not compile", "rustc --explain"] {
            assert!(!shaped.contains(gone), "{gone}: {shaped}");
        }
        assert_eq!(headline(&p[1]), r"error[E0609]: no field `x` on type `&Point` (src\b.rs:3:33)");
        // Old short form, and blocks without an empty line between them.
        let out = "warning: unused\n --> a.rs:1:1\nerror[E0425]: cannot find value `x`\n --> src/lib.rs:3:5\n  |\n3 |     x\n  |     ^ not found\nerror: could not compile `a`\n";
        let shaped = shape_output(out);
        assert!(shaped.starts_with("error[E0425]") && shaped.contains("src/lib.rs:3:5") && !shaped.contains("could not compile") && shaped.contains("1 warning(s)"), "{shaped}");
        assert_eq!(problems("src\\b.rs:2:31: error[E0061]: too few\nsrc\\a.rs:8:28: warning: unused\nerror: could not compile `demo`").len(), 1);
        // A crashed build script explains itself after an empty line.
        let out = "error: failed to run custom build command for `x v1.0.0`\n\nCaused by:\n  process didn't exit successfully: `build-script-build` (exit code: 101)\n  --- stderr\n  no clang\n";
        assert!(shape_output(out).contains("no clang"));
        assert!(shape_output("error: test failed, to rerun pass `--lib`\n\nCaused by:\n  process didn't exit successfully: (exit code: 0xc0000005)\n").contains("0xc0000005"));
    }

    #[test]
    fn other_compilers() {
        let go = "# example.com/demo/app\napp\\main.go:6:22: not enough arguments in call to util.Add\n\thave (number, number)\n\twant (int, int, int)\napp\\main.go:7:16: unknown field W in struct literal of type util.Box\n";
        let p = problems(go);
        assert_eq!(p.len(), 2, "{p:#?}");
        assert!(p[0].ends_with("want (int, int, int)") && p[1].starts_with("app\\main.go:7:16"));
        assert_eq!(problems("vet.exe: app\\main.go:6:23: not enough arguments in call to util.Add\n").len(), 1);

        let tsc = "\n> web@1.0.0 typecheck\n> tsc --noEmit\n\nsrc/b.ts(3,5): error TS2345: Argument of type 'string' is not assignable to parameter of type 'A'.\n  Type 'string' is not assignable to type 'B'.\nsrc/c.ts(9,1): error TS2554: Expected 3 arguments, but got 2.\n";
        let p = problems(tsc);
        assert_eq!(p.len(), 2, "{p:#?}");
        assert!(p[0].ends_with("type 'B'."));
        let pretty = "src/b.ts:3:5 - error TS2554: Expected 3 arguments, but got 2.\n\n3     add(1, 2);\n      ~~~\n\nsrc/c.ts:1:1 - error TS1005: ';' expected.\n\n1 x y\n    ~\n\nFound 2 errors in 2 files.\n";
        let p = problems(pretty);
        assert_eq!(p.len(), 2, "{p:#?}");
        assert!(p[0].contains("add(1, 2);") && p[1].ends_with('~'), "{p:#?}");

        let net = "C:\\My App\\Foo.cs(12,34): error CS1002: ; expected [C:\\My App\\x.csproj]\nC:\\My App\\Foo.cs(12,34): error CS1002: ; expected [C:\\My App\\x.csproj]\nC:\\My App\\Foo.cs(1,1): warning CS0168: unused [C:\\My App\\x.csproj]\nMSBUILD : error MSB1009: Project file does not exist.\n";
        let p = problems(net);
        assert_eq!(p.len(), 2, "equal ones once, no warnings: {p:#?}");

        let lint = "\nC:\\p\\src\\a.js\n  3:5  error  'x' is not defined  no-undef\n  9:1  warning  Unexpected console statement  no-console\n\n✖ 2 problems (1 error, 1 warning)\n";
        assert!(problems(lint)[0].contains("no-undef"), "{:#?}", problems(lint));

        let py = "*** Error compiling 'a.py'...\n  File \"a.py\", line 1\n    def f(:\n          ^\nSyntaxError: invalid syntax\n\n";
        assert_eq!(problems(py).len(), 1);
        assert!(problems(py)[0].ends_with("SyntaxError: invalid syntax"));
        let node = "C:\\p\\a.js:1\nconst x = (1 + ;\n               ^\n\nSyntaxError: Unexpected token ';'\n    at wrapSafe (node:internal/modules/cjs/loader:1763:18)\n";
        assert_eq!(problems(node).len(), 1, "{:#?}", problems(node));
        assert!(problems(node)[0].contains("Unexpected token"));
        assert_eq!(problems("12:30:45 INFO started\nhttp://127.0.0.1:3000: ok\nall good"), Vec::<String>::new());
    }

    #[test]
    fn failed_tests_are_kept_one_by_one() {
        let libtest = "\nrunning 2 tests\n. 1/2\nb::tests::twices --- FAILED\n\nfailures:\n\n---- b::tests::twices stdout ----\n\nthread 'b::tests::twices' (4584) panicked at src\\b.rs:7:19:\nassertion `left == right` failed: 2 doubled\n  left: 4\n right: 5\nnote: run with `RUST_BACKTRACE=1` environment variable to display a backtrace\n\n---- b::tests::other stdout ----\n\nthread 'b::tests::other' (99) panicked at src\\b.rs:9:1:\nboom\n\n\nfailures:\n    b::tests::other\n    b::tests::twices\n\ntest result: FAILED. 1 passed; 2 failed; 0 ignored\n\nerror: test failed, to rerun pass `-p demo --lib`\n";
        let p = problems(libtest);
        assert_eq!(p.len(), 2, "{p:#?}");
        assert!(p[0].contains(" right: 5") && p[1].ends_with("boom"));

        let pytest = "F.                                                                       [100%]\n================================== FAILURES ===================================\n__________________________________ test_add ___________________________________\ntests\\test_calc.py:4: in test_add\n    assert add(1, 2) == 3\nE   assert -1 == 3\nE    +  where -1 = add(1, 2)\n============================== warnings summary ===============================\n..\\anyio\\pytest_plugin.py:14\n  C:\\anyio\\pytest_plugin.py:14: PytestRemovedIn10Warning: renamed\n=========================== short test summary info ===========================\nFAILED tests/test_calc.py::test_add - assert -1 == 3\n1 failed, 1 passed, 1 warning in 0.33s\n";
        let p = problems(pytest);
        assert_eq!(p.len(), 1, "{p:#?}");
        assert!(p[0].contains("where -1 = add(1, 2)") && !p[0].contains("anyio"), "{}", p[0]);

        let go = "--- FAIL: TestAdd (0.00s)\n    --- FAIL: TestAdd/small (0.00s)\n        util_test.go:7: got 3, want 4\nFAIL\nFAIL\texample.com/demo/util\t0.531s\nFAIL\n";
        let p = problems(go);
        assert_eq!(p.len(), 1, "{p:#?}");
        assert!(p[0].contains("TestAdd/small") && p[0].ends_with("want 4"));

        let vitest = " ❯ src/a.test.ts (2 tests | 1 failed) 5ms\n   × adds 3ms\n\n⎯⎯⎯⎯⎯⎯⎯ Failed Tests 1 ⎯⎯⎯⎯⎯⎯⎯\n\n FAIL  src/a.test.ts > adds\nAssertionError: expected 3 to be 4 // Object.is equality\n\n- 4\n+ 3\n\n ❯ src/a.test.ts:5:21\n      5|   expect(add(1, 2)).toBe(4)\n       |                     ^\n\n⎯⎯⎯⎯⎯⎯⎯⎯⎯⎯⎯⎯[1/1]⎯\n\n Test Files  1 failed (1)\n      Tests  1 failed (1)\n";
        let p = problems(vitest);
        assert_eq!(p.len(), 1, "{p:#?}");
        assert!(p[0].contains("toBe(4)") && !p[0].contains("Test Files"));

        let jest = "FAIL src/a.test.js\n  ● adds\n\n    expect(received).toBe(expected) // Object.is equality\n\n    Expected: 4\n    Received: 3\n\n      at Object.toBe (src/a.test.js:2:15)\n\n  ● subtracts\n\n    boom\n\nTest Suites: 1 failed, 1 total\nTests:       2 failed, 2 total\n";
        let p = problems(jest);
        assert_eq!(p.len(), 2, "{p:#?}");
        assert!(p[0].contains("FAIL src/a.test.js") && p[0].contains("Received: 3"));
    }

    #[test]
    fn long_outputs_keep_whole_problems_within_the_limit() {
        let one = |i: usize| format!("src\\f{i}.go:{i}:1: undefined: thứ{i}\n\twant ({})\n", "int, ".repeat(60));
        let many: String = (1..=60).map(one).collect();
        let s = shape_output(&many);
        assert!(s.chars().count() <= MAX_SHAPED, "{}", s.chars().count());
        assert!(s.starts_with(one(1).trim_end()) && s.contains("Also:\n- src\\f") && s.contains("more)"), "{s}");
        // One giant problem keeps both ends; nothing is cut inside a character.
        let s = shape_output(&format!("error: đầu {} cuối", "ữ".repeat(20_000)));
        assert!(s.starts_with("error: đầu") && s.ends_with("cuối") && s.chars().count() <= MAX_SHAPED);
        // No known shape: the output without its progress lines.
        let s = shape_output("   Compiling a v1\n> web@1 check\n> node check.js\n\n\nok.txt is missing\n\n\nsee above");
        assert_eq!(s, "ok.txt is missing\n\nsee above");
        let s: String = (0..1000).map(|i| format!("line{i}\n")).collect();
        let c = clip_output(&s, 300);
        assert!(c.starts_with("line0") && c.ends_with("line999\n") && c.contains("omitted"));
    }

    #[test]
    fn a_missing_tool_is_not_a_failure() {
        for t in [
            "cargo : The term 'cargo' is not recognized as the name of a cmdlet\nExit code: 1",
            "Python was not found; run without arguments to install from the Microsoft Store, or disable this shortcut",
            r"C:\Python312\python.exe: No module named pytest",
            "npm error could not determine executable to run\nnpm error A complete log of this run can be found in: x",
            "error: linker `link.exe` not found\n  |\n  = note: program not found",
            "npm error code ENOTFOUND\nnpm error request to https://registry.npmjs.org/x failed",
            "error: failed to remove file `C:\\p\\target\\debug\\app.exe`\n\nCaused by:\n  Access is denied. (os error 5)",
        ] {
            assert!(toolchain_missing(t), "{t}");
        }
        for t in ["error[E0425]: x\nExit code: 101", "panicked: Access is denied. (os error 5)", "E   ModuleNotFoundError: No module named 'pkg'\n1 error in 0.4s", "assertion failed", ""] {
            assert!(!toolchain_missing(t), "{t}");
        }
    }

    #[test]
    fn files_are_found_however_they_are_written() {
        let f = Path::new(r"C:\Dự án\app\src\coding\a.rs");
        for t in [r"src\coding\a.rs:3:5", "src/coding/a.rs(3,5)", "--> coding/a.rs:1:1", "a.rs:3", "./a.rs:3", r#"File "C:\Dự án\app\src\coding\a.rs", line 3"#, "at file:///C:/Dự án/app/src/coding/a.rs:3:5", "(a.rs:1)", "../coding/a.rs:1"] {
            assert!(names_file(t, f), "{t}");
        }
        for t in [r"src\other\a.rs:3:5", "lib/a.rs", "ba.rs:3", "a.rst", "a.rs.bak", "x-a.rs", "mycoding/a.rs", "", "coding/b.rs"] {
            assert!(!names_file(t, f), "{t}");
        }
        if cfg!(windows) {
            assert!(names_file(r"c:\dự ÁN\app\SRC\coding\A.rs:1", f));
        }
        assert!(names_file(r"src\a.rs:1:1", Path::new(r"\\?\C:\p\src\a.rs")));
    }

    #[test]
    fn a_moved_problem_is_still_the_same() {
        let a = "error[E0609]: no field `x` on type `P`\n --> src\\b.rs:3:33\n  |\n3 | p.x\n  |   ^";
        let b = "error[E0609]: no field `x` on type `P`\n --> src\\b.rs:17:33\n   |\n17 | (p).x\n   |     ^";
        assert_eq!(fingerprint(a), fingerprint(b));
        assert_ne!(fingerprint(a), fingerprint(&a.replace("`x`", "`y`")));
        assert_ne!(fingerprint("x: left: 4\n right: 5"), fingerprint("x: left: 6\n right: 5"), "another wrong value is another problem");
        assert_eq!(fingerprint("thread 't' (4584) panicked at a.rs:7:19:\nboom in 1.5s"), fingerprint("thread 't' (12) panicked at a.rs:9:1:\nboom in 22 ms"));
        let dir = std::env::temp_dir().join(format!("punibot-code-at-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("b.ts"), "let a;\nadd(1, 2);\n").unwrap();
        assert_eq!(code_at("b.ts(2,1): error TS2554: Expected 3 arguments, but got 2.", &dir), "add(1, 2);\n");
        assert_eq!(code_at("gone.ts(2,1): error TS1: x", &dir), "");
        assert!(has_place(a) && has_place("b.ts(2,1): error TS1: x") && has_place("  File \"a.py\", line 1") && !has_place("error: ok.txt is missing"));
        let _ = std::fs::remove_dir_all(dir);
    }
}
