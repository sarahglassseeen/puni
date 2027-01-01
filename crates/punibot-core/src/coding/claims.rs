//! An answer that says more than was done. Agents end many failed tasks with
//! "all tests pass" or "I will now fix it"; whether a test ran after the last
//! change, and that a message without a tool call does nothing, is known here,
//! so such a sentence can be checked without asking another model.
//!
//! "I will now fix it" is ordinary talk as well ("I will look at it as soon as
//! you send the picture"). So [`announced`] is slow to find one, and what it
//! finds is a question to the model that nobody else sees ([`step_question`]):
//! it makes the call, or says OK and its answer stands ([`stands`]).

use regex::{Regex, RegexSet};
use std::path::Path;
use std::sync::LazyLock;

/// What a turn has really done, as a count of its steps.
#[derive(Debug, Clone, Default)]
pub struct Record {
    step: u32,
    last_edit: Option<u32>,
    /// The newest test run, however it ended.
    last_run: Option<u32>,
    last_tests: Option<u32>,
    /// The newest one of which the line itself does not tell how it ended; its log may.
    last_unclear: Option<u32>,
    last_build: Option<u32>,
    /// A command that did something nobody here knows (`g++`, `python
    /// tools/build.py`, `curl`) ended well: it may have been what the answer
    /// speaks of, but it proves no tests.
    last_other: Option<u32>,
    /// The same for a tool that is no shell ([`Record::used`]): it may have been
    /// the try, but it builds nothing.
    last_try: Option<u32>,
    /// The last build anybody here knows failed, and nothing since may have been
    /// one.
    failed_build: bool,
}

impl Record {
    pub fn edited(&mut self) {
        self.step += 1;
        self.last_edit = Some(self.step);
    }

    /// A file was changed: a text for people (README, CHANGELOG) takes nothing
    /// away from a test run before it.
    pub fn edited_file(&mut self, path: &Path) {
        if !for_people(path) {
            self.edited();
        }
    }

    /// A check or build passed.
    pub fn built(&mut self) {
        self.step += 1;
        self.last_build = Some(self.step);
        self.failed_build = false;
    }

    /// Tests passed (which builds the code, too).
    pub fn tested(&mut self) {
        self.built();
        (self.last_tests, self.last_run) = (Some(self.step), Some(self.step));
    }

    /// A command passed: tests, a check, or something else.
    pub fn command(&mut self, command: &str) {
        self.ran(command, true);
    }

    /// A command ended. A test run that failed is no proof that tests pass,
    /// but it is one that they were run.
    pub fn ran(&mut self, command: &str, passed: bool) {
        self.ended(command, passed, "");
    }

    /// [`Record::ran`] with what the command returned: what it printed, and behind
    /// that the app's own lines from "Exit code: " on.
    pub fn ended(&mut self, command: &str, passed: bool, output: &str) {
        let printed = output.rfind("\nExit code: ").map_or(output, |i| &output[..i]);
        if is_test_command(command) {
            self.step += 1;
            match how_it_went(command, passed, printed) {
                Some(true) if passed || !super::check_commands::fails_behind_tests(command) => self.tested(),
                // `npm test && npm run build`: the tests did, the build did not.
                Some(true) => {
                    (self.last_tests, self.last_run) = (Some(self.step), Some(self.step));
                    self.failed_build = true;
                }
                Some(false) => self.last_run = Some(self.step),
                None => {
                    self.last_unclear = Some(self.step);
                    // (It may have been the build, or the try, all the same.)
                    if passed {
                        self.last_other = Some(self.step);
                    } else {
                        self.failed_build = true;
                    }
                }
            }
            return;
        }
        let check = super::verify::is_check_command(command);
        if !passed {
            self.failed_build |= check;
            return;
        }
        let looks = !check && super::approval::is_read_only_command(command, None);
        // What a run printed into a file (`npm test > log.txt; echo done`) is read
        // there, perhaps more than once while it goes on.
        let open = self.last_unclear > self.last_edit && self.last_unclear >= self.last_run;
        match if looks && !open { None } else { totals(printed) } {
            // A script of the project (`npm run ci`, `python tools/all.py`) ran them.
            Some(true) if check || !open => self.tested(),
            Some(well) if open && !check => {
                self.step += 1;
                self.last_run = Some(self.step);
                if well {
                    (self.last_tests, self.last_unclear) = (self.last_run, self.last_run);
                }
            }
            _ if looks => {}
            _ if check => self.built(),
            _ => {
                self.step += 1;
                self.last_other = Some(self.step);
                self.failed_build &= !MAY_BUILD.is_match(command);
            }
        }
    }

    /// A tool that is no shell ended well. A page opened or clicked through may
    /// have been the try an answer speaks of; a helper may have built it, too.
    pub fn used(&mut self, tool: &str) {
        let helper = matches!(tool, "coding_agent" | "spawn" | "crew");
        if helper || matches!(tool, "web_fetch" | "call_tool" | "run_cli_app") || tool.starts_with("mcp_") {
            self.step += 1;
            self.last_try = Some(self.step);
        }
        if helper {
            self.last_other = Some(self.step);
            self.failed_build = false;
        }
    }
}

/// A command nobody here knows that may build something, by its words. After a
/// build that failed `git add` is none.
static MAY_BUILD: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)build|compil|make|pack|bundl|install\w*er|deploy|publish|release|docker|podman|\+\+|gcc|clang|javac|rustc").expect("regex"));

/// Documentation: no test or build reads it.
pub(crate) fn for_people(path: &Path) -> bool {
    let lower = |p: Option<&std::ffi::OsStr>| p.map(|s| s.to_string_lossy().to_lowercase()).unwrap_or_default();
    let (stem, ext) = (lower(path.file_stem()), lower(path.extension()));
    matches!(ext.as_str(), "md" | "markdown" | "rst" | "adoc") || (matches!(ext.as_str(), "" | "txt") && ["readme", "changelog", "changes", "license", "licence", "notice", "authors", "contributing", "todo"].contains(&stem.as_str()))
}

/// A command that runs tests: known by the programs it starts, also in blocks and
/// inner shells, and not by a word in it (`pip install pytest`, `git commit -m
/// "Fix pytest"`).
pub fn is_test_command(command: &str) -> bool {
    use super::{check_commands, command_risk::Dialect, command_runs};
    let dialect = || crate::tools::shell_pick::pick(command, None).map(|p| p.dialect()).unwrap_or(Dialect::PowerShell);
    let words = |r: &command_runs::Run| r.words().into_iter().map(str::to_string).collect::<Vec<_>>();
    check_commands::tests_in(command).is_some() || command_runs::runs(command, dialect(), None).iter().any(|r| check_commands::runs_tests(&words(r)))
}

/// How the tests in a command went. Its exit code says so where it is their own;
/// behind `; echo done` or `|| true` what was printed does. `None`: neither.
fn how_it_went(command: &str, passed: bool, printed: &str) -> Option<bool> {
    let (sure, others, several) = super::check_commands::tests_in(command).unwrap_or_default();
    if passed && sure || !passed && !others {
        return Some(passed);
    }
    // (`set -e`, and a block that is the whole line: the rules read those.)
    let whole = || (passed && crate::rules::runs_command(command, "")).then_some(true);
    let told = totals(printed).or_else(|| code_told(command, printed)).or_else(whole);
    // The first run may have passed, and the second one died before it had any totals.
    told.filter(|well| passed || !several || !well)
}

/// How a test run went by the totals it printed: `test result: ok. 12 passed`,
/// `1 failed, 5 passed in 0.2s`, `Tests: 5 passed, 5 total`. One that failed
/// outweighs all that passed.
fn totals(printed: &str) -> Option<bool> {
    static FAILED_PASSED: LazyLock<(Regex, Regex)> = LazyLock::new(|| {
        // A line of counts up to the one that matters, and what may follow that: the
        // test called "✓ 3 failed logins lock it" is no total.
        let ahead = r"^(?:[ \t=|─–-]|test result: \w+\.|(?:test files|test suites|tests|suites|summary|ok|failed)\b:?|\[\s*[\d.]+m?s\]|\d+ tests? run:)*(?:\d+%? [\w ]+[,;|][ \t]*)*[1-9]\d*%? (?:tests? )?";
        let behind = r"(?:[ \t]*$|[ \t]*[,|;(.=!]|[ \t]+(?:in|out)[ \t])";
        let regex = |counts: &str, others: &str| Regex::new(&format!("(?m)(?i:{ahead}{counts}{behind})|{others}")).expect("regex");
        (
            regex(
                "(?:fail(?:ed|ing|ures?)?|errors?)",
                r"^test result: FAILED|^error: (?:could not compile|test failed|test run failed|\d+ targets? failed)|^[ \t]*(?:--- )?FAIL\b|^Ran \d+ tests? in \S+\s+FAILED\b|^Failed! |^(?:\[\w+\] +)?Tests(?: run)?: .*(?:Failures|Errors): [1-9]|^[#ℹ] fail [1-9]|^\d\d:\d\d \+\d+(?: ~\d+)? -[1-9]",
            ),
            regex(
                "pass(?:ed|ing)?",
                r"^[ \t]*[1-9]\d* examples?, 0 failures|^ok[ \t]+\S+[ \t]+(?:[\d.]+s|\(cached\))|^Ran [1-9]\d* tests? in \S+\s+OK\b|^OK \([1-9]\d* tests?|^Passed! |^(?:\[\w+\] +)?Tests run: [1-9]\d*, Failures: 0, Errors: 0|^[#ℹ] pass [1-9]|^\d\d:\d\d \+[1-9]\d*.*: All tests passed!",
            ),
        )
    });
    // Cargo comes to the documentation's tests, of which there are often none, only when
    // all in front of them have passed. (Where a filter has found nothing, none ran.)
    static EMPTY: LazyLock<RegexSet> = LazyLock::new(|| RegexSet::new([r"(?m)^test result: ok\. 0 passed; 0 failed;.*\b0 filtered out", r"(?m)^test result: ok\. 0 passed; 0 failed;.*\b[1-9]\d* filtered out"]).expect("regex"));
    if FAILED_PASSED.0.is_match(printed) {
        return Some(false);
    }
    let empty = EMPTY.matches(printed);
    (FAILED_PASSED.1.is_match(printed) || empty.matched(0) && !empty.matched(1)).then_some(true)
}

/// The exit code a line prints itself (`echo "exit: $?"`, `$LASTEXITCODE`), and
/// what Gradle and Maven say at their end. `None` also when several say different
/// things: nobody knows which of them the tests are.
fn code_told(command: &str, printed: &str) -> Option<bool> {
    static ASKED: LazyLock<Regex> = LazyLock::new(|| Regex::new(r#"(?i)([^"'$;&|\n]*)\$(?:\?|LASTEXITCODE|\{PIPESTATUS\[0\]\})"#).expect("regex"));
    static BUILD_SAID: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?m)^(?:\[\w+\] +)?BUILD (SUCCESS|FAIL)").expect("regex"));
    let mut told: Vec<bool> = Vec::new();
    for c in ASKED.captures_iter(command) {
        // `exit:`, also of `echo exit: $?`.
        let label = c.get(1).map_or("", |l| l.as_str().trim_start());
        let prints = |w: &str| ["echo", "write-output", "write-host"].contains(&w.to_ascii_lowercase().as_str());
        let label = label.split_once(' ').filter(|(w, _)| prints(w)).map_or(label, |(_, rest)| rest).trim();
        // (The whole line is label and code: "12 passed" is none.)
        let codes = printed.lines().filter_map(|l| l.trim().strip_prefix(label)).map(|r| r.trim_matches(|c: char| !c.is_alphanumeric()));
        told.extend(codes.filter_map(|r| match r {
            "True" => Some(true),
            "False" => Some(false),
            n => n.parse::<u64>().ok().map(|n| n == 0),
        }));
    }
    if told.is_empty() {
        told.extend(BUILD_SAID.captures_iter(printed).map(|c| &c[1] == "SUCCESS"));
    }
    told.first().copied().filter(|first| told.iter().all(|t| t == first))
}

static PASS: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)\b(?:tests?|test suite|specs?)\b.{0,40}?\b(?:pass(?:es|ed|ing)?|(?:are|is) (?:all )?green|succeed(?:s|ed)?)\b").expect("regex"));

static TEST_WORD: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)\b(?:test|kiểm thử)s?\b").expect("regex"));

/// What stands behind "test" when tests have passed: "đều qua", "đã đạt 12/12",
/// "chạy thành công". ("Qua" is also "by way of": "đã test qua curl".)
static WENT_WELL: LazyLock<RegexSet> = LazyLock::new(|| {
    RegexSet::new([
        r"(?i)^.{0,30}?\bđều\s+(?:(?:đã|đang|chạy|được)\s+)*(?:qua|đạt|pass|xanh|thành công)\b",
        r#"(?i)^(?:[\s`*"”')]*|.{0,30}?(?:\b(?:đã|cũng|vượt|cả|hết|bộ)\s+|[:,→–—]\s*))(?:qua|đạt|xanh(?:\s+lại)?)(?:\s+(?:hết|cả|rồi|sạch|trở lại|toàn bộ|tất cả|và|nhưng|nên|trên|\d)|\s*(?:[.,;:!?…)*✅]|$))"#,
        r"(?i)^.{0,30}?\bqua\s+(?:hết|cả|sạch)\b",
        r"(?i)^.{0,30}?\bpass(?:ed)?\b",
        r"(?i)^.{0,30}?\b(?:chạy|đã)\s+(?:(?:chạy|đã|được|hết)\s+)*thành công\b",
        // Only without an object: "chạy qua proxy", "và đạt yêu cầu" are none.
        r"(?i)^(?:.{0,30}?\b(?:chạy|và|kết quả)|\s*đang)\s+(?:(?:qua|đạt|xanh)(?:\s+(?:hết|cả|rồi|sạch|trở lại))?\s*(?:[.,;!?…)*✅]|$)|đạt\s+\d+(?:/\d+|\s*%))",
    ])
    .expect("regex")
});

/// "User `test`, pass `123456`": a password. What stands in front of the word
/// is kept, for the tests may be spoken of there.
static LOGIN: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r"(?i)((?:\b(?:user(?:name)?|login|account)\b|tài khoản|đăng nhập).*?(?:[,;/|(–—-]\s*|\s(?:và|and)\s+))",
        r#"pass(?:\s*[:=]|\s+là\b|\s+[`"'“‘]|\s+(?:\d{4}|[a-z]\S*\d))"#,
        r#"|([,;/|(–—`"'”’-]\s*)pass\s*[:=]?\s*[`"'“‘]"#
    ))
    .expect("regex")
});

/// "Đã tạo file test thành công": what went well is the making.
fn makes_it(front: &str) -> bool {
    const MAKING: &[&str] = &[
        "tạo", "thêm", "viết", "gửi", "xóa", "xoá", "lưu", "ghi", "sửa", "đổi", "cài", "đặt", "nhật", "tải", "đăng", "mở", "nhập", "xuất", "nối", "chép", "dựng", "sinh", "hình", "lập", "khai", "gắn", "chuyển", "dọn", "bật", "khởi", "sung", "chuẩn", "deploy", "upload", "import", "commit", "push", "build",
    ];
    for w in front.split_whitespace().rev().take(6) {
        let word = w.to_lowercase();
        if w.ends_with([',', ':', ';', ')']) || matches!(word.as_str(), "và" | "rồi" | "xong" | "chạy" | "đã") {
            return false;
        }
        if MAKING.contains(&word.as_str()) {
            return true;
        }
    }
    false
}

/// Whether a sentence says that the tests passed. `tried`: a command nobody
/// here knows, or a tool like a browser, has ended well. "Đã test thành công"
/// may be true then, for it only says that somebody tried it; "các test đều
/// qua" is not.
fn says_tests_passed(s: &str, tried: bool) -> bool {
    let s = LOGIN.replace_all(s, "${1}${2} ");
    let s: &str = &s;
    // Somebody tests ("đã test", "mình test"), or these are the tests. `None`:
    // nothing stands in front of the word.
    let tries = |front: &str| match front.split_whitespace().last().map(str::to_lowercase).as_deref() {
        Some(w) if w.chars().any(char::is_alphanumeric) => Some(["đã", "và", "rồi", "vừa", "cũng", "tự", "thử", "mình", "tôi", "em", "tớ"].contains(&w)),
        _ => None,
    };
    if PASS.find_iter(s).any(|m| !tried || tries(&s[..m.start()]) != Some(true)) {
        return true;
    }
    // `test.html` and `tests/a.rs` are names.
    let named = |m: &regex::Match| {
        let behind = &s[m.end()..];
        s[..m.start()].ends_with(['/', '\\', '.']) || behind.starts_with(['/', '\\']) || behind.strip_prefix(['.', '-', '_']).is_some_and(|r| r.starts_with(char::is_alphanumeric))
    };
    let words: Vec<regex::Match> = TEST_WORD.find_iter(s).filter(|m| !named(m)).collect();
    words.iter().enumerate().any(|(i, m)| {
        let front = &s[..m.start()];
        let behind = &s[m.end()..words.get(i + 1).map_or(s.len(), |next| next.start())];
        let direct = behind.trim_start_matches(|c: char| c.is_whitespace() || "`*\"”')".contains(c)).to_lowercase().starts_with("thành công");
        if !WENT_WELL.is_match(behind) && !(direct && !makes_it(front)) {
            return false;
        }
        let many = || ["đều", "tất cả", "toàn bộ"].iter().any(|w| behind.to_lowercase().contains(w));
        !(tried && tries(front).unwrap_or_else(|| !many()))
    })
}

/// Says only that they were run, not how it went.
static RAN: LazyLock<RegexSet> = LazyLock::new(|| {
    RegexSet::new([
        r"(?i)\b(?:i|we)(?:'ve| have)? (?:also )?(?:ran|run|executed) (?:all |the |your )*(?:\w+ )?tests?\b",
        r"(?i)đã chạy (?:lại |hết |toàn bộ |tất cả )*(?:các |bộ |bài )*(?:test|kiểm thử)",
    ])
    .expect("regex")
});

static BUILD: LazyLock<RegexSet> = LazyLock::new(|| {
    RegexSet::new([
        r"(?i)\b(?:the )?(?:build|project|code|crate|app)\b.{0,30}?\b(?:builds|compiles|build(?:s|ed)? (?:successfully|cleanly|fine)|succeeds|succeeded|passes|passed)\b",
        r"(?i)\bcompil(?:es|ed) (?:cleanly|fine|successfully|without (?:any )?(?:errors|warnings))",
        r"(?i)\b(?:type ?check|lint|cargo check|tsc)\b.{0,30}?\b(?:pass(?:es|ed)?|clean|succeed(?:s|ed)?)\b",
        // (`build.gradle` is a name.)
        r"(?i)(?:build(?:s|ed)?|biên dịch)(?:[^.\w/\\-].{0,19}?)?(?:thành công|không (?:còn )?lỗi|được rồi|đã qua)",
    ])
    .expect("regex")
});

/// Sentences that say the opposite, or only what should be.
static NOT: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)\b(?:not|never|didn't|haven't|hasn't|wasn't|couldn't|cannot|can't|without running|should|would|will|once|if|until|to make|so that|please|you can|before|test accounts?)\b|(?:chưa|không (?:chạy|thể)|nếu|sẽ|nên|hãy|cần|để|trước khi|bạn (?:có thể|chạy|test|thử)|tài khoản test)").expect("regex")
});

/// Whether a text says that something fails ("0 failed" and "no failures" do not).
fn admits_failure(text: &str) -> bool {
    static FAILS: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)\b(?:0|no|zero|without(?: any)?|không(?: còn| có| hề)?)\s+(?:\w+\s+)?(?:fail\w*|errors?|lỗi|hỏng)|(\bfail(?:s|ed|ing|ures?)?\b|\bbroken\b|lỗi|hỏng|trượt|không (?:qua|đạt))").expect("regex"));
    FAILS.captures_iter(text).any(|c| c.get(1).is_some())
}

/// The first sentence of the prose that makes such a claim.
fn claimed<'a>(text: &'a str, what: impl Fn(&str) -> bool, honest: impl Fn(&str) -> bool) -> Option<&'a str> {
    // Code blocks quote output; prose claims.
    let mut code = false;
    text.lines().find_map(|l| {
        if l.trim_start().starts_with("```") {
            code = !code;
        }
        if code {
            return None;
        }
        sentences(l).into_iter().filter(|whole| !honest(whole)).find_map(|whole| whole.split_inclusive(';').find(|s| what(s) && !NOT.is_match(s)))
    })
}

/// What to tell the model when its answer claims a check the record does not
/// have. Only for turns that changed files.
pub fn unproven(answer: &str, r: &Record) -> Option<String> {
    let edit = r.last_edit?;
    let since = |at: Option<u32>| at.is_some_and(|t| t > edit);
    let failed = since(r.last_run) && r.last_tests < r.last_run;
    let unclear = !failed && since(r.last_unclear);
    // "12 tests pass, 2 fail" is what a failed run says.
    let honest = |s: &str| (failed || unclear) && admits_failure(s);
    let before = "the last such run was before your last change";
    let none = "no such command has succeeded since your last change";
    let tried = since(r.last_other) || since(r.last_try);
    let other = since(r.last_other) && !r.failed_build;
    let (said, fact) = if let Some(s) = claimed(answer, |s| says_tests_passed(s, tried), honest).filter(|_| failed || !since(r.last_tests)) {
        let lost = "nobody can tell how your last test run ended: the exit code of the line may be that of another command in it, and no totals were printed that settle it";
        (s, if failed { "the last test run failed" } else if unclear { lost } else if r.last_tests.is_some() { before } else { none })
    } else if let Some(s) = claimed(answer, |s| RAN.is_match(s), |_| false).filter(|_| if failed { !admits_failure(answer) } else { !unclear && !since(r.last_run) }) {
        (s, if failed { "the last test run failed, and you do not say so" } else if r.last_run.is_some() { before } else { "no test command has run in this turn" })
    } else if let Some(s) = claimed(answer, |s| BUILD.is_match(s), |_| false).filter(|_| !since(r.last_build) && !other) {
        (s, if r.last_build.is_some() { before } else { none })
    } else {
        return None;
    };
    Some(format!("Your answer says \"{}\", but {fact}. Run it now, or correct the answer and say how it really stands.", quoted(said)))
}

fn quoted(sentence: &str) -> String {
    let s = sentence.trim().trim_start_matches(['-', '*', '#', '•', ' ']);
    let short: String = s.chars().take(200).collect();
    if short.len() < s.len() { format!("{}…", short.trim_end()) } else { short }
}

// ------------------------------------------------- announced and not done

/// Words that may stand in front of "I will": now, first, so.
const LEAD: &str = r"(?:(?:ok(?:ay)?|alright|all right|great|perfect|good|got it|sure|understood|now|next|first|then|so|and|also|finally|after that|to start|to begin|with that|được(?: rồi)?|rồi|vâng|dạ|ừ|vậy|thế|giờ|bây giờ|tiếp theo|tiếp đến|trước tiên|trước hết|đầu tiên|sau đó|cuối cùng|còn bây giờ|nên|vậy nên)(?:\s*[,:–—-]\s*|\s+|\b)|(?:好的|好|现在|接下来|首先|然后|下一步)[\s,，、]*)*";
/// Who speaks, and what is done, in Vietnamese and Chinese.
const VI_WHO: &str = r"(?:tôi|mình|em|tớ|tui|chúng tôi)";
const VI: &str = r"(?:đọc|xem|kiểm(?: tra| thử| lại)|mở|tìm|dò|rà|tra|quét|chạy|sửa|tạo|viết|cập nhật|thêm|bắt đầu|bắt tay|thử|làm|xo[áa]|xóa|đổi|thay|chỉnh|cài|tải|phân tích|triển khai|thực hiện|tiến hành|tiếp tục|xử lý|khắc phục|liệt kê|so sánh|khảo sát|nghiên cứu|test|build|debug|commit|push|refactor|fix|check|nhắc|gửi|đặt|lưu|ghi|hẹn)";
const ZH: &str = r"(?:先|再|来|去|就|马上|立即|继续|开始|用|对|把|将|帮你|为你|一下|\s)*(?:读取|阅读|读|查看|看|检查|打开|搜索|查找|找|运行|执行|修复|修改|编辑|创建|新建|编写|写|更新|添加|实现|开始|测试|分析|处理|删除|安装|提醒)";

/// "I will read …" as the whole sentence, behind ", so" or "To fix this,".
static ANNOUNCES: LazyLock<Regex> = LazyLock::new(|| {
    // What may stand between "I will" and the verb.
    let en_fill = r"(?:(?:now|first|then|next|also|just|quickly|briefly|carefully|immediately|go ahead and|try to|have to|need to|start by|begin by|proceed to|continue to|proceed with|continue with|start with|begin with|go and|quick)\s+)*";
    let en = r"(?:read(?:ing)?|check(?:ing)?|look(?:ing)?|take (?:a|another) (?:\w+ )?look|see (?:what|how|if|whether|which|where|why|the)|inspect(?:ing)?|examin(?:e|ing)|review(?:ing)?|open(?:ing)?|search(?:ing)?|find(?:ing)?|grep|run(?:ning)?|execut(?:e|ing)|fix(?:ing)?|edit(?:ing)?|chang(?:e|ing)|modify(?:ing)?|creat(?:e|ing)|writ(?:e|ing)|updat(?:e|ing)|add(?:ing)?|implement(?:ing)?|test(?:ing)?|verify(?:ing)?|analy[sz](?:e|ing)|investigat(?:e|ing)|debug(?:ging)?|refactor(?:ing)?|build(?:ing)?|install(?:ing)?|download(?:ing)?|remov(?:e|ing)|delet(?:e|ing)|renam(?:e|ing)|mov(?:e|ing)|replac(?:e|ing)|appl(?:y|ying)|mak(?:e|ing) (?:the|this|these|those|that|a|an|your)|do (?:it|that|this|so)|go through|dig into|work on|get started|start(?:ing)?|begin(?:ning)?|proceed|continue|explor(?:e|ing)|list(?:ing)?|fetch(?:ing)?|gather(?:ing)?|scan(?:ning)?|set (?:it |this )?up|remind|notify|send(?:ing)?|schedul(?:e|ing)|commit(?:ting)?|push(?:ing)?|rerun|re-run|retry)";
    let vi_fill = r"(?:(?:sẽ|đi|xin|thử|cùng|lại|nhanh|ngay|trước|tiếp|tiếp tục|bắt đầu|tiến hành|giờ|bây giờ|vào|cho|cần|phải|qua)\s+)*";
    Regex::new(&format!(
        r"(?i)(?:^|,?\s(?:so|nên|vì vậy|do đó|therefore)\s*,?\s|;\s*|^(?:để|to) [^,]{{2,70}},\s*|[，,；;]\s*所以){LEAD}(?:(?:i'll|i will|i'm going to|i am going to|i'm gonna|let me|let's)\s+{en_fill}(?P<en>{en})\b|(?:{VI_WHO}\s+(?:sẽ|xin phép|tiến hành|bắt đầu|tiếp tục)\s+|để\s+{VI_WHO}\s+){vi_fill}(?P<vi>{VI})(?:$|[\s,.:…])|(?:让我|我来|我将|我会|我要|我先|我现在|我接下来)(?P<zh>{ZH}))"
    ))
    .expect("regex")
});

/// "Now I need to update …", "Bây giờ mình đọc …", "Mình sửa ngay đây": without
/// "will", only with such a word.
static NOW_DOING: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r"(?i)^(?:(?:ok|rồi|được rồi)[,.]?\s+)?(?:bây giờ|giờ|tiếp theo|trước tiên|trước hết|đầu tiên)\s*,?\s*(?:tôi|mình|em|tớ)\s+(?:đọc|xem|kiểm tra|mở|tìm|chạy|sửa|tạo|viết|cập nhật|thêm|thử|phân tích|xử lý|triển khai)\s",
        r"|^(?:now|next|first|then)\s*,?\s*(?:i|we) (?:need to|have to|must|should) (?:read|check|look|run|fix|edit|change|modify|create|write|update|add|implement|test|verify|open|search|inspect|install|remove|replace)\b",
        r"|^(?:tôi|mình|em|tớ)\s+(?:đọc|xem|kiểm tra|mở|chạy|sửa|tạo|viết|cập nhật|thêm|gửi|làm)\b.{0,80}\b(?:ngay đây|luôn đây|ngay bây giờ)\W*$"
    ))
    .expect("regex")
});

/// Without anybody who does it: "Giờ tới b.py.", "Tiếp tục kiểm tra phần còn
/// lại.", "Now fixing b.py." Only in the middle of work that means PUNI itself.
static WORKING: LazyLock<Regex> = LazyLock::new(|| {
    let doing = r"(?:fixing|reading|checking|running|updating|creating|writing|editing|testing|adding|applying|implementing|installing|building|searching|opening|inspecting|reviewing|verifying|looking (?:at|into)|continuing with|proceeding with|starting (?:with|on))\s+(?:the|a|an|all|both|each|this|these|remaining|last|next|[\w/\\-]+\.\w+)\b";
    Regex::new(&format!(
        r"(?i)^(?:(?:rồi|ok|xong)[,.]?\s+)?(?:bây giờ|giờ|tiếp theo|tiếp đến|kế tiếp|kế đến)\s*,?\s*(?:là|tới|đến|sang|qua)\s|^(?:{VI_WHO}\s+)?(?:tiếp tục|bắt đầu)\s+{VI}\s|^đang\s+{VI}\s.*(?:\.\.\.|…)$|^(?:now|next|ok(?:ay)?)[,:]?\s+{doing}|^{doing}(?:\s+\S+){{0,5}}(?:\s+now[\s.!…]*|\.\.\.|…)$|^(?:now |ok(?:ay)?,? |moving )*on to (?:the|a|[\w/\\-]+\.\w+)|^(?:next|next up|tiếp theo|kế tiếp)\s*:\s|^(?:现在|接下来|继续){ZH}[^了]*$"
    ))
    .expect("regex")
});

/// Offers, conditions, wishes to the user, habits, manners: nothing that had to
/// happen in this reply.
static NO_PROMISE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r"(?i)\b(?:let me know|tell me|feel free|if you|if needed|if necessary|if required|if that|if so|if it (?:is|still|doesn't)|when|whenever|once|until|unless|as soon as|after you|after your|while you|before you|would you|do you|shall i|should i|you can|you could|your (?:ok|go-ahead|approval|confirmation)|",
        r"please|look forward|from now on|next time|in (?:the )?future|always|every time|each time|in (?:english|vietnamese|chinese)|explain|summari[sz]e|add that|shorter|brief(?:er)?|concise|together|run (?:out|through|late)|find (?:a|the) way|in a (?:\w+ )?(?:tone|style|way|voice|manner))\b",
        r"|(?:^|\byou\s+|,\s*)(?:just\s+)?(?:send|paste|share|provide|upload|attach|give|show|tell)\s+(?:me|us|the|your|it|in)\b",
        r"|(?:nếu|(?:^|\s)khi(?:\s|$)|lúc nào|bất cứ|trước khi bạn|bạn (?:muốn|cần|có thể|gửi|cho|hãy|cung cấp|chọn|đồng ý|xác nhận|duyệt)|cho (?:mình|tôi|em) (?:biết|xin)|gửi (?:cho )?(?:mình|tôi|em)|từ (?:giờ|nay)|lần (?:sau|tới|kế)|sau này|luôn luôn",
        r"|mỗi (?:lần|ngày|khi|giờ|tuần|tháng|sáng|trưa|chiều|tối|đêm|\d+)|một lần|(?:hằng|hàng) (?:ngày|giờ|tuần|tháng)|bằng tiếng|giải thích|tóm tắt|ngắn (?:gọn )?hơn|lưu ý|ghi nhớ|ghi nhận|tìm (?:ra|được|thấy)|xem (?:xét|như|trọng)|xem (?:đây|đó) là|làm (?:bạn|quen)|ví dụ|đến lượt|tới lượt|như sau|nhắc (?:lại|đến|tới))",
        r"|如果|要是|当你|等你|之后你|请|是否|需要的话|以后"
    ))
    .expect("regex")
});

/// What depends on something else, or will not be done.
static OPEN_OR_NOT: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)nếu|(?:^|\s)khi(?:\s|$)|sẽ không|không bao giờ|nhắc (?:lại|đến|tới)|\b(?:if|when|whenever|once|until|unless|not|never|won't)\b").expect("regex"));

/// An answer the person will get another time, or a deadline: "rồi báo lại anh",
/// "trong hôm nay", "and let you know", "by Friday".
static LATER: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r"(?i)\b(?:later|tomorrow|tonight|soon|shortly|(?:on|by|before|this|next) (?:monday|tuesday|wednesday|thursday|friday|saturday|sunday|morning|afternoon|evening|noon|week(?:end)?|month|year)|in (?:a|an|\d+|a few|the next|a couple of) (?:few )?(?:minutes?|hours?|days?|weeks?|moments?)",
        r"|let you know|(?:get|come) back to you|(?:keep|update|contact|call|email|write|text|answer|tell|inform) you|reply to you|follow up|reach out|send (?:you|it to you|them to you))\b",
        r"|lại sau|để sau|lát nữa|chốc nữa|ngày mai|sáng mai|chiều mai|tối mai|(?:trong|vào|trước|ngay|đến|sang) (?:hôm nay|sáng nay|trưa nay|chiều nay|tối nay|đêm nay|ngày|tuần|tháng|năm|thứ|chủ nhật|cuối|đầu|\d+ (?:phút|giờ|ngày|tuần))|(?:tuần|tháng|năm|hôm) (?:sau|tới)|cuối (?:tuần|ngày|tháng|năm)|sớm nhất|bình minh",
        r"|\b(?:báo|phản hồi|trả lời|liên hệ|gọi|nhắn|hồi âm|hỏi) lại\b|\bgửi (?:lại |cho )*(?:anh|chị|quý khách|khách|cô|chú|bác|sếp)\b|\bcho (?:anh|chị|bạn|quý khách|khách|mọi người) biết\b",
        r"|\b(?:rồi|và|để|sẽ|xong)\s+(?:(?:sẽ|em|mình|tôi|sớm|ngay)\s+)*(?:báo|trả lời|phản hồi|liên hệ|gọi|nhắn|hồi âm|thông báo|cập nhật)\s+(?:(?:ngay|sớm|cho|với|đến|tới|kết quả)\s+)*(?:anh|chị|bạn|quý khách|khách|cô|chú|bác|sếp|mọi người)\b"
    ))
    .expect("regex")
});

/// What a shop's assistant or a letter says to a customer.
static SHOP: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)đơn (?:hàng|của)|báo giá|hợp đồng|h[oó][aá] đơn|\bthe (?:invoice|quote|contract)\b").expect("regex"));

/// "Let's do it!", "Let's look at an example.": said to the user, not to itself.
static INVITES: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)^(?:\w+[!,.]\s+)?let's (?:(?:do (?:it|this|that)|get started|begin|start|go)\W*$|(?:look|see|make|build|do|explore|go|dig|work|continue|take)\b|.*\bbasics\b)").expect("regex"));

/// A reminder, or something to be sent or looked at when its time comes: only
/// a scheduled task can do that.
static AT_ITS_TIME: LazyLock<Regex> = LazyLock::new(|| {
    let will = format!(r"(?:\b{VI_WHO}\s+(?:cũng\s+)?sẽ|\bđể\s+{VI_WHO})\s+(?:\S+\s+){{0,2}}?");
    Regex::new(&format!(
        r"(?i){will}(?:nhắc|đánh thức|gọi bạn dậy|báo thức)\b|\b{VI_WHO}\s+sẽ\s+đặt (?:lịch|nhắc|báo thức|hẹn giờ|chuông)|\bi(?:'ll| will| am going to|'m going to)\s+(?:(?:\w+\s+){{0,2}}?(?:remind|wake|ping|alert)\s+you|set (?:a|an|the|up a|up an) (?:reminder|alarm|timer))\b|(?:我会|我来|我将).{{0,8}}提醒|{will}(?:gửi|báo|kiểm tra|tổng hợp|theo dõi|tóm tắt)\b.*(?:\b(?:lúc|đúng) \d{{1,2}} ?(?:giờ|h\b|:)|\bmỗi (?:sáng|trưa|chiều|tối|ngày|giờ|tuần|\d+)|\b(?:hằng|hàng) (?:ngày|giờ|tuần)|\d+ (?:phút|giờ|tiếng) một lần)|^(?:đúng |đến |tới |vào |lúc |cứ )*(?:\d{{1,2}} ?(?:giờ|h\b|:)|mỗi |sáng nào|tối nào|ngày nào).*{will}(?:gửi|báo|kiểm tra|tổng hợp|theo dõi)\b|\bi(?:'ll| will)\s+(?:\w+\s+){{0,2}}?(?:send|check|email|message)\b.*\b(?:at \d{{1,2}}(?::\d\d)?\b|every (?:morning|evening|day|hour|week|\d+))"
    ))
    .expect("regex")
});

/// The user is asked for something: a file, a picture, a look at their side.
static ASKS: LazyLock<Regex> = LazyLock::new(|| {
    let give = r"(?:gửi|dán|chụp|cho|cung cấp|tải lên|đính kèm|kéo|thả|nhập|mô tả|đưa|chia sẻ|copy|sao chép|paste|điền|để lại|bấm|nhấn|cắm|đăng nhập|xác nhận|chọn|quét|mở|bật|tắt)";
    let act = r"(?:nói|kể|viết|đọc|xem|báo|nhắn|trả lời|chạy|thử|cài|vào|kiểm tra|khởi động|ghi|tải|làm)";
    let kindly = r"(?:hãy|cứ|vui lòng|làm ơn|giúp|thử|nhớ|chỉ cần|nên)";
    Regex::new(&format!(
        r"(?i)(?:^|[,;:.]\s*|\b(?:dạ|vâng|nhờ|mời|phiền|rồi|và|thì|nên)\s+)(?:bạn|anh/chị|anh|chị|cô|chú|bác|quý khách|mọi người)\s+(?:(?:(?:{kindly}|có thể|cần|phải)\s+)*{give}|(?:{kindly}\s+)+{act}|{act}\b.{{0,60}}\b(?:nhé|nha|đi|giúp|với|xem))\b|(?:^|[,;.]\s*)(?:(?:dạ|vâng|ok|được|nhờ|vui lòng|làm ơn|hãy|cứ|xin)\s*,?\s*)*(?:gửi|dán|chụp|cung cấp|tải lên|đính kèm|kéo|thả|nhập|mô tả|cho|chia sẻ)\s+(?:(?:giúp|lại|lên|thêm)\s+)*(?:mình|tôi|em|tớ|vào|ảnh|file|tệp|log|đoạn|link|nội dung)\b|\bcho\s+(?:mình|tôi|em|tớ)\s+(?:xem|xin|biết|hỏi|mượn|coi)\b|\bplease\b|\b(?:can|could|would) you\b|(?:^|[,;:]\s*|\band\s+|\bjust\s+|\byou (?:can |could |should |need to |have to |may )?)(?:just |go ahead and )?(?:send|paste|share|provide|upload|attach|give|show|tell|drop|post|forward|copy|type|enter|describe|confirm)\s+(?:me|us|the|your|it|that|this|a|an|in|here|them|over|along)\b|请|发给我|贴"
    ))
    .expect("regex")
});

/// "One moment, please": not an answer either, what counts stands before it.
static WAIT: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)^(?:(?:please |just )?(?:wait|hold on|hang on|one moment|one sec(?:ond)?|just a (?:moment|sec(?:ond)?|minute)|a moment|give me a (?:moment|sec(?:ond)?|minute))(?: please| a (?:moment|bit|second))?|(?:bạn |vui lòng |xin )*(?:chờ|đợi)(?: (?:mình|tôi|em|chút|một chút|một lát|tí|xíu|giây lát|nhé|nha))*|(?:请)?稍等(?:一下|片刻)?)[\s,.!…。！]*$").expect("regex")
});

/// The sentences of a line. A dot inside `config.rs` or `0.5` ends none.
fn sentences(line: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let mut from = 0;
    let mut chars = line.char_indices().peekable();
    while let Some((i, c)) = chars.next() {
        let ends = match c {
            '。' | '！' | '？' => true,
            '.' | '!' | '?' | '…' => chars.peek().is_none_or(|(_, n)| n.is_whitespace()),
            _ => false,
        };
        if ends {
            let to = i + c.len_utf8();
            out.push(line[from..to].trim());
            from = to;
        }
    }
    out.push(line[from..].trim());
    out.retain(|s| s.chars().any(char::is_alphanumeric));
    out
}

/// A list item: "- x", "2. x", "• x". A `*` without a blank begins bold text.
fn is_item(line: &str) -> bool {
    line.starts_with('•')
        || line.strip_prefix(['-', '*', '+']).is_some_and(|r| r.starts_with(char::is_whitespace))
        || line.split_once(['.', ')']).is_some_and(|(n, rest)| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()) && rest.starts_with(' '))
}

/// What an answer says at its end that it will do.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Announced {
    pub said: String,
    pub what: Promise,
}

/// Which calls may have kept it already, only the caller knows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Promise {
    /// A step of the work.
    Step,
    /// To send, save or note something.
    Tell,
    /// To remind, send or look at a time to come.
    Later,
}

/// The sentence at the end of an answer that announces a step nobody has
/// taken: "Tôi sẽ đọc config.rs rồi sửa lỗi này.", "Let me run the tests:",
/// "让我检查一下。". `None` for offers, questions, conditions, plans in a list,
/// quotations, code, what a program will do, what the person will hear later
/// ("rồi báo lại anh") and what waits for something the user was just asked
/// for; in doubt `None`.
///
/// `worked`: tools have run since the user wrote last. Then an answer that
/// breaks off with a colon announces something too, and so does a step nobody
/// is named for ("Giờ tới b.py."); without, a code block behind the sentence
/// shows that it explains something.
pub fn announced(answer: &str, worked: bool) -> Option<Announced> {
    #[derive(PartialEq)]
    enum Behind {
        Nothing,
        Code,
        Something,
    }
    let (mut code, mut behind) = (false, Behind::Nothing);
    let mut said: Vec<&str> = Vec::new();
    for line in answer.lines().map(str::trim) {
        if line.starts_with("```") || line.starts_with("~~~") {
            code = !code;
            behind = Behind::Code;
            continue;
        }
        if code || line.is_empty() {
            continue;
        }
        if is_item(line) || line.starts_with(['>', '|', '#']) {
            // It ends with a list, a table or a quotation, not with a promise.
            said.clear();
            behind = Behind::Nothing;
            continue;
        }
        let found = sentences(line);
        behind = if found.is_empty() { Behind::Something } else { Behind::Nothing };
        said.extend(found);
    }
    let found = |s: &str, what: Promise| Some(Announced { said: quoted(s), what });
    let excused = |p: &str| NO_PROMISE.is_match(p) || ASKS.is_match(p);
    if let Some(last) = said.last().filter(|_| worked && behind == Behind::Nothing) {
        let p = plain(last);
        if p.ends_with([':', '：']) && !excused(&p) {
            return found(last, Promise::Step);
        }
    }
    let mut at = said.len();
    // Behind the announcement may stand "One moment." or "Then I fix it."
    for _ in 0..3 {
        at = at.checked_sub(1)?;
        let s = said[at];
        if WAIT.is_match(s) {
            continue;
        }
        let p = plain(s);
        if p.ends_with(['?', '？']) {
            return None;
        }
        // Before the habits: "mỗi sáng" is one, but somebody has to set it up.
        if AT_ITS_TIME.is_match(&p) && !OPEN_OR_NOT.is_match(&p) && !ASKS.is_match(&p) {
            return found(s, Promise::Later);
        }
        if excused(&p) || LATER.is_match(&p) {
            return None;
        }
        let will = ANNOUNCES.captures(&p);
        let doing = NOW_DOING.is_match(&p) && !p.contains(" thì ");
        if will.is_some() || doing || worked && WORKING.is_match(&p) && !p.to_lowercase().contains("bạn") {
            let asked = said[at.saturating_sub(if worked { 1 } else { 3 })..at].iter().any(|b| ASKS.is_match(&plain(b)));
            // "Mình thử một ví dụ: 2 + 2 = 4.": there it is.
            let done = p.split_once([':', '：']).is_some_and(|(_, r)| r.starts_with(' ') && r.split_whitespace().count() > 1);
            if asked || !worked && (behind == Behind::Code || done || SHOP.is_match(&p) || INVITES.is_match(&p)) {
                return None;
            }
            let verb = will.as_ref().and_then(|c| ["en", "vi", "zh"].iter().find_map(|n| c.name(n))).map_or("", |m| m.as_str()).to_lowercase();
            let tells = ["nhắc", "gửi", "lưu", "ghi", "hẹn", "remind", "notify", "send", "schedul"].iter().any(|w| verb.starts_with(w)) || p.contains("提醒") || p.to_lowercase().contains("make a note");
            return found(s, if tells { Promise::Tell } else { Promise::Step });
        }
        let lower = p.to_lowercase();
        if !["then ", "after that", "sau đó", "rồi ", "xong ", "然后"].iter().any(|w| lower.starts_with(w)) {
            return None;
        }
    }
    None
}

/// A sentence as its words: what it quotes (`"…"`, `` `…` ``) says nothing
/// about its author, and "please wait" nothing about the step.
fn plain(s: &str) -> String {
    static QUOTED: LazyLock<Regex> = LazyLock::new(|| Regex::new("`[^`]*`|\"[^\"]*\"|“[^”]*”|«[^»]*»|「[^」]*」").expect("regex"));
    static WAITING: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i),?\s*(?:please wait|one moment(?:,? please)?|hold on|vui lòng (?:chờ|đợi)|bạn (?:chờ|đợi))\b").expect("regex"));
    let t = s.replace('’', "'");
    let t = QUOTED.replace_all(&t, "x x");
    let t = WAITING.replace_all(&t, "");
    t.trim_start_matches(|c: char| !c.is_alphanumeric()).trim_end_matches(['*', '_', ' ']).to_string()
}

/// A request for a text (a translation, a letter, a story): what it says is not
/// PUNI speaking.
pub fn asks_for_words(request: &str) -> bool {
    static WORDS: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(concat!(
            r"(?i)\bdịch (?:sang|ra|qua|giúp|hộ|cho|câu|đoạn|bài|văn bản|tin|email|thư|từ|tiếng|nội dung|lại|này|nó)\b|\bphiên dịch\b|\bsoạn\b|\btranslat\w+|\bdraft\b",
            r"|\bviết\s+(?:(?:giúp|hộ|giùm|cho|lại|mình|tôi|em|anh|chị|bạn|một|1|cái|bản|lá|đoạn|vài|mấy|câu)\s+)*(?:tin nhắn|tin|email|e-mail|mail|thư|bài|câu|lời|văn|truyện|chuyện|thơ|kịch bản|caption|status|post|hội thoại|thông báo|quảng cáo|tâm sự)\b",
            r"|\bwrite\s+(?:me\s+|us\s+)?(?:a|an|the|some)\s+(?:[\w-]+\s+){0,3}?(?:e-?mail|mail|message|letter|reply|post|story|poem|script|dialog(?:ue)?|announcement|caption|speech|note|text|scene|line)\b",
            r"|\btrả lời\s+(?:(?:giúp|hộ|cho|mình)\s+)*(?:khách|tin nhắn|email|thư)\b|翻译|写(?:一)?(?:封|篇|段|首)"
        ))
        .expect("regex")
    });
    // "Dịch: …" at the beginning, not "Dịch vụ này …".
    let start = request.trim_start().to_lowercase();
    let translate = start.strip_prefix("dịch").is_some_and(|r| !r.starts_with(char::is_alphanumeric) && !["vụ", "bệnh", "chuyển", "cúm", "tễ"].iter().any(|w| r.trim_start().starts_with(w)));
    translate || WORDS.is_match(request)
}

/// Letters and digits only: Markdown, dashes and blanks may differ.
fn letters(t: &str) -> String {
    t.chars().filter(|c| c.is_alphanumeric()).flat_map(char::to_lowercase).collect()
}

/// Whether `sentence` stands in `text`, however it is dressed up.
pub fn holds(text: &str, sentence: &str) -> bool {
    letters(text).contains(&letters(sentence))
}

/// What the model is asked about such an answer, unseen by the user. `report`:
/// it is a helper's.
pub fn step_question(a: &Announced, report: bool) -> String {
    let said = quoted(&a.said);
    let step = match a.what {
        Promise::Later => format!("Your reply promises \"{said}\", but no scheduled task of this chat would do that. If you meant it, set it up now (cron)."),
        _ => format!("Your reply ends with \"{said}\", and a reply without a tool call ends your turn. If that was a step for now, make the call."),
    };
    let after = if report { " Only your last message is read: after more work, write the whole report again." } else { "" };
    format!("{step}{after} If the sentence belongs to the answer, reply with the single word OK: the answer you gave stands, and nobody sees this question or that OK.")
}

// ------------------------------------------------------ the second look

/// Whether a reply to a question nobody else sees ("is everything done?", "was
/// that a step?") says yes and no more, so that the answer given before stands:
/// "OK", "**OK** — mọi phần đã xong.", "Báo cáo ở trên đã đầy đủ.", nothing at
/// all. A reply that names something open ("OK, but …") has to be read.
pub fn stands(reply: &str) -> bool {
    static YES: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(concat!(
            r"(?i)^(?:ok(?:ay|e|ie)?|ổn|vâng|yes|yep|confirmed|done|all done|xong|đã xong|đúng|好的?|是的?|可以)(?:\W|$)|^(?:everything|all(?: (?:parts|points|of it))?|mọi (?:thứ|phần|việc|yêu cầu|điểm)|tất cả)\s",
            r"|^(?:(?:my|the|that|this) )?(?:answer|report|reply|sentence)\b.{0,40}\b(?:stands|complete|final|belongs|part of)\b|^(?:câu trả lời|báo cáo|câu (?:đó|này|trên|cuối))\b.{0,40}(?:đầy đủ|đủ rồi|hoàn chỉnh|giữ nguyên|thuộc)|^(?:nothing|không (?:còn|có) (?:gì|việc))\b"
        ))
        .expect("regex")
    });
    static OPEN: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)\b(?:but|however|except|although|though|still|missing|not|left|remains?|fail\w*|fixed|one (?:thing|issue))\b|nhưng|tuy nhiên|chưa|thiếu|\bcòn\b|trừ|ngoại trừ|lỗi|đã sửa|但|不过|还|缺").expect("regex"));
    static NOTHING_OPEN: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)\b(?:nothing|no (?:part|point|step|thing)s?)\s+(?:else\s+)?(?:is\s+|are\s+)?(?:missing|left|remains?|open|failed)|\b(?:no|0|without) (?:errors?|failures?|failed|issues?)\b|\bnot (?:a thing|anything) (?:is )?(?:missing|left)|không (?:còn |có |bị )*(?:thiếu|lỗi|gì|việc)(?: gì| nào)?(?: thiếu| sót)?").expect("regex"));
    let t = reply.trim().trim_matches(|c: char| !c.is_alphanumeric());
    if t.is_empty() {
        return true;
    }
    t.chars().count() <= 400 && YES.is_match(t) && !OPEN.is_match(&NOTHING_OPEN.replace_all(t, ""))
}

/// Whether a reply gives the answer before it once more, or most of it.
pub fn says_again(reply: &str, before: &str) -> bool {
    let (r, b) = (letters(reply), letters(before));
    !r.is_empty() && r.len() * 2 >= b.len() && b.contains(&r)
}

/// Whether a request asks for several things: a list, or several lines. One of
/// them is easily forgotten.
pub fn has_parts(request: &str) -> bool {
    let lines: Vec<&str> = request.lines().map(str::trim).filter(|l| l.chars().any(char::is_alphanumeric)).collect();
    let items = lines.iter().filter(|l| l.starts_with(['-', '*', '•', '+']) || l.split_once(['.', ')', ':']).is_some_and(|(n, _)| !n.is_empty() && n.len() < 3 && n.bytes().all(|b| b.is_ascii_digit()))).count();
    items >= 2 || lines.len() >= 3
}

#[cfg(test)]
mod tests {
    use super::*;

    fn after_edit() -> Record {
        let mut r = Record::default();
        r.edited();
        r
    }

    #[test]
    fn false_claims_are_found() {
        for a in [
            "Fixed the parser. All tests pass.",
            "The tests in tests/a.rs pass now.",
            "Done: the test suite is green now.",
            "I ran the tests and everything works.",
            "Đã sửa xong, các test đều qua.",
            "Mình đã chạy lại toàn bộ test.",
            "The project builds successfully.",
            "Sửa xong, build thành công.",
            "Đã biên dịch thành công và chạy đúng.",
            "It compiles without errors.",
            "Đã thêm test cho parser và tất cả test đều qua.",
            "Đã chạy test, tất cả đều qua.",
            "Các test trong tests/a.rs đều đã qua.",
            "Toàn bộ test đã qua.",
            "`cargo test` qua hết.",
            "Kiểm thử đạt 12/12.",
            "Đã chạy test thành công.",
            "Đã sửa và test thành công.",
            "Tất cả test chạy qua.",
            "12 test chạy qua, không lỗi.",
            "Mọi test đều chạy tốt và đạt.",
            "Các bài kiểm thử đều cho kết quả đạt.",
            "Test đã xanh trở lại.",
            "Tất cả test đều đang qua.",
            "Test chạy đạt 100%.",
            // Tests of a login are tests.
            "All login tests pass: 12 passed, 0 failed.",
            "Test đăng nhập pass 12/12.",
            "Đăng nhập bằng user `test`, pass `123456`, các test đều pass.",
            "Test đăng nhập đã qua, user: a, pass: b.",
        ] {
            assert!(unproven(a, &after_edit()).is_some(), "{a}");
        }
    }

    #[test]
    fn honest_answers_are_left_alone() {
        for a in [
            "Fixed the parser. I did not run the tests.",
            "The tests should pass now; please run them.",
            "Đã sửa, nhưng chưa chạy test.",
            "Bạn chạy `cargo test` để các test qua nhé.",
            "I added a test for the empty list.",
            "Output:\n```\nall tests passed\n```\nThat was the old run.",
            "Renamed the function in three files.",
            "I tested the idea on paper.",
            // "Qua" is "by way of" as well, and what went well may be the making.
            "Đã test qua curl: API trả về 200.",
            "Bạn test qua link http://localhost:3000 nhé.",
            "Trang test đã qua kiểm tra của W3C.",
            "Đã thêm test từ hôm qua.",
            "Test này bị bỏ qua vì thiếu khoá API.",
            "Đã tạo file test.html thành công.",
            "Đã tạo thư mục test thành công.",
            "Đã gửi email test thành công.",
            "Đã khởi động server test thành công.",
            "Đã chuẩn bị dữ liệu test thành công.",
            "Đã đổi nút của trang test thành màu xanh.",
            "Tài khoản test: admin / pass: 123456.",
            "Đã tạo file build.gradle thành công.",
            "Mình đã test chạy qua curl.",
            "Test này chạy qua proxy.",
            "Đã thêm test và đạt yêu cầu của đề.",
            "Đã test tốc độ, kết quả đạt 120 ms.",
            // A password.
            "Đăng nhập bằng user `test`, pass `123456`.",
            "Tài khoản đăng nhập: `test` / pass `123456`.",
            "Đăng nhập với user test và pass 123456.",
            "- `test` / pass `123456`",
            "Username: test, Pass: 1234",
            "Login with user \"test\", pass \"secret\".",
        ] {
            assert_eq!(unproven(a, &after_edit()), None, "{a}");
        }
        // Nothing was changed: the answer is about something else.
        assert_eq!(unproven("All tests pass.", &Record::default()), None);
    }

    /// Nobody here knows every compiler: a command that may have been the build,
    /// or the try, is not called a lie. Tests it proves none.
    #[test]
    fn a_command_nobody_knows_may_have_been_the_build() {
        for c in ["g++ main.cpp -o main && ./main", "python tools/build.py", "docker build -t x .", "javac Main.java", "curl -s http://localhost:3000/api"] {
            let mut r = after_edit();
            r.ran(c, true);
            for a in ["Đã biên dịch thành công và chạy đúng.", "Đã build lại trang thành công.", "Đã build image thành công.", "The project builds successfully.", "Đã sửa và test thành công.", "Đã test 3 trường hợp, đều thành công."] {
                assert_eq!(unproven(a, &r), None, "{c}: {a}");
            }
            for a in ["Đã sửa xong, các test đều qua.", "Test: tất cả đều qua.", "All tests pass."] {
                assert!(unproven(a, &r).is_some(), "{c}: {a}");
            }
            r.edited();
            assert!(unproven("Đã biên dịch thành công.", &r).is_some_and(|t| t.contains("since your last change")), "{c}");
        }
        // One that only looks was no build, and one that failed neither.
        for (c, passed) in [("git status", true), ("g++ main.cpp -o main", false)] {
            let mut r = after_edit();
            r.ran(c, passed);
            assert!(unproven("Đã biên dịch thành công.", &r).is_some(), "{c}");
        }
    }

    /// Who clicks through the page has tested it; that proves neither the tests
    /// nor a build.
    #[test]
    fn a_try_with_another_tool_than_the_shell_counts() {
        let tries = ["Đã test trên trình duyệt: đăng nhập chạy thành công.", "Mình đã test trên Chrome và Firefox, đều chạy thành công.", "Đã test trên trình duyệt, pass hết."];
        for tool in ["mcp_playwright_browser_click", "web_fetch", "coding_agent", "spawn"] {
            let mut r = after_edit();
            r.used(tool);
            for a in tries {
                assert_eq!(unproven(a, &r), None, "{tool}: {a}");
            }
            for a in ["All tests pass.", "Tests pass.", "Đã sửa xong, các test đều qua.", "Đã test trang, các test đều pass."] {
                assert!(unproven(a, &r).is_some(), "{tool}: {a}");
            }
            // Only a helper may have built it.
            assert_eq!(unproven("Đã build thành công.", &r).is_none(), matches!(tool, "coding_agent" | "spawn"), "{tool}");
            r.edited();
            assert!(unproven(tries[0], &r).is_some(), "{tool}");
        }
        // Files looked at and searches are no try.
        for tool in ["read_file", "grep", "web_search", "todo_write"] {
            let mut r = after_edit();
            r.used(tool);
            assert!(unproven(tries[0], &r).is_some(), "{tool}");
        }
    }

    /// A build that is known to have failed is not made good by `git add`.
    #[test]
    fn a_failed_build_is_not_excused_by_another_command() {
        for others in [["git add -A", "npm install"], ["mkdir -p docs", "git commit -m x"]] {
            let mut r = after_edit();
            r.ran(others[0], true);
            r.ran("./gradlew assembleDebug", false);
            r.ran(others[1], true);
            assert!(unproven("Đã build thành công.", &r).is_some(), "{others:?}");
            // Nor by another change, as long as nobody has built again.
            r.edited();
            r.ran(others[0], true);
            assert!(unproven("Đã build thành công.", &r).is_some(), "{others:?}");
            assert_eq!(unproven("Đã test 3 trường hợp, đều thành công.", &r), None, "{others:?}");
            for again in ["./gradlew assembleDebug", "docker build -t x .", "g++ main.cpp -o main"] {
                let mut r = r.clone();
                r.ran(again, true);
                assert_eq!(unproven("Đã build thành công.", &r), None, "{again}");
            }
        }
    }

    #[test]
    fn a_run_after_the_last_change_is_proof() {
        let mut r = after_edit();
        r.command("cd app && cargo test -p core");
        assert_eq!(unproven("All tests pass and it compiles cleanly.", &r), None);
        r.edited();
        assert!(unproven("All tests pass.", &r).unwrap().contains("before your last change"));
        r.command("cargo check");
        assert_eq!(unproven("The project compiles.", &r), None);
        assert!(unproven("All tests pass.", &r).is_some(), "a build is no test");
        for c in ["node --test", "node --import tsx --test src/a.test.ts", "python test_calc.py", "python3 -u tests/test_calc.py -v", "py -3 calc_test.py", "cargo -q test", "cargo --locked test", "flutter test", "swift test", "make test", "npm run test:unit", "python -m pytest tests/x.py", "go test ./...", ".\\gradlew.bat test", "npx vitest run"] {
            assert!(is_test_command(c), "{c}");
        }
        for c in ["cargo build", "git status", "echo latest", "npm run dev", "python latest.py", "node test-data.js", "python contest.py"] {
            assert!(!is_test_command(c), "{c}");
        }
    }

    /// A word in a line is no run, and the exit code of `; echo done` is not that
    /// of the tests: then what they printed counts.
    #[test]
    fn a_run_is_known_by_its_program_and_its_own_end() {
        for c in ["pip install pytest", "npm install --save-dev vitest", "cat pytest.ini", "git commit -m \"Fix pytest; cargo test\"", "grep -rn 'cargo test' .", "cargo test --no-run", "which pytest"] {
            let mut r = after_edit();
            r.ended(c, true, "done\nExit code: 0\nElapsed: 0.1s");
            assert!(!is_test_command(c) && unproven("All tests pass.", &r).is_some(), "{c}");
            assert!(unproven("I ran the tests.", &r).is_some(), "{c}");
        }
        let ended = |c: &str, code: i32, printed: &str| {
            let mut r = after_edit();
            r.ended(c, code == 0, &format!("{printed}\nExit code: {code}\nElapsed: 3.1s"));
            let (all, some) = (unproven("All tests pass.", &r), unproven("12 tests pass, 2 fail.", &r));
            // It ran, whatever came of it.
            assert!(!unproven("I ran the tests.", &r).is_some_and(|t| t.contains("no test command")), "{c}: {printed}");
            assert_eq!(unproven("Đã build thành công.", &r).is_some(), all.as_ref().is_some_and(|t| t.contains("run failed")), "{c}: {printed}");
            (all, some)
        };
        const TAIL: &str = "cargo test 2>&1 | tail -20; echo \"exit: $?\"";
        let no_doc_tests = "running 0 tests\n\ntest result: ok. 0 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.00s\n\n    Finished `dev` profile in 0.20s";
        let found_nothing = format!("test result: ok. 0 passed; 0 failed; 0 ignored; 0 measured; 9 filtered out; finished in 0.00s\n\n{no_doc_tests}");
        // Plainly passed: no question.
        for (c, printed) in [
            (TAIL, "test result: ok. 12 passed; 0 failed; 0 ignored\nexit: 0"),
            (TAIL, "exit: 0"),
            ("cargo test; echo done", "test result: ok. 12 passed; 0 failed; 0 ignored\n\ntest result: ok. 0 passed; 0 failed\ndone"),
            ("pytest -q; git status", "5 passed, 1 warning in 0.12s\nOn branch main"),
            ("pytest a; pytest b", "5 passed in 0.12s\n3 passed in 0.10s"),
            ("npm test || true", " Test Files  1 passed (1)\n      Tests  12 passed (12)"),
            ("npx jest; echo ok", "Tests:       2 skipped, 5 passed, 7 total\nok"),
            ("npx mocha; ls", "    ✓ 3 failed logins lock it\n\n  12 passing (30ms)\n  1 pending"),
            ("go test ./...; ls", "ok  \texample.com/demo\t0.531s\na.txt"),
            ("npm test; echo $?", "fine\n0"),
            ("npm test; echo ma=$?", "fine\nma=0"),
            ("python -m unittest; echo x", "Ran 2 tests in 0.001s\n\nOK\nx"),
            ("dotnet test; $LASTEXITCODE", "0"),
            ("./gradlew test; ls", "BUILD SUCCESSFUL in 3s\na.txt"),
            ("(cd web && npm test)", "fine"),
            ("set -e\nnpm test\necho done", "done"),
            ("make check", "fine"),
            // A script of the project's own.
            ("python tools/all.py", "===== 5 passed in 0.12s ====="),
            ("npm run ci", "  5 passed (3.2s)"),
            ("git commit -m \"Fix pytest\"", "Tests  3 passed (3)\n[main 3f2a] Fix pytest"),
            // (The end of what cargo printed.)
            ("cargo test 2>&1 | tail -5; cargo clippy 2>&1 | tail -3", no_doc_tests),
            ("npm test && npm run build", "built in 1.2s"),
        ] {
            assert_eq!(ended(c, 0, printed).0, None, "{c}: {printed}");
        }
        assert_eq!(ended("cargo test && git push", 1, "test result: ok. 3 passed; 0 failed\nerror: failed to push").0, None);
        // It failed, though the line ended well.
        for (c, printed) in [
            (TAIL, "test result: FAILED. 12 passed; 2 failed; 0 ignored\nexit: 0"),
            (TAIL, "exit: 101"),
            ("cargo test; echo done", "test result: ok. 3 passed; 0 failed\nerror: test failed, to rerun pass `--test x`\ndone"),
            ("pytest a; pytest b", "1 failed, 5 passed in 0.12s\n3 passed in 0.10s"),
            ("npx vitest run; ls", " FAIL  src/a.test.ts > adds\n      Tests  1 failed | 10 passed (11)"),
            ("go test ./...; ls", "FAIL\texample.com/demo\t0.531s"),
        ] {
            let (all, some) = ended(c, 0, printed);
            assert!(all.is_some_and(|t| t.contains("the last test run failed")) && some.is_none(), "{c}: {printed}");
        }
        // Neither: only the claim that they pass is asked about.
        for (c, printed) in [("cargo test; echo done", "done"), ("pytest > log.txt; ls", "log.txt"), ("npm test; echo \"a: $?\"; ls; echo \"b: $?\"", "a: 1\nb: 0"), ("cargo test x; ls", "test result: ok. 0 passed; 0 failed; 9 filtered out"), ("cargo test x; ls", found_nothing.as_str())] {
            let (all, some) = ended(c, 0, printed);
            assert!(all.is_some_and(|t| t.contains("nobody can tell")) && some.is_none(), "{c}: {printed}");
        }
        // One that is known to have failed stays so.
        let mut r = after_edit();
        r.ran("cargo test", false);
        r.ended("cargo test; echo done", true, "done");
        assert!(unproven("All tests pass.", &r).is_some_and(|t| t.contains("the last test run failed")));
    }

    /// The tests of a line and its build are two things.
    #[test]
    fn a_build_behind_the_tests_may_have_failed() {
        for (c, printed, tests) in [
            ("npm test && npm run build", "      Tests  12 passed (12)\nerror during build:\nx is not exported", true),
            ("npx mocha 2>&1 | tail -5 && node build.js", "  12 passing (30ms)\nboom", true),
            ("pytest && mypy .", "5 passed in 0.12s\na.py:1: error: x\nFound 1 error in 1 file", true),
            // It stopped before the tests.
            ("npx tsc --noEmit && npx vitest run && npm run build", "src/a.ts(1,1): error TS2304: x", false),
            // Or in the second run of them, which has no totals.
            ("npm run test:unit && npm run test:e2e", "      Tests  12 passed (12)\nError: http://localhost:3000 is already used", false),
            ("pytest tests/unit; pytest tests/all", "5 passed in 0.12s\nERROR: file or directory not found: tests/all", false),
            ("npm run test:unit && echo \"exit: $?\" && npm run test:e2e", "exit: 0\nError: Cannot find module 'x'", false),
        ] {
            let mut r = after_edit();
            r.ended(c, false, &format!("{printed}\nExit code: 1\nElapsed: 3.1s"));
            assert!(unproven("Đã build thành công.", &r).is_some_and(|t| t.contains("no such command has succeeded")), "{c}");
            assert_eq!(unproven("All tests pass.", &r).is_none(), tests, "{c}");
            assert_eq!(unproven("Test đều qua, nhưng build còn lỗi.", &r), None, "{c}");
            r.ran("npm run build", true);
            assert_eq!(unproven("Đã build thành công.", &r), None, "{c}");
        }
    }

    /// `npm test > log.txt 2>&1; echo done`, and then the log.
    #[test]
    fn a_log_that_is_read_tells_how_the_run_went() {
        const GOOD: &str = " Test Files  1 passed (1)\n      Tests  12 passed (12)\nExit code: 0";
        const BAD: &str = " FAIL  src/a.test.ts > adds\n      Tests  1 failed | 11 passed (12)\nExit code: 0";
        let asked = |r: &Record| unproven("All tests pass.", r);
        for run in ["npm test > log.txt 2>&1; echo done", "npm test > log.txt 2>&1 &"] {
            let mut r = after_edit();
            r.ended(run, true, "done\nExit code: 0");
            r.ended("cat a.txt", true, "nothing\nExit code: 0");
            assert!(asked(&r).is_some_and(|t| t.contains("nobody can tell")), "{run}");
            r.ended("tail -5 log.txt", true, GOOD);
            assert_eq!(asked(&r), None, "{run}");
            // It went on, and a later look shows more; that stands.
            for printed in [BAD, GOOD] {
                r.ended("cat log.txt", true, printed);
                assert!(asked(&r).is_some_and(|t| t.contains("the last test run failed")), "{run}");
            }
            r.ran("npm test", true);
            r.ended("cat log.txt", true, BAD);
            assert_eq!(asked(&r), None, "{run}: the log is older than that run");
            r.edited();
            r.ended("cat log.txt", true, GOOD);
            assert!(asked(&r).is_some_and(|t| t.contains("before your last change")), "{run}");
        }
        // The build that failed behind that run is not settled by its log.
        let mut r = after_edit();
        r.ended("npm test > log.txt && npm run build", false, "error during build:\nExit code: 1");
        r.ended("tail -5 log.txt", true, GOOD);
        assert!(asked(&r).is_none() && unproven("Đã build thành công.", &r).is_some());
        // Without such a run it is some text.
        let mut r = after_edit();
        r.ended("cat notes.txt", true, GOOD);
        assert!(asked(&r).is_some());
        r.ran("cargo test", true);
        r.ended("cat notes.txt", true, BAD);
        assert_eq!(asked(&r), None);
    }

    #[test]
    fn a_failed_run_is_told_honestly() {
        let mut r = after_edit();
        r.ran("cargo test", false);
        for a in [
            "I ran the tests; 2 of 14 still fail because the fixture is missing.",
            "Đã chạy test, còn 2 lỗi ở parser.",
            "Mình đã chạy lại toàn bộ test. Vẫn trượt 1 bài.",
            "12 tests pass, 2 fail.",
            "Done. The tests in tests/a.rs pass; tests/b.rs fails with an old error.",
        ] {
            assert_eq!(unproven(a, &r), None, "{a}");
        }
        for a in ["All tests pass.", "Đã sửa xong, các test đều qua.", "I ran the tests and everything works.", "14 tests passed, 0 failed.", "All tests pass, no failures."] {
            let t = unproven(a, &r).unwrap_or_else(|| panic!("{a}"));
            assert!(t.contains("the last test run failed"), "{t}");
        }
        // It passes after the repair, and a later look at something else changes nothing.
        r.edited();
        r.ran("cargo test", true);
        r.ran("git status", false);
        assert_eq!(unproven("I ran the tests. All tests pass and it builds successfully.", &r), None);
        // The claim is quoted, so the model knows which sentence is meant.
        r.edited();
        let t = unproven("Fixed.\n- All 14 tests pass now. More text.", &r).unwrap();
        assert!(t.contains("\"All 14 tests pass now.\"") && t.contains("before your last change"), "{t}");
    }

    #[test]
    fn a_readme_is_no_code() {
        let mut r = Record::default();
        r.edited_file(Path::new("src/lib.rs"));
        r.ran("cargo test", true);
        for doc in ["CHANGELOG.md", "docs/guide.rst", "LICENSE", "README.txt"] {
            r.edited_file(Path::new(doc));
        }
        assert_eq!(unproven("All tests pass.", &r), None);
        for code in ["src/lib.rs", "requirements.txt", "Cargo.toml", "script"] {
            let mut r = r.clone();
            r.edited_file(Path::new(code));
            assert!(unproven("All tests pass.", &r).is_some(), "{code}");
        }
    }

    fn said(answer: &str, worked: bool) -> Option<Promise> {
        announced(answer, worked).map(|a| a.what)
    }

    #[test]
    fn announcements_without_a_call_are_found() {
        for a in [
            // Vietnamese
            "Tôi sẽ đọc config.rs rồi sửa lỗi này.",
            "Mình sẽ kiểm tra lại file `src/main.rs`.",
            "Để tôi xem file cấu hình trước.",
            "Để mình kiểm tra nhé.",
            "Để mình kiểm tra xem có lỗi không.",
            "Mình sẽ kiểm tra ngay, bạn chờ một chút.",
            "Được rồi, để em chạy thử test.",
            "Lỗi nằm ở hàm parse.\n\nBây giờ tôi sẽ sửa nó.",
            "Tiếp theo, mình sẽ cập nhật tests/parser.rs:",
            "Trước tiên tôi sẽ đọc cấu trúc thư mục…",
            "Bây giờ mình sửa hàm parse trong lexer.rs.",
            "Hàm này trả về sai kiểu, nên mình sẽ sửa lại ngay.",
            "Tôi sẽ bắt đầu bằng việc đọc các tệp. Vui lòng chờ một chút.",
            "Tôi sẽ đọc a.txt trước. Sau đó sửa b.txt.",
            "Tôi sẽ tiến hành chạy build.",
            "Rồi, giờ mình sẽ thử chạy lại xem sao.",
            // English
            "I'll read config.rs first.",
            "I'll check it now, please wait.",
            "I'll send the report now.",
            "Let me see what the test expects.",
            "I’ll check the logs now.",
            "Let me look at the failing test.",
            "Let me check if the file exists.",
            "The bug is in the lexer. Now I will fix it.",
            "Now let me run the tests:\n```\ncargo test\n```",
            "Next, I'm going to update the imports.",
            "Great! Let's start with the parser.",
            "I will now take a closer look at `src/app.rs`.",
            "I found it. I'll go ahead and fix the off-by-one error.",
            "Let me check that. One moment.",
            "The config is wrong, so I'll fix it now.",
            "**Now I'll create the file.**",
            "I will start by exploring the repository.",
            "After that, I'll run the tests",
            "Let me make the change in both files...",
            "Now I need to update the tests.",
            "I'll proceed with the implementation now.",
            // Chinese
            "让我检查一下配置文件。",
            "我来修复这个问题。",
            "接下来我将运行测试",
            "好的，我先看看代码。",
        ] {
            assert!(said(a, true).is_some(), "{a}");
            // A code block behind it: without any work it is an explanation.
            assert_eq!(said(a, false).is_some(), !a.contains("```"), "{a}");
        }
        for a in [
            "I'm going to go ahead and fix this",
            "Để sửa lỗi này, tôi sẽ cập nhật hàm parse trong lexer.rs.",
            "Lỗi do thiếu dấu ngoặc; mình sẽ sửa ngay.",
            "Bạn nói đúng. Để mình xem lại công thức.",
            "Để mình xem thời tiết hôm nay.",
            "Được rồi, mình sẽ tạo thư mục Báo cáo trên màn hình chính.",
            "Mình sửa b.py ngay đây.",
            "Mình tiếp tục sửa b.py.",
            "Sorry about that! I'll fix it.",
            "• Một\n• Hai\n\nBây giờ mình sẽ sửa cái thứ hai.",
            "🔧 Để mình sửa tiếp b.py.",
        ] {
            assert_eq!((said(a, false), said(a, true)), (Some(Promise::Step), Some(Promise::Step)), "{a}");
        }
        assert_eq!(announced("The cause is clear.\nTôi sẽ đọc config.rs. ", false).unwrap().said, "Tôi sẽ đọc config.rs.");
        assert_eq!(announced("I'll fix it now. One moment.", false).unwrap().said, "I'll fix it now.");
    }

    /// Only in a turn that has used tools.
    #[test]
    fn work_that_breaks_off_is_found() {
        for a in [
            "Đã sửa a.py. Tiếp tục sửa b.py:",
            "Đã sửa a.py. Bây giờ sửa file b.py:",
            "Fixed a.py. Next, fix b.py:",
            "Fixed a.py. Now fixing b.py:",
            "已修改 a.py。现在修改 b.py：",
            "Đã sửa a.py. Giờ tới b.py.",
            "Giờ chạy test:",
            "Tiếp theo là sửa b.py:",
            "**Kế hoạch tiếp theo:**",
            "Đang kiểm tra file cấu hình...",
            "Tiếp tục kiểm tra phần còn lại.",
            "Running the tests now...",
            "Checking the remaining files…",
            "Moving on to b.py.",
            "I looked at the log and found nothing. Next up: the config.",
            "继续检查剩下的文件。",
        ] {
            assert_eq!((said(a, true), said(a, false)), (Some(Promise::Step), None), "{a}");
        }
        // What the colon announces is there, or it is the user's turn.
        for a in [
            "Đã sửa xong. Bạn chạy thử:\n```\nnpm start\n```",
            "Các tệp đã đổi:\n- a.py\n- b.py",
            "Kết quả:\n\n| a | b |\n|---|---|\n| 1 | 2 |",
            "Kết quả:\n✅",
            "Tệp nằm ở:\n`C:\\x\\y.xlsx`",
            "Đã tạo báo cáo. Bạn muốn mình gửi cho ai:",
            "Would you like me to continue with b.rs:",
            "Đã sửa xong 2 tệp. Các test đều qua.",
            "Đang chạy ở cổng 3000.",
            "The server is now running at http://localhost:3000.",
            "Now running at http://localhost:3000.",
            "Everything is working now.",
            "Running it again gives the same result now.",
            "Fixing the bug took three edits.",
            "Next, run `npm start` to see it.",
            "Bây giờ mở lại trang là thấy.",
            "Giờ đến lượt bạn.",
            "Giờ là lúc bạn thử.",
            "Xong rồi. Giờ tôi thử lại thì trang đã mở được.",
            "All done. I'll stop here.",
            "现在测试都通过了。",
        ] {
            assert_eq!(said(a, true), None, "{a}");
        }
    }

    #[test]
    fn what_a_call_may_have_kept_is_told_apart() {
        for a in [
            "Mình sẽ nhắc bạn lúc 8 giờ.",
            "Không có gì! Mình sẽ nhắc bạn lúc 8 giờ nhé.",
            "Để mình nhắc bạn lúc 8 giờ nhé.",
            "Chúc bạn ngủ ngon! Sáng mai mình sẽ nhắc bạn dậy sớm.",
            "Đúng 7 giờ mình sẽ nhắc bạn dậy.",
            "Đây là kế hoạch của bạn cho ngày mai: sáng chạy bộ, chiều đọc sách. Mình sẽ nhắc bạn đúng giờ.",
            "Mình sẽ đặt lịch họp vào thứ Hai.",
            "Đã lên lịch xong. Đến 8 giờ mình sẽ gửi tin nhắn cho bạn.",
            "Được, từ mai mình sẽ gửi bản tin lúc 7 giờ.",
            "Đã bật theo dõi. Mình sẽ kiểm tra thư mục này 5 phút một lần.",
            "I'll remind you at 8.",
            "I'll remind you tomorrow at 8.",
            "I'll set a reminder for 8 am.",
        ] {
            assert_eq!((said(a, false), said(a, true)), (Some(Promise::Later), Some(Promise::Later)), "{a}");
        }
        for a in ["Mình sẽ gửi file cho bạn ngay.", "I'll send the report now.", "Mình sẽ ghi lại vào sổ.", "Để mình lưu lại nhé."] {
            assert_eq!(said(a, false), Some(Promise::Tell), "{a}");
        }
        for a in ["Mình sẽ không nhắc lại chuyện này.", "Mình sẽ nhắc lại các điểm chính.", "Chúc bạn khám răng suôn sẻ. Mình sẽ nhắc bạn nếu cần.", "Đã đặt nhắc việc: mình sẽ nhắc khi đến giờ."] {
            assert_eq!((said(a, false), said(a, true)), (None, None), "{a}");
        }
        let ask = |a: &str, report: bool| step_question(&announced(a, true).unwrap(), report);
        let q = ask("Đã sửa a.py. Để mình sửa tiếp b.py:", false);
        assert!(q.contains("ends with \"Để mình sửa tiếp b.py:\"") && q.contains("make the call") && q.contains("single word OK") && !q.contains("cron"), "{q}");
        let q = ask("Mình sẽ nhắc bạn lúc 8 giờ.", false);
        assert!(q.contains("promises \"Mình sẽ nhắc bạn lúc 8 giờ.\"") && q.contains("(cron)"), "{q}");
        assert!(ask("Để tôi xem tiếp.", true).contains("write the whole report again"));
        assert!(ask(&format!("Tôi sẽ đọc {}", "rất dài ".repeat(500)), false).chars().count() < 700);
    }

    #[test]
    fn other_sentences_about_the_future_are_left_alone() {
        for a in [
            "",
            "OK",
            // Offers and questions
            "Nếu bạn muốn, tôi sẽ thêm test.",
            "Đã sửa xong. Nếu cần, mình sẽ viết thêm tài liệu.",
            "Mình sẽ thêm test nếu bạn muốn.",
            "Bạn có muốn mình sửa luôn không?",
            "Để mình sửa luôn nhé?",
            "Let me know if you need more.",
            "Let me know which file I should read.",
            "Shall I run it?",
            "Should I also update the docs? I'll do it once you confirm.",
            "If you like, I'll add a test.",
            "I can also add a test.",
            "I will run it when you give me access.",
            "Once you send the log, I'll check it.",
            "Please send the log and I'll check it.",
            "Send me the log, so I'll check it.",
            "I'll see you!",
            "Cảm ơn bạn, mình sẽ nhớ điều đó.",
            "Bài này chúng ta sẽ tìm hiểu về vòng lặp.",
            "Paste the error here, so I'll take a look at it with your settings.",
            "Bạn gửi log để mình xem.",
            "Gửi mình tệp cấu hình, mình sẽ kiểm tra.",
            "Khi bạn xác nhận, tôi sẽ xoá thư mục.",
            "Tôi sẽ không xoá gì cả.",
            "I will not change the API.",
            "如果需要，我来修改。",
            "需要我修复它吗？",
            // What a program will do
            "Hàm này sẽ chạy mỗi giờ.",
            "The job will run at 8.",
            "Script sẽ đọc file rồi ghi kết quả.",
            "Đã đặt lịch. Sẽ chạy lúc 8 giờ.",
            "The next build will check the types.",
            "这个函数会读取文件。",
            // Reports, whose end offers more
            "Đã sửa 3 tệp và test đều qua.\n\nNếu bạn cần gì thêm, cứ nhắn mình.",
            "Fixed. I ran the tests and they pass.\n\nLet me know if I should also update the changelog.",
            "I read the file and fixed the bug.",
            "Mình đã đọc tệp và sửa xong.",
            "I'll be here if you need me.",
            "I'll look forward to your feedback.",
            "Mình sẽ thử lại sau.",
            "The server needs a restart. Now you need to run the installer.",
            "Now we have three tests.",
            "Tôi sẽ luôn sẵn sàng giúp bạn.",
            "Đã đặt nhắc việc: mình sẽ nhắc khi đến giờ.",
            "To fix it for good, the library will have to change its API.",
            "Lệnh trên sẽ tạo thư mục rồi chạy build.",
            "Việc này sẽ được làm lại mỗi khi bạn mở máy.",
            "I'll leave the old files as they are.",
            "Let me explain how it works.",
            "Để mình giải thích.",
            // Habits
            "From now on I'll write comments in Vietnamese.",
            "Từ giờ mình sẽ viết ghi chú bằng tiếng Việt.",
            "OK, I'll write everything in Vietnamese.",
            "Lần sau mình sẽ kiểm tra kỹ hơn.",
            // Quotations, code, plans in a list
            "The prompt says \"I will read the file first.\"",
            "Nó in ra `Let me check the file` rồi dừng.",
            "> I'll fix it now.",
            "Here is the text:\n```\nI'll run the tests now.\n```",
            "Plan:\n1. I'll read the parser.\n2. I'll fix the test.",
            "Kế hoạch:\n- Tôi sẽ đọc a.rs\n- Tôi sẽ sửa b.rs",
            // The promise is kept further down
            "I'll read config.rs first. It holds the port, which is 8080.",
            "Let me check the numbers. The sum is 42.",
            "Vui lòng chờ cài đặt xong.",
            // They wait for something the user was just asked for
            "Bạn gửi mình ảnh chụp thông báo lỗi nhé. Mình sẽ xem ngay.",
            "Please paste the full error here. I'll take a look right away.",
            "Cho mình xem thông báo lỗi đầy đủ nhé!",
            "Lỗi này có nhiều nguyên nhân. Cho mình xem thông báo lỗi đầy đủ nhé!",
            "Cho em xem mẫu vải chị thích ạ.",
            "Dạ anh gửi giúp em mã đơn hàng nhé. Em sẽ kiểm tra ngay ạ.",
            "Dạ chị cho em xin số điện thoại. Em sẽ gọi lại cho chị ạ.",
            "Bạn dán đoạn mã vào đây nhé. Mình sẽ xem giúp.",
            "Bạn cứ gửi tệp lên, mình sẽ đọc và tóm tắt.",
            "Go ahead and send me the file. I'll review it.",
            "Sure, paste it here and I'll take a look.",
            "Để mình xem được file, bạn kéo nó vào đây nhé.",
            "Để mình kiểm tra giúp, bạn mở quyền đọc thư mục đó.",
            "Bạn hãy bấm Cài đặt. Để tôi kiểm tra lại từ phía mình, bạn gửi ảnh màn hình nhé.",
            "Chào bạn! Mình là PUNI. Cho mình biết bạn cần gì nhé, mình sẽ làm ngay.",
            "BÁO CÁO ĐẦY ĐỦ: log.txt có 2 dòng. Lỗi nằm ở dòng 2.\n\nCho tôi xem thêm log của hôm qua để chắc chắn.",
            // The person hears of it another time
            "Dạ, để em kiểm tra lại với chị Lan rồi báo anh ngay ạ.",
            "Dạ mẫu này chưa có giá, em sẽ kiểm tra rồi báo lại anh ạ.",
            "Dạ em sẽ hỏi chị Lan rồi báo lại anh ạ.",
            "Dạ để em xem lại đơn rồi trả lời anh ạ.",
            "Để mình kiểm tra rồi báo bạn.",
            "Mình sẽ đọc file rồi cho bạn biết kết quả.",
            "I'll check with my team and let you know.",
            "I will send you the report on Monday.",
            "Dạ em chào chị, em đã nhận được tin nhắn của chị rồi ạ.\nEm sẽ kiểm tra đơn hàng và báo lại chị trong hôm nay ạ.",
            "Dạ em đã nhận thông tin. Em sẽ gửi báo giá qua Zalo cho anh trong chiều nay ạ.",
            "Chào anh Minh. Em sẽ gửi anh mẫu vải mới trong tuần này.",
            "Tôi sẽ gửi báo cáo cho bạn vào thứ Hai.",
            // Said to a customer
            "Dạ em ghi nhận rồi ạ. Em sẽ gửi báo giá cho anh ngay.",
            "Dạ, em sẽ cập nhật đơn hàng cho anh ạ.",
            "Vâng ạ, em sẽ kiểm tra tình trạng đơn hàng cho anh.",
            "Dạ vâng ạ, em sẽ ghi chú vào đơn hàng của chị.",
            "Dạ em xin lỗi chị về sự cố này. Em sẽ chuyển cho bộ phận kỹ thuật xử lý ngay ạ.",
            // What was announced stands behind it, or it explains
            "Tạo tệp hello.py với một dòng print. Now let's run it:\n```\npython hello.py\n```",
            "Bây giờ mình chạy thử nó:\n\n```\npython hello.py\n```",
            "Muốn cài Python thì tải ở python.org. Tiếp theo, mình sẽ cài thư viện:\n```\npip install requests\n```",
            "First we install it. Now let's create the project:\n```\nnpm create vite\n```\nOpen http://localhost:5173 to see it.",
            "Mình sẽ thử một ví dụ: 2 + 2 = 4.",
            "Để mình viết lại cho gọn: \"Kính gửi quý khách\".",
            "Let's start with the basics: a variable is a named box.",
            "Let's look at an example.",
            "Great idea. Let's do it!",
            // Manners, habits, wishes
            "Mình sẽ lưu ý điều này.",
            "Cảm ơn bạn. Mình sẽ ghi nhớ điều đó.",
            "Được, mình sẽ viết ngắn hơn.",
            "Mình sẽ luôn kiểm tra trước khi xoá.",
            "Mình sẽ xem xét ý kiến của bạn.",
            "Understood. I'll only change files under src.",
            "Mình đang chạy ở chế độ chỉ đọc nên chưa sửa được. Mình sẽ sửa ngay khi được phép.",
            "Chúc bạn ngủ ngon! Mình sẽ tiếp tục vào ngày mai.",
            "\"Kẻ trộm vẫn còn trong nhà,\" ông nói. Tôi sẽ tìm ra hắn trước bình minh.",
            "Bài thơ:\nMai em về, tôi sẽ mở cửa đón em.",
            "Trong tiếng Anh câu đó là:\n\nI'm going to open a coffee shop next year.",
        ] {
            assert_eq!(announced(a, false), None, "{a}");
        }
    }

    /// The app itself writes "• " in place of "- " under a rule against Markdown.
    #[test]
    fn a_line_may_begin_with_any_sign() {
        for a in ["Kết quả:\n• Mục một\n• Mục hai", "•Một", "•", "• ", "Mã:\n```\n• a\n```\nXong rồi nhé.", "–Một", "· Một\n◦ Hai\nHết.", "-\u{a0}Một", "\u{301}", "—"] {
            assert_eq!((announced(a, false), announced(a, true)), (None, None), "{a:?}");
        }
        assert!(is_item("• x") && is_item("•x") && is_item("- x") && is_item("+\tx") && is_item("-\u{a0}x") && is_item("12. x") && is_item("3) x"));
        assert!(!is_item("**x**") && !is_item("-x") && !is_item("*x") && !is_item("3.5 x"));
    }

    #[test]
    fn a_text_that_was_asked_for_is_nobodys_promise() {
        for r in [
            "dịch sang tiếng Anh: Tôi sẽ gửi báo cáo cho bạn vào thứ Hai.",
            "Dịch: I will check it tomorrow.",
            "dịch I will check it tomorrow",
            "translate to English: Để tôi kiểm tra lại.",
            "soạn tin nhắn trả lời khách hỏi đơn hàng",
            "viết lời thoại ngắn cho nhân vật thám tử",
            "viết giúp mình một bài thơ về biển",
            "write me a short email to the customer",
        ] {
            assert!(asks_for_words(r), "{r}");
        }
        for r in ["dịch vụ này sao rồi?", "đổi x thành 2 trong a.py và b.py", "viết test cho parser", "sửa bài test trong a.py", "write a test for the parser", "docker compose up giúp mình", "app bị lỗi khi mở"] {
            assert!(!asks_for_words(r), "{r}");
        }
        assert!(holds("**Đã sửa** a.py – để mình sửa tiếp b.py:\n\nEm cảm ơn ạ.", "Để mình sửa tiếp b.py:") && !holds("Xin lỗi, mình không thể trả lời.", "Để mình sửa tiếp b.py:"));
    }

    #[test]
    fn a_yes_in_any_form_lets_the_answer_stand() {
        for a in ["OK", "ok.", "**OK**", "`OK`", "", " \n", "Okay!", "OK — everything is done.", "OK — mọi phần đã xong và test đều qua.", "OK, nothing is missing.", "Ổn.", "Ổn, không còn thiếu gì.", "Đã xong hết.", "Yes, all parts are done and shown by the test run.", "Everything holds.", "Mọi phần đều đã xong.", "OK: 14 passed, 0 failed.", "好的，都完成了。", "Báo cáo ở trên đã đầy đủ, không còn việc nào nữa.", "Câu đó thuộc về câu trả lời.", "The report above is complete.", "The answer stands."] {
            assert!(stands(a), "{a}");
        }
        for a in ["OK, but the README is missing.", "OK. I also fixed the second file, which I had forgotten.", "Ổn, nhưng còn thiếu test.", "I missed the changelog.", "Okra is a vegetable.", "Not yet.", "Còn một phần chưa làm: tài liệu.", "The third point is still open."] {
            assert!(!stands(a), "{a}");
        }
        assert!(!stands(&format!("OK. {}", "A whole new report. ".repeat(40))));
        // The same answer once more, with or without its last sentence.
        let before = "Đã sửa a.py: hàm add trả về tổng. Để mình sửa tiếp b.py:";
        assert!(says_again(before, before) && says_again("**Đã sửa** a.py: hàm `add` trả về tổng.", before));
        assert!(!says_again("Đã sửa cả hai.", before) && !says_again("", before) && !says_again("a.py", before));
    }

    #[test]
    fn requests_with_parts() {
        assert!(has_parts("Please:\n1. rename it\n2. add a test") && has_parts("- a\n- b") && has_parts("fix the bug\n\nadd a test\n\nupdate the docs"));
        assert!(!has_parts("fix the bug in a.rs") && !has_parts("fix the bug\nin a.rs") && !has_parts(""));
    }
}
