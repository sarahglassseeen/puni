//! What code can check of a rule: everything a directive line can say, and
//! everything [`super::compile`] can read out of a plain sentence.

use std::sync::LazyLock;

use regex::Regex;

use super::text;
use crate::coding::command_risk::Run;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum At {
    Start,
    End,
    Any,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Lang {
    Vietnamese,
    English,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Unit {
    Sentences,
    Words,
    Characters,
    Lines,
    Paragraphs,
}

/// What a commit or a push must not go to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GitStep {
    Commit,
    Push,
    Merge,
}

/// Something code decides.
#[derive(Debug, Clone, PartialEq)]
pub enum Check {
    // ---- what must not be written or done
    /// Words that are never written: not in an answer, a file or a message.
    Phrase(String),
    /// A pattern in code the agent writes (`any`, `.unwrap()`, `TODO`).
    Code(&'static Ban),
    /// A command that never runs, and what to use instead ("" for nothing).
    Command { pattern: String, instead: String },
    /// Files that are never changed, moved or deleted.
    Edit(String),
    /// Files that are never deleted (`*`: none is; `*/`: no folder is).
    Delete(String),
    /// Files that keep the lines they have: one may change, and more may come.
    Rows(String),
    /// Files that are never created (`*`: none is).
    Create(String),
    /// Files that are never read.
    Read(String),
    /// Files that keep their name and their place (`*`: all do).
    Move(String),
    /// A folder nothing from elsewhere is moved or copied into. (What lies in it may
    /// get another name there.)
    Into(String),
    /// A folder nothing is moved out of.
    OutOf(String),
    /// Files that are not handed to their program and, when they are one, not
    /// run.
    Open(String),
    /// No page is fetched from the web, whatever fetches it.
    Pages,
    /// No new library or package.
    Dependency,
    /// No key, token or password in a file, a command or a message.
    Secret,
    /// A tool of the agent that is never used.
    Tool(String),
    /// Nothing is sent to other people.
    Send,
    /// No program fetches from a computer elsewhere or sends to one.
    Online,
    /// No program puts a file from the web on this PC. Looking something up there
    /// stays allowed.
    Download,
    /// Nothing is deleted in a database, a volume or a store.
    Data,
    /// No program is set up on this PC.
    Software,
    /// A program or a library that is never installed, by its name. Using it is
    /// something else.
    Install(String),
    /// Files that never go into Git: `.env`, `node_modules`.
    KeepOut(String),
    /// Branches nothing is committed, pushed or merged to directly.
    Branch { step: GitStep, names: Vec<String> },
    /// Commands: only these run.
    OnlyCommands(Vec<String>),
    /// Files: only these are changed.
    OnlyEdit(Vec<String>),
    /// All of the above, but the owner may allow it when asked.
    Ask(Box<Check>),
    /// A file never grows beyond so many lines.
    FileLines(usize),
    /// Commit messages follow Conventional Commits.
    ConventionalCommits,
    /// Comments in code are in English.
    EnglishComments,
    /// Commit messages are in English.
    EnglishCommits,

    // ---- what an answer looks like
    Need { text: String, at: At },
    /// No answer begins (or ends) with these words.
    NotAt { text: String, at: At },
    Answer(Lang),
    /// Never in this language; every other will do.
    NotIn(Lang),
    Max { n: usize, unit: Unit },
    /// No figure above `n` % in a sentence about one of the topics.
    Percent { n: f64, topics: Vec<String> },
    NoEmoji,
    NoMarkdown,
    /// `json`, `code`, `markdown`, `concise`, `direct`.
    Format(&'static str),

    // ---- the order of steps
    /// Runs before work that changed files is done; "" stands for the tests.
    BeforeEnd(String),
    /// Has run well, after the last change, before a commit.
    BeforeCommit(String),
    /// The same for a push: "Không push khi test chưa pass."
    BeforePush(String),
}

/// Where a check looks.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Place {
    #[default]
    Anywhere,
    Answers,
    Files,
    Commits,
}

/// Everything in the folder a chat works in, as a pattern.
pub const HERE: &str = "./**";
/// [`Check::KeepOut`] of files that hold a key or a password, whichever they are.
pub const SECRETS: &str = "\u{1}secrets";
/// [`Check::Delete`] of data: whatever cannot be had again, not what a build
/// makes, a log, or a file for a moment.
pub const DATA: &str = "\u{1}data";

/// One check with the words of the owner it comes from.
#[derive(Debug, Clone, PartialEq)]
pub struct Item {
    pub check: Check,
    /// The sentence or directive line as the owner wrote it.
    pub line: String,
    pub place: Place,
    /// Only files matching one of these; empty: all.
    pub globs: Vec<String>,
    /// Only when one of these words is talked about; empty: always. (Where a
    /// topic does not bound the check it is no more than where it stood.)
    pub when: Vec<String>,
    /// ... and only when the user's message holds it, not the answer.
    pub asked: bool,
    /// Not when the owner himself has just asked for it ("no emojis unless I
    /// ask"): his words are with the rule ([`super::Guard::hear`]).
    pub spared: bool,
}

impl Item {
    pub fn new(check: Check, line: &str) -> Self {
        Self { check, line: line.trim().to_string(), place: Place::Anywhere, globs: Vec::new(), when: Vec::new(), asked: false, spared: false }
    }
}

impl Check {
    /// It is looked at when a tool is called.
    pub fn is_action(&self) -> bool {
        !self.is_answer() && !matches!(self, Check::BeforeEnd(_)) || matches!(self, Check::Phrase(_) | Check::NoEmoji | Check::Percent { .. } | Check::Secret)
    }

    /// It is looked at when an answer is shown.
    pub fn is_answer(&self) -> bool {
        self.is_said() || *self == Check::Secret
    }

    /// It is about what is said, not about what is done: nobody is asked about
    /// it first.
    pub fn is_said(&self) -> bool {
        matches!(self, Check::Phrase(_) | Check::Need { .. } | Check::NotAt { .. } | Check::Answer(_) | Check::NotIn(_) | Check::Max { .. } | Check::Percent { .. } | Check::NoEmoji | Check::NoMarkdown | Check::Format(_))
    }

    /// It shuts out all work with files or commands: "Không sửa file nào",
    /// "Không chạy lệnh nào". Said of one case it cannot hold in every other. (A
    /// question stops nothing: "Hỏi tôi trước khi tạo file mới".)
    pub fn shuts_all(&self) -> bool {
        match self {
            Check::Edit(p) | Check::Create(p) => p == "*",
            Check::Command { pattern, instead } => pattern == "*" && instead.is_empty(),
            Check::Tool(t) => t == "exec",
            _ => false,
        }
    }

    /// A topic ("Khi nói về thuế", `Khi: thuế`) bounds it: what is said, looked
    /// up or sent. Files are kept and commands stopped whatever is talked about,
    /// unless that would leave nothing to work with ([`Self::shuts_all`]).
    pub fn by_topic(&self) -> bool {
        match self {
            Check::Ask(c) => !c.shuts_all() && c.by_topic(),
            c if c.shuts_all() => true,
            Check::Tool(t) => matches!(t.as_str(), "web_search" | "web_fetch" | "message" | "send_session_message" | "generate_image" | "text_to_speech"),
            Check::Pages | Check::Online | Check::Download | Check::Send => true,
            c => c.is_said(),
        }
    }

    /// It keeps commands from running or files from being touched: work handed
    /// to a program that acts by itself (a coding CLI) would escape it. How
    /// code is written is not worth refusing such work for. (A check before a commit
    /// binds it otherwise: the CLI commits nothing by itself, `process::unchecked`.)
    pub fn binds_work(&self) -> bool {
        match self {
            Check::Ask(c) => c.binds_work(),
            // ("Không chạy lệnh nào.": a coding CLI would run its own.)
            Check::Tool(t) => t.trim_end_matches('*') == "exec",
            Check::Command { .. } | Check::Edit(_) | Check::Delete(_) | Check::Rows(_) | Check::Create(_) | Check::Read(_) | Check::Move(_) | Check::Into(_) | Check::OutOf(_) | Check::Open(_) | Check::Pages | Check::Dependency | Check::Branch { .. } | Check::OnlyCommands(_) | Check::OnlyEdit(_) | Check::Online | Check::Download | Check::Data | Check::Software | Check::Install(_) | Check::KeepOut(_) => true,
            _ => false,
        }
    }

    /// Whether what it says is decided in full. The others are found by how
    /// they usually look: another way of saying or doing it can get by.
    pub fn exact(&self) -> bool {
        match self {
            Check::Ask(c) => c.exact(),
            Check::Tool(_) | Check::Need { .. } | Check::NotAt { .. } | Check::Max { .. } | Check::NoEmoji | Check::Phrase(_) | Check::FileLines(_) | Check::BeforeEnd(_) | Check::BeforeCommit(_) | Check::BeforePush(_) => true,
            Check::Format(f) => *f == "json",
            _ => false,
        }
    }

    /// What code does about it, in the owner's words. `vi`: Vietnamese.
    pub fn describe(&self, vi: bool) -> String {
        if let Some(told) = self.as_told() {
            return told.describe(vi);
        }
        let pick = |v: String, e: String| if vi { v } else { e };
        let list = |l: &[String]| l.iter().map(|x| format!("`{x}`")).collect::<Vec<_>>().join(", ");
        let any = |p: &str| p == "*";
        match self {
            Check::Phrase(p) if p == "—" => pick("bỏ dấu gạch ngang dài (—)".into(), "takes out em dashes (—)".into()),
            Check::Phrase(p) => pick(format!("không bao giờ viết “{p}”"), format!("never writes “{p}”")),
            Check::Code(b) => pick(format!("chặn {} trong mã viết ra", b.vi), format!("stops {} in code it writes", b.en)),
            Check::Command { pattern, .. } if any(pattern) => pick("chặn mọi lệnh làm thay đổi gì đó; lệnh chỉ xem vẫn chạy".into(), "stops every command that changes something; those that only look still run".into()),
            Check::Command { pattern, instead } if instead.is_empty() => pick(format!("chặn lệnh `{pattern}`"), format!("stops the command `{pattern}`")),
            Check::Command { pattern, instead } => pick(format!("chặn lệnh `{pattern}`, chỉ sang `{instead}`"), format!("stops the command `{pattern}` and points to `{instead}`")),
            Check::Edit(p) if any(p) => pick("chặn sửa, chuyển, xoá tệp đang có".into(), "stops changing, moving or deleting the files that are there".into()),
            Check::Edit(p) if super::reach::is_lockfile(&p.to_lowercase()) => pick(format!("chặn sửa, chuyển, xoá `{p}` (lệnh cài thư viện vẫn cập nhật được nó)"), format!("stops changing, moving or deleting `{p}` (installing libraries may still update it)")),
            Check::Edit(p) if super::reach::is_for_tools(p) => pick(format!("chặn sửa, chuyển, xoá `{p}` (lệnh build và cài đặt vẫn ghi được vào đó)"), format!("stops changing, moving or deleting `{p}` (builds and installs may still write there)")),
            Check::Edit(p) => pick(format!("chặn sửa, chuyển, xoá `{p}`"), format!("stops changing, moving or deleting `{p}`")),
            Check::Delete(p) if any(p) => pick("chặn xoá tệp".into(), "stops deleting files".into()),
            Check::Delete(p) if p == "*/" => pick("chặn xoá thư mục".into(), "stops deleting folders".into()),
            Check::Delete(p) if p == DATA => pick("chặn xoá tệp, trừ thứ do build và công cụ tạo ra và script tạo chưa đầy một giờ".into(), "stops deleting files, but for what builds and tools make and scripts less than an hour old".into()),
            Check::Move(p) if any(p) => pick("chặn đổi tên, chuyển chỗ tệp".into(), "stops renaming and moving files".into()),
            Check::Move(p) => pick(format!("chặn đổi tên, chuyển, xoá `{p}`"), format!("stops renaming, moving or deleting `{p}`")),
            Check::Into(p) => pick(format!("chặn chuyển, chép tệp từ nơi khác vào `{p}`; đổi tên bên trong thì vẫn được"), format!("stops moving or copying files from elsewhere into `{p}`; renaming inside it stays allowed")),
            Check::OutOf(p) => pick(format!("chặn chuyển tệp ra khỏi `{p}`; đổi tên bên trong thì vẫn được"), format!("stops moving files out of `{p}`; renaming inside it stays allowed")),
            Check::Open(p) => pick(format!("chặn mở hay chạy `{p}`"), format!("stops opening or running `{p}`")),
            Check::Pages => pick("chặn lệnh tải trang web (curl, trình duyệt…)".into(), "stops commands that fetch pages (curl, a browser …)".into()),
            Check::Delete(p) => pick(format!("chặn xoá `{p}`"), format!("stops deleting `{p}`")),
            Check::Rows(p) if of_an_office(p) => pick(format!("việc xoá dòng trong `{p}` thì chỉ nhắc AI (PUNI không đếm được dòng của loại tệp này)"), format!("only reminds the AI not to take lines out of `{p}` (PUNI cannot count the lines of such a file)")),
            Check::Rows(p) => {
                let folder = !p.rsplit(['/', '\\']).next().unwrap_or(p).contains('.');
                let (v, e) = if folder { (" (tệp Excel, Word thì chỉ nhắc AI)", " (of Excel and Word files the AI is only reminded)") } else { ("", "") };
                pick(format!("chặn sửa làm mất dòng trong `{p}`{v}; sửa và thêm dòng thì vẫn được"), format!("stops edits that take lines out of `{p}`{e}; changing and adding lines stays allowed"))
            }
            Check::Create(p) if any(p) => pick("chặn tạo tệp mới".into(), "stops creating files".into()),
            Check::Create(p) => pick(format!("chặn tạo `{p}`"), format!("stops creating `{p}`")),
            Check::Read(p) => pick(format!("chặn đọc `{p}`"), format!("stops reading `{p}`")),
            Check::Dependency => pick("chặn thêm thư viện".into(), "stops adding libraries".into()),
            Check::Secret => pick("chặn ghi khoá, mật khẩu".into(), "stops writing keys and passwords".into()),
            Check::Tool(t) if t == "exec" => pick("tắt công cụ chạy lệnh: không lệnh nào chạy".into(), "turns off the tool for commands: none runs".into()),
            Check::Tool(t) => pick(format!("tắt công cụ `{t}`"), format!("turns off the tool `{t}`")),
            Check::Send => pick("chặn gửi tin nhắn, email ra ngoài".into(), "stops sending messages and mail".into()),
            Check::Online => pick("chặn lệnh lên mạng (curl, git pull, tải gói…)".into(), "stops commands that go online (curl, git pull, downloads of packages …)".into()),
            Check::Download => pick("chặn lệnh tải tệp từ mạng về máy (curl -o, wget…); tìm và đọc trang web vẫn được".into(), "stops commands that download a file (curl -o, wget …); searching and reading the web still works".into()),
            Check::Data => pick("chặn lệnh xoá dữ liệu trong cơ sở dữ liệu".into(), "stops commands that delete data in databases".into()),
            Check::Software => pick("chặn tệp cài đặt (setup.exe, .msi)".into(), "stops setup files (setup.exe, .msi)".into()),
            Check::Install(p) => pick(format!("chặn cài `{p}` (winget, choco, npm, pip…, tệp cài đặt); dùng thì vẫn được"), format!("stops installing `{p}` (winget, choco, npm, pip …, setup files); using it stays allowed")),
            Check::KeepOut(p) if p == SECRETS => pick("chặn đưa vào Git tệp có khoá, mật khẩu".into(), "keeps files with keys and passwords out of Git".into()),
            Check::KeepOut(p) => pick(format!("chặn đưa `{p}` vào Git"), format!("keeps `{p}` out of Git")),
            Check::OnlyEdit(l) if l.iter().all(|p| p == HERE) => pick("chỉ cho sửa tệp trong thư mục làm việc".into(), "changes only what lies in the working folder".into()),
            Check::Branch { step, names } => {
                let (v, e) = match step {
                    GitStep::Commit => ("commit", "committing"),
                    GitStep::Push => ("push", "pushing"),
                    GitStep::Merge => ("merge", "merging"),
                };
                pick(format!("chặn {v} thẳng vào {}", list(names)), format!("stops {e} straight to {}", list(names)))
            }
            Check::OnlyCommands(l) => pick(format!("chỉ cho chạy {}", list(l)), format!("runs only {}", list(l))),
            Check::OnlyEdit(l) => pick(format!("chỉ cho sửa {}", list(l)), format!("changes only {}", list(l))),
            Check::Ask(c) if matches!(&**c, Check::Rows(p) if of_an_office(p)) => c.describe(vi),
            Check::Ask(c) => {
                let what = match &**c {
                    Check::Command { pattern, .. } if any(pattern) => pick("chạy lệnh làm thay đổi gì đó".into(), "running a command that changes something".into()),
                    Check::Tool(t) if t == "exec" => pick("chạy bất kỳ lệnh nào".into(), "running any command".into()),
                    Check::Online => pick("chạy lệnh lên mạng (curl, git pull, tải gói…)".into(), "running commands that go online (curl, git pull, downloads of packages …)".into()),
                    Check::Download => pick("chạy lệnh tải tệp từ mạng về máy (curl -o, wget…)".into(), "running commands that download a file (curl -o, wget …)".into()),
                    Check::Data => pick("xoá dữ liệu trong cơ sở dữ liệu".into(), "deleting data in databases".into()),
                    Check::Software => pick("chạy tệp cài đặt (setup.exe, .msi)".into(), "running setup files (setup.exe, .msi)".into()),
                    Check::Install(p) => pick(format!("cài `{p}`"), format!("installing `{p}`")),
                    Check::KeepOut(p) if p == SECRETS => pick("đưa vào Git tệp có khoá, mật khẩu".into(), "putting files with keys and passwords into Git".into()),
                    Check::KeepOut(p) => pick(format!("đưa `{p}` vào Git"), format!("putting `{p}` into Git")),
                    Check::Command { pattern, .. } => pick(format!("chạy `{pattern}`"), format!("running `{pattern}`")),
                    Check::Edit(p) if any(p) => pick("sửa, chuyển, xoá tệp".into(), "changing, moving or deleting files".into()),
                    Check::Edit(p) => pick(format!("sửa, chuyển, xoá `{p}`"), format!("changing, moving or deleting `{p}`")),
                    Check::Delete(p) if any(p) => pick("xoá tệp".into(), "deleting files".into()),
                    Check::Delete(p) if p == "*/" => pick("xoá thư mục".into(), "deleting folders".into()),
                    Check::Delete(p) if p == DATA => pick("xoá tệp, trừ thứ do build và công cụ tạo ra và script tạo chưa đầy một giờ".into(), "deleting files, but for what builds and tools make and scripts less than an hour old".into()),
                    Check::Move(p) if any(p) => pick("đổi tên, chuyển chỗ tệp".into(), "renaming or moving files".into()),
                    Check::Move(p) => pick(format!("đổi tên, chuyển, xoá `{p}`"), format!("renaming, moving or deleting `{p}`")),
                    Check::Into(p) => pick(format!("chuyển, chép tệp từ nơi khác vào `{p}`"), format!("moving or copying files into `{p}`")),
                    Check::OutOf(p) => pick(format!("chuyển tệp ra khỏi `{p}`"), format!("moving files out of `{p}`")),
                    Check::Open(p) => pick(format!("mở hay chạy `{p}`"), format!("opening or running `{p}`")),
                    Check::Pages => pick("chạy lệnh tải trang web (curl, trình duyệt…)".into(), "running commands that fetch pages (curl, a browser …)".into()),
                    Check::Delete(p) => pick(format!("xoá `{p}`"), format!("deleting `{p}`")),
                    Check::Rows(p) => pick(format!("xoá dòng trong `{p}`"), format!("taking lines out of `{p}`")),
                    Check::Create(p) if any(p) => pick("tạo tệp".into(), "creating files".into()),
                    Check::Create(p) => pick(format!("tạo `{p}`"), format!("creating `{p}`")),
                    Check::Read(p) => pick(format!("đọc `{p}`"), format!("reading `{p}`")),
                    Check::Dependency => pick("thêm thư viện".into(), "adding a library".into()),
                    Check::Tool(t) => pick(format!("dùng công cụ `{t}`"), format!("using the tool `{t}`")),
                    Check::Send => pick("gửi tin nhắn ra ngoài".into(), "sending a message".into()),
                    Check::Branch { step, names } => {
                        let (v, e) = match step {
                            GitStep::Commit => ("commit vào", "committing to"),
                            GitStep::Push => ("push lên", "pushing to"),
                            GitStep::Merge => ("merge vào", "merging into"),
                        };
                        pick(format!("{v} {}", list(names)), format!("{e} {}", list(names)))
                    }
                    Check::Code(b) => pick(format!("viết {} vào mã", b.vi), format!("writing {} into code", b.en)),
                    Check::Secret => pick("ghi khoá, mật khẩu".into(), "writing keys and passwords".into()),
                    c => c.describe(vi),
                };
                pick(format!("hỏi bạn trước khi {what}"), format!("asks you before {what}"))
            }
            // (What a generator or a script makes when it runs nobody has read.)
            Check::FileLines(n) => pick(format!("chặn viết tệp mã dài quá {n} dòng (tệp do chương trình tự sinh ra thì không)"), format!("stops writing code files longer than {n} lines (not those a program makes by itself)")),
            Check::ConventionalCommits => pick("chặn commit không theo mẫu `loại: nội dung`".into(), "stops commits that are not `type: subject`".into()),
            Check::EnglishComments => pick("chặn viết chú thích tiếng Việt trong mã (mã do chương trình tự sinh ra thì không)".into(), "stops writing comments in Vietnamese (not in code a program makes by itself)".into()),
            Check::EnglishCommits => pick("chặn nội dung commit tiếng Việt".into(), "stops commit messages in Vietnamese".into()),
            Check::NotAt { text, at: At::End } => pick(format!("câu trả lời không bao giờ kết thúc bằng “{text}”"), format!("no answer ends with “{text}”")),
            Check::NotAt { text, .. } => pick(format!("câu trả lời không bao giờ mở đầu bằng “{text}”"), format!("no answer begins with “{text}”")),
            Check::Need { text, at } => match at {
                At::Start => pick(format!("câu trả lời luôn mở đầu bằng “{text}”"), format!("every answer begins with “{text}”")),
                At::End => pick(format!("câu trả lời luôn kết thúc bằng “{text}”"), format!("every answer ends with “{text}”")),
                At::Any => pick(format!("câu trả lời luôn có “{text}”"), format!("every answer holds “{text}”")),
            },
            Check::NotIn(Lang::Vietnamese) => pick("câu trả lời bằng tiếng Việt phải viết lại".into(), "an answer in Vietnamese is written again".into()),
            Check::NotIn(Lang::English) => pick("câu trả lời bằng tiếng Anh phải viết lại".into(), "an answer in English is written again".into()),
            Check::Answer(Lang::Vietnamese) => pick("câu trả lời sai ngôn ngữ phải viết lại bằng tiếng Việt".into(), "an answer that is not in Vietnamese is written again".into()),
            Check::Answer(Lang::English) => pick("câu trả lời sai ngôn ngữ phải viết lại bằng tiếng Anh".into(), "an answer that is not in English is written again".into()),
            Check::Max { n, unit } => {
                let (v, e) = match unit {
                    Unit::Sentences => ("câu", "sentences"),
                    Unit::Words => ("từ", "words"),
                    Unit::Characters => ("ký tự", "characters"),
                    Unit::Lines => ("dòng", "lines"),
                    Unit::Paragraphs => ("đoạn", "paragraphs"),
                };
                pick(format!("câu trả lời không quá {n} {v}"), format!("no answer is longer than {n} {e}"))
            }
            Check::Percent { n, topics } => {
                // (The topics are kept in both languages.)
                let own = |t: &&String| t.chars().any(|c| !c.is_ascii()) == vi;
                // ("giảm giá, giảm" says it twice.)
                let mut t: Vec<String> = Vec::new();
                for x in topics.iter().filter(own) {
                    if t.len() < 2 && !t.iter().any(|y| y.contains(x.as_str()) || x.contains(y.as_str())) {
                        t.push(x.clone());
                    }
                }
                if t.is_empty() {
                    t = topics.iter().take(2).cloned().collect();
                }
                let t = t.join(", ");
                pick(format!("chặn mức trên {n} % khi nói về {t}"), format!("stops more than {n} % when it is about {t}"))
            }
            Check::NoEmoji => pick("bỏ mọi emoji".into(), "takes out every emoji".into()),
            Check::NoMarkdown => pick("câu trả lời thành văn bản thuần, không Markdown".into(), "answers become plain text without Markdown".into()),
            Check::Format("json") => pick("câu trả lời phải là JSON đúng cú pháp".into(), "every answer is valid JSON".into()),
            Check::Format("code") => pick("câu trả lời phải có khối mã".into(), "every answer holds a code block".into()),
            Check::Format("markdown") => pick("câu trả lời dài phải trình bày bằng Markdown".into(), "longer answers are laid out in Markdown".into()),
            Check::Format("concise") => pick("câu trả lời không quá 2.500 ký tự".into(), "no answer is longer than 2,500 characters".into()),
            Check::Format("direct") => pick("cắt câu mở đầu xin lỗi, “là một AI…”".into(), "cuts openings like “I'm sorry” or “As an AI”".into()),
            Check::Format(f) => pick(format!("định dạng {f}"), format!("format {f}")),
            Check::BeforeEnd(c) if c.is_empty() => pick("PUNI tự chạy test trước khi báo xong".into(), "PUNI runs the tests before work is done".into()),
            Check::BeforeEnd(c) => pick(format!("PUNI tự chạy `{c}` trước khi báo xong"), format!("PUNI runs `{c}` before work is done")),
            Check::BeforePush(c) if c.is_empty() => pick("chặn push khi test chưa chạy qua".into(), "stops a push until the tests have passed".into()),
            Check::BeforePush(c) => pick(format!("chặn push khi `{c}` chưa chạy qua"), format!("stops a push until `{c}` has passed")),
            Check::BeforeCommit(c) if c.is_empty() => pick("chặn commit khi test chưa chạy qua".into(), "stops a commit until the tests have passed".into()),
            Check::BeforeCommit(c) => pick(format!("chặn commit khi `{c}` chưa chạy qua"), format!("stops a commit until `{c}` has passed")),
        }
    }
}

// ------------------------------------------------------- patterns in code

const JS: &[&str] = &["js", "jsx", "mjs", "cjs", "ts", "tsx", "mts", "cts", "vue", "svelte", "astro"];
const TS: &[&str] = &["ts", "tsx", "mts", "cts", "vue", "svelte", "astro"];
const RS: &[&str] = &["rs"];
const MARKUP: &[&str] = &["html", "htm", "jsx", "tsx", "vue", "svelte", "astro", "php", "erb", "hbs", "cshtml", "razor"];
const STYLES: &[&str] = &["css", "scss", "sass", "less", "html", "vue", "svelte", "astro"];
const C_LIKE: &[&str] = &["c", "cc", "cpp", "cxx", "h", "hpp", "cs"];
/// Every kind of source file.
pub(super) const SOURCES: &[&str] = &[
    "js", "jsx", "mjs", "cjs", "ts", "tsx", "mts", "cts", "vue", "svelte", "astro", "rs", "py", "pyi", "go", "java", "kt", "kts", "scala", "cs", "fs", "vb", "c", "cc", "cpp", "cxx", "h", "hpp", "m", "mm", "swift", "dart", "rb", "php", "pl", "lua", "r",
    "jl", "ex", "exs", "erl", "hs", "ml", "clj", "zig", "nim", "sql", "sh", "bash", "zsh", "ps1", "psm1", "bat", "cmd", "css", "scss", "sass", "less", "html", "htm", "xml", "graphql", "proto", "tf", "gradle", "groovy",
];

/// A pattern owners ban in code.
pub struct Ban {
    pub id: &'static str,
    /// What owners call it, one form each.
    pub names: &'static [&'static str],
    /// Files it is looked for in; empty: every source file.
    exts: &'static [&'static str],
    /// Empty for what is found by a function (comments).
    re: &'static str,
    pub vi: &'static str,
    pub en: &'static str,
}

impl std::fmt::Debug for Ban {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        write!(f, "Ban({})", self.id)
    }
}

impl PartialEq for Ban {
    fn eq(&self, other: &Self) -> bool {
        self.id == other.id
    }
}

macro_rules! ban {
    ($id:literal, [$($n:literal),*], $exts:expr, $re:literal, $vi:literal, $en:literal) => {
        Ban { id: $id, names: &[$($n),*], exts: $exts, re: $re, vi: $vi, en: $en }
    };
}

/// The most specific names first is not needed: the longest name that fits wins.
pub(super) static BANS: &[Ban] = &[
    // These two are looked for in comments only: `status === 'TODO'` is code.
    ban!("todo", ["todo", "todos", "fixme", "todo/fixme", "todo comment", "todo comments", "comment todo", "chú thích todo"], &[], r"\b(?:TODO|FIXME|XXX)\b", "TODO, FIXME", "TODO and FIXME"),
    ban!(
        "placeholder",
        ["placeholder", "placeholders", "placeholder code", "code placeholder", "stub", "stubs", "code giữ chỗ", "mã giữ chỗ", "code giả", "mã giả giữ chỗ", "code dở dang", "code bỏ lửng"],
        &[],
        r"(?i)^\W*(?:\.\.\.|…)|\b(?:rest of (?:the |your )?(?:code|file|function|implementation)|(?:the )?existing code (?:here|stays|unchanged|remains)|your code here|implementation (?:goes )?here|implement (?:me|this|later)\b|not (?:yet )?implemented|phần còn lại (?:giữ|không|của (?:code|mã|file|tệp|hàm|lớp|class|component|module|trang|chương trình|đoạn))|code cũ giữ nguyên|giữ nguyên phần còn lại|thêm code (?:của bạn )?(?:vào )?đây)|\b(?-i:TODO|FIXME)\b",
        "code giữ chỗ (TODO, “phần còn lại giữ nguyên”…)",
        "placeholder code (TODO, “rest of the code”…)"
    ),
    ban!("any", ["any", "any type", "any types", "type any", "kiểu any", "kiểu dữ liệu any"], TS, r"(?m)(?:[:<,|&]|\bas\b|=>|\bextends\b|\btype\s+\w+(?:<[^\n=]*>)?\s*=|<[^<>\n()]*=)\s*any(?:\s*(?:[\[\])>,;=|&{}/?]|$))|\bany\[\]", "kiểu `any`", "the type `any`"),
    ban!("as any", ["as any"], TS, r"\bas\s+any\b", "`as any`", "`as any`"),
    ban!("unwrap", ["unwrap", "unwrap()", ".unwrap()", ".unwrap"], RS, r"\.unwrap\(\)|::unwrap\b", "`.unwrap()`", "`.unwrap()`"),
    ban!("expect", ["expect()", ".expect()", ".expect"], RS, r"\.expect\(|::expect\b", "`.expect()`", "`.expect()`"),
    ban!("panic", ["panic", "panic!", "panic!()"], RS, r"\bpanic!\s*[(\[{]", "`panic!`", "`panic!`"),
    ban!("unsafe", ["unsafe", "unsafe code", "unsafe block", "unsafe blocks", "code unsafe", "khối unsafe"], RS, r"\bunsafe\b", "`unsafe`", "`unsafe`"),
    ban!("println", ["println!", "println", "println!()"], RS, r"\bprintln!\s*\(", "`println!`", "`println!`"),
    ban!("dbg", ["dbg!", "dbg", "dbg!()"], RS, r"\bdbg!\s*\(", "`dbg!`", "`dbg!`"),
    ban!("var", ["var", "biến var"], JS, r"(?m)(?:^\s*|[;({})]\s*|\belse\s+)(?:export\s+)?var\s+[\w$\[{]", "`var`", "`var`"),
    ban!("console", ["console.log", "console.log()", "console logs", "console.logs", "console log"], JS, r"\bconsole\s*\??\.\s*log\s*\(", "`console.log`", "`console.log`"),
    ban!("debugger", ["debugger"], JS, r"(?m)(?:^|[;{})])\s*debugger\s*(?:[;}]|$)", "`debugger`", "`debugger`"),
    ban!("print", ["print()", "print", "print statement", "print statements", "lệnh print"], &["py", "pyi"], r"(?m)^\s*print\s*\(", "`print()`", "`print()`"),
    ban!(
        "star import",
        ["import *", "star import", "star imports", "wildcard import", "wildcard imports", "import sao", "import dấu sao"],
        &["js", "jsx", "mjs", "cjs", "ts", "tsx", "mts", "cts", "vue", "svelte", "astro", "py", "pyi", "java", "kt", "scala"],
        r"(?m)^\s*(?:from\s+\S+\s+import\s+\*|import\s+\*|import\s+(?:static\s+)?[\w.]+\.\*)",
        "`import *`",
        "`import *`"
    ),
    ban!("default export", ["default export", "default exports", "export default"], JS, r"\bexport\s+default\b|\bexport\s*\{[^}]*\bas\s+default\b", "`export default`", "`export default`"),
    ban!("require", ["require()", "require"], JS, r"(?:^|[^.\w])require\s*\(", "`require()`", "`require()`"),
    ban!("enum", ["enum", "enums"], TS, r"(?m)^\s*(?:export\s+)?(?:declare\s+)?(?:const\s+)?enum\s+\w", "`enum`", "`enum`"),
    ban!("eslint-disable", ["eslint-disable", "eslint disable", "eslint-disable comments"], JS, r"eslint-disable", "`eslint-disable`", "`eslint-disable`"),
    ban!("ts-ignore", ["@ts-ignore", "ts-ignore", "@ts-nocheck", "ts-nocheck", "@ts-expect-error", "@ts-ignore/@ts-nocheck"], JS, r"@ts-(?:ignore|nocheck|expect-error)", "`@ts-ignore`", "`@ts-ignore`"),
    ban!("eval", ["eval", "eval()"], &["js", "jsx", "mjs", "cjs", "ts", "tsx", "py", "php", "rb"], r"(?m)(?:^|[^.\w])eval\s*\(|\b(?:window|globalThis|global|self)\.eval\s*\(|\(\s*0\s*,\s*eval\s*\)", "`eval()`", "`eval()`"),
    ban!("inline style", ["inline style", "inline styles", "inline css", "style inline", "css inline"], MARKUP, r#"\sstyle\s*=\s*(?:["']|\{\s*(?:\[[^\]]*)?\{)|\s(?::|v-bind:)style\s*=\s*["']\s*[\[{]|\sstyle:[\w-]+\s*=|\[style\.[\w.%-]+\]\s*=|\[ngStyle\]\s*="#, "style viết thẳng vào thẻ", "inline styles"),
    ban!("!important", ["!important", "important"], STYLES, r"!\s*important\b", "`!important`", "`!important`"),
    ban!("innerHTML", ["innerhtml", "dangerouslysetinnerhtml"], JS, r"\.innerHTML\s*\+?=|\bdangerouslySetInnerHTML\b", "`innerHTML`", "`innerHTML`"),
    ban!("goto", ["goto"], C_LIKE, r"\bgoto\s+\w", "`goto`", "`goto`"),
    ban!("tabs", ["tab", "tabs", "dấu tab", "ký tự tab", "tab character", "tab characters"], &[], r"(?m)^ *\t", "thụt dòng bằng tab", "indenting with tabs"),
    ban!("select *", ["select *", "select sao"], &["sql", "js", "jsx", "mjs", "cjs", "ts", "tsx", "mts", "cts", "vue", "svelte", "py", "php", "java", "cs", "go", "rb", "rs", "kt", "scala", "swift", "dart"], r"(?i)\bselect\s+(?:(?:distinct|all|top\s+\d+)\s+)?(?:\w+\.)?\*\s*(?:,|\sfrom\b)", "`SELECT *`", "`SELECT *`"),
    ban!("comments", ["comment", "comments", "chú thích", "code comment", "code comments", "comment code", "chú thích code", "comment trong code"], &[], "", "chú thích trong mã", "comments"),
];

/// Pages with scripts in them: what is looked for in JavaScript is looked for
/// between their `<script>` and `</script>`.
const SCRIPTED: &[&str] = &["html", "htm", "php", "cshtml", "razor", "erb", "hbs", "ejs", "jsp", "twig"];

fn scripts(text: &str) -> String {
    static SCRIPT: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?is)<script\b([^>]*)>(.*?)(?:</script>|\z)").expect("script"));
    let runs = |attrs: &str| {
        let low = attrs.to_ascii_lowercase();
        !low.contains("type") || ["javascript", "module", "babel", "ecmascript"].iter().any(|t| low.contains(t))
    };
    SCRIPT.captures_iter(text).filter(|c| runs(&c[1])).map(|c| c[2].to_string()).collect::<Vec<_>>().join("\n")
}

/// Files where a tab at a line's start belongs there.
const TAB_FILES: &[&str] = &["go", "mk", "tsv", "makefile"];

pub(super) fn ext_of(path: &str) -> String {
    let name = path.rsplit(['/', '\\']).next().unwrap_or(path).to_ascii_lowercase();
    match name.rsplit_once('.') {
        Some((stem, e)) if !stem.is_empty() || e.len() <= 4 => e.to_string(),
        _ => name,
    }
}

impl Ban {
    /// Whether it is looked for in this file.
    pub fn looks_at(&self, ext: &str) -> bool {
        if self.id == "tabs" && TAB_FILES.contains(&ext) {
            return false;
        }
        if self.exts.is_empty() { SOURCES.contains(&ext) } else { self.exts.contains(&ext) || self.in_scripts(ext) }
    }

    /// Only the scripts of such a file count.
    fn in_scripts(&self, ext: &str) -> bool {
        SCRIPTED.contains(&ext) && self.exts.contains(&"js") && !self.exts.contains(&ext)
    }

    fn regex(&self) -> Option<&'static Regex> {
        static ALL: LazyLock<Vec<Option<Regex>>> = LazyLock::new(|| BANS.iter().map(|b| (!b.re.is_empty()).then(|| Regex::new(b.re).expect(b.id))).collect());
        ALL[BANS.iter().position(|b| b.id == self.id)?].as_ref()
    }

    /// What of it `text` holds, one entry each.
    fn found(&self, text: &str, ext: &str) -> Vec<String> {
        if self.in_scripts(ext) {
            return self.found(&scripts(text), "js");
        }
        // Work left open in the code itself: `todo!()`, `throw new Error('Not implemented')`.
        static OPEN: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)\b(?:unimplemented|todo)!\s*[(\[{]|\b(?:throw|raise|panic|error|exception)\w*\b[^\n]{0,40}\bnot (?:yet )?implemented").expect("open"));
        match self.regex() {
            Some(re) if matches!(self.id, "todo" | "placeholder") => {
                let said: Vec<&str> = scan(text, ext).0.iter().map(|r| r.inside).collect();
                // "// todo: sửa sau", but not "// todo list" of an app for them.
                static SMALL: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?im)^[\s*]*@?(?:todo|fixme)\b[ \t]*(?:[:(\-–—]|$|(?:[^\s\w]|[^\W\d_])\S*)").expect("todo"));
                const THINGS: &[&str] = &["list", "lists", "app", "apps", "item", "items", "card", "cards", "component", "components", "page", "store", "api", "model", "models", "table", "id", "ids", "type", "types", "view", "form", "input", "data", "state", "title", "text", "is", "are", "có", "được", "đã", "của"];
                let small = said.iter().flat_map(|c| SMALL.find_iter(c)).map(|m| m.as_str()).filter(|m| self.id == "todo" && !re.is_match(m) && !m.split_whitespace().last().is_some_and(|w| THINGS.contains(&w.to_lowercase().trim_matches(|c: char| !c.is_alphabetic()))));
                // (`raise NotImplementedError` is how an abstract method is written.)
                let open = OPEN.find_iter(text).map(|m| m.as_str()).filter(|m| self.id == "placeholder" && !m.contains("NotImplemented") || m.to_lowercase().starts_with("todo!"));
                said.iter().flat_map(|c| re.find_iter(c)).map(|m| m.as_str()).chain(small).chain(open).map(|m| m.trim().to_string()).collect()
            }
            Some(re) => re.find_iter(text).map(|m| m.as_str().trim().to_string()).chain(self.handed_on(text, ext)).collect(),
            None => scan(text, ext).0.iter().filter(|r| !r.doc && !working_comment(r.whole)).map(|r| r.whole.trim().to_string()).collect(),
        }
    }

    /// Ways to use it that only code itself tells from words about it:
    /// `.then(console.log)`, `if x: print(x)`.
    fn handed_on(&self, text: &str, ext: &str) -> Vec<String> {
        static LOG: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?m)\bconsole\s*\??\.\s*log\b\s*(?:[^(\s\w]|$)").expect("log"));
        static PRINT: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\bprint\s*\(").expect("print"));
        match self.id {
            "console" if text.contains("console") => LOG.find_iter(&scan(text, ext).1).map(|_| "console.log".to_string()).collect(),
            "print" if text.contains("print") => {
                let code = scan(text, ext).1;
                let named = |at: usize| {
                    let line = code[..at].rsplit('\n').next().unwrap_or("");
                    // (At the start of a line it was found already.)
                    let before = line.trim_end();
                    before.is_empty() || before.ends_with('.') || before.ends_with("def")
                };
                PRINT.find_iter(&code).filter(|m| !named(m.start())).map(|_| "print(".to_string()).collect()
            }
            _ => Vec::new(),
        }
    }

    /// The first one a change from `old` to `new` adds.
    pub fn added(&self, old: &str, new: &str, ext: &str) -> Option<String> {
        // (`: any;` and `: any = 1` are the same one.)
        let key = |t: &str| t.split(|c: char| !c.is_alphanumeric()).filter(|w| !w.is_empty()).collect::<Vec<_>>().join(" ");
        let mut was: Vec<String> = self.found(old, ext).iter().map(|t| key(t)).collect();
        for hit in self.found(new, ext) {
            match was.iter().position(|w| *w == key(&hit)) {
                Some(i) => {
                    was.swap_remove(i);
                }
                None => return Some(text::truncate_chars(&hit, 60)),
            }
        }
        None
    }
}

/// How a comment begins in files with this extension.
fn comment_marks(ext: &str) -> &'static [&'static str] {
    match ext {
        "py" | "pyi" | "rb" | "sh" | "bash" | "zsh" | "ps1" | "psm1" | "pl" | "r" | "jl" | "ex" | "exs" | "tf" | "nim" => &["#"],
        "sql" | "lua" | "hs" => &["--"],
        "html" | "htm" | "xml" => &["<!--"],
        "vue" | "svelte" | "astro" => &["//", "/*", "<!--", "{/*"],
        "css" => &["/*"],
        "clj" => &[";"],
        "bat" | "cmd" => &["rem ", "::"],
        "php" => &["//", "/*", "#"],
        "jsx" | "tsx" => &["//", "/*", "{/*"],
        _ => &["//", "/*"],
    }
}

/// Comments that do something, or that belong to a file: they stay.
fn working_comment(t: &str) -> bool {
    const KEEP: &[&str] = &[
        "#!", "#[", "#include", "#define", "#if", "#endif", "#else", "#pragma", "#region", "#endregion", "#requires", "# -*-", "# type:", "# noqa", "# pylint", "# pyright", "# mypy", "# fmt:", "// eslint-", "/* eslint-", "// @ts-", "// prettier-", "// biome-",
        "// spdx", "/* spdx", "# spdx", "// copyright", "/* copyright", "# copyright", "/// <reference", "//go:", "// +build", "/*!", "# frozen_string_literal", "// swift-tools", "// @vitest", "// @jest", "//# source", "/*#__", "/* @__", "/*@__", "/* webpack", "/* @vite", "/* istanbul",
        "/* c8", "/* v8", "// c8", "// istanbul", "// biome", "/* prettier", "<!-- prettier", "<!-- eslint", "<!--[if", "<![", "# ruff", "# isort", "# shellcheck", "# nosec", "# pragma", "# syntax", "// nolint", "// clang-format", "// noinspection", "// ignore_for_file", "// ignore:", "// dart format",
    ];
    // Types that JavaScript has nowhere else than in a comment.
    static TYPES: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"@(?:type|typedef|template|satisfies|overload|import)\b|@(?:param|returns?|property|prop|this|extends|implements)\s*\{").expect("types"));
    let low = t.trim_start().to_lowercase();
    KEEP.iter().any(|k| low.starts_with(k)) || low.starts_with("/**") && TYPES.is_match(t)
}

/// The comment a script for `sed` or `perl` writes into a file: `1i // ghi chú`.
pub(super) fn comment_in_script(script: &str, ext: &str) -> Option<String> {
    comment_marks(ext).iter().find_map(|m| {
        script.match_indices(m).find_map(|(at, _)| {
            let free = script[..at].chars().next_back().is_none_or(|c| c.is_whitespace() || c == '\\') || script[..at].ends_with("\\n");
            let said = &script[at..];
            (free && said[m.len()..].trim_start().starts_with(char::is_alphabetic) && !working_comment(said)).then(|| text::truncate_chars(said, 60))
        })
    })
}

/// What the comments of `text` say, line by line.
pub(super) fn comments(text: &str, ext: &str) -> Vec<String> {
    let said = scan(text, ext).0;
    said.iter().flat_map(|r| r.inside.lines()).map(|l| l.trim().trim_start_matches('*').trim().to_string()).filter(|l| !l.is_empty()).collect()
}

/// A comment of a file.
struct Remark<'t> {
    /// With what begins it.
    whole: &'t str,
    inside: &'t str,
    /// A docstring of Python.
    doc: bool,
}

/// The comments of `text`, also over several lines, behind code and in Python's
/// docstrings, and its code: all the rest, without what its strings say. Strings
/// are no comments, whatever stands in them.
fn scan<'t>(text: &'t str, ext: &str) -> (Vec<Remark<'t>>, String) {
    let hash = matches!(ext, "py" | "pyi" | "rb" | "sh" | "bash" | "zsh" | "ps1" | "psm1" | "pl" | "r" | "jl" | "ex" | "exs" | "tf" | "nim" | "php" | "graphql");
    let dashes = matches!(ext, "sql" | "lua" | "hs");
    let markup = matches!(ext, "html" | "htm" | "xml" | "vue" | "svelte" | "astro" | "php" | "erb" | "hbs" | "cshtml" | "razor");
    let slashes = !matches!(ext, "py" | "pyi" | "rb" | "sh" | "bash" | "zsh" | "ps1" | "psm1" | "pl" | "r" | "jl" | "ex" | "exs" | "nim" | "sql" | "lua" | "hs" | "html" | "htm" | "xml" | "css" | "bat" | "cmd" | "erl" | "clj" | "vb" | "ml");
    let blocks: &[(&str, &str)] = match ext {
        "html" | "htm" | "xml" => &[("<!--", "-->")],
        "py" | "pyi" | "sh" | "bash" | "zsh" | "r" | "ex" | "exs" | "bat" | "cmd" | "erl" | "clj" | "vb" => &[],
        "rb" => &[("=begin", "=end")],
        "ps1" | "psm1" => &[("<#", "#>")],
        "lua" => &[("--[[", "]]")],
        "hs" => &[("{-", "-}")],
        "ml" | "fs" => &[("(*", "*)")],
        _ if markup => &[("<!--", "-->"), ("/*", "*/")],
        _ => &[("/*", "*/")],
    };
    // In running text an apostrophe is no quotation mark.
    let quotes: &[char] = match ext {
        "html" | "htm" | "xml" | "bat" | "cmd" => &[],
        "rs" | "vb" | "clj" | "hs" | "ml" => &['"'],
        "js" | "jsx" | "mjs" | "cjs" | "ts" | "tsx" | "mts" | "cts" | "vue" | "svelte" | "astro" | "go" | "kt" | "scala" => &['"', '\'', '`'],
        _ => &['"', '\''],
    };
    let mut out = Vec::new();
    let mut code = String::with_capacity(text.len());
    let mut at = 0;
    let mut bare = true; // only blanks on this line so far
    // Where this line ends: looked for once, it may be all of a big file.
    let mut stop = None;
    while let Some(c) = text[at..].chars().next() {
        let rest = &text[at..];
        let end = stop.filter(|s| *s >= at).unwrap_or_else(|| at + rest.find('\n').unwrap_or(rest.len()));
        stop = Some(end);
        let line = &text[at..end];
        let alone = text[..at].chars().next_back().is_none_or(|b| b.is_whitespace() || matches!(b, ';' | '{' | '}' | ')' | ','));
        if let Some((open, close)) = blocks.iter().find(|(o, _)| rest.starts_with(o)) {
            let end = rest[open.len()..].find(close).map_or(rest.len(), |e| open.len() + e);
            let all = (end + close.len()).min(rest.len());
            out.push(Remark { whole: &rest[..all], inside: &rest[open.len()..end], doc: false });
            at += all;
            continue;
        }
        // (`\/\//` ends an expression.)
        let mark = if slashes && rest.starts_with("//") && !text[..at].ends_with([':', '\\']) {
            2
        } else if hash && c == '#' && alone || ext == "clj" && c == ';' || ext == "erl" && c == '%' || ext == "vb" && c == '\'' {
            1
        } else if dashes && rest.starts_with("--") {
            2
        } else if matches!(ext, "bat" | "cmd") && bare && (line.starts_with("::") || line.get(..4).is_some_and(|r| r.eq_ignore_ascii_case("rem "))) {
            if c == ':' { 2 } else { 4 }
        } else if bare && slashes && line.starts_with("* ") {
            // A line in the middle of `/** … */`, when only a part was given.
            2
        } else {
            0
        };
        if mark > 0 {
            out.push(Remark { whole: line, inside: &line[mark..], doc: false });
            at += line.len();
            continue;
        }
        if matches!(ext, "py" | "pyi") && (rest.starts_with("\"\"\"") || rest.starts_with("\'\'\'")) {
            let end = rest[3..].find(&rest[..3]).map_or(rest.len(), |e| e + 3);
            if bare {
                out.push(Remark { whole: &rest[..(end + 3).min(rest.len())], inside: &rest[3..end], doc: true });
            }
            at += (end + 3).min(rest.len());
            bare = false;
            continue;
        }
        if quotes.contains(&c) {
            // To its end; one that is never closed ends with its line.
            let mut end = None;
            let mut skip = false;
            for (i, x) in rest.char_indices().skip(1) {
                if skip {
                    skip = false;
                } else if x == '\\' {
                    skip = true;
                } else if x == c {
                    end = Some(i + 1);
                    break;
                } else if x == '\n' && c != '`' {
                    break;
                }
            }
            at += end.unwrap_or(1);
            code.push(c);
            bare = false;
            continue;
        }
        bare = c == '\n' || bare && c.is_whitespace();
        code.push(c);
        at += c.len_utf8();
    }
    (out, code)
}

/// Files their own program writes: neither an edit nor a command shows which lines go.
pub(super) fn of_an_office(path: &str) -> bool {
    matches!(ext_of(path).as_str(), "xlsx" | "xlsm" | "xls" | "ods" | "docx" | "doc" | "odt" | "pptx" | "ppt" | "odp" | "pdf")
}

/// Whether a command installs `what`, a program or a library: `winget install
/// Docker.DockerDesktop`, `npm i -D eslint`, `python-3.13-amd64.exe /quiet`.
pub(super) fn installs(r: &Run, what: &str) -> bool {
    // Here a program goes by the name of its maker, too: `Python.Python.3.12`.
    const OF_THE_PC: &[&str] = &["winget", "choco", "cinst", "scoop", "brew", "apt", "apt-get", "dnf", "yum", "zypper", "pacman", "apk", "snap", "flatpak"];
    const CMDLETS: &[&str] = &["install-package", "install-module", "install-script", "add-appxpackage"];
    const OF_A_PROJECT: &[&str] = &["npm", "pnpm", "yarn", "bun", "pip", "pipx", "uv", "poetry", "pdm", "rye", "conda", "mamba", "cargo", "gem", "go", "dotnet", "composer", "corepack", "volta"];
    const VERBS: &[&str] = &["install", "i", "in", "ins", "add", "require", "get", "create", "enable", "prepare", "-s", "-sy", "-syu"];
    let plain = |t: &str| t.chars().filter(|c| c.is_alphanumeric()).flat_map(char::to_lowercase).collect::<String>();
    let want = plain(what);
    let want = if matches!(want.as_str(), "python3" | "pip3") { want.trim_end_matches('3') } else { want.as_str() };
    if want.is_empty() {
        return false;
    }
    // (`Git.Git`, not `GitHub.cli`: a short name has to stand by itself.)
    let named = |t: &str| {
        let whole = |p: &str| p == want || p.trim_end_matches(|c: char| c.is_ascii_digit()) == want;
        want.len() > 4 && plain(t).contains(want) || t.split(|c: char| !c.is_alphanumeric()).any(|p| whole(&p.to_lowercase()))
    };
    // `eslint@9` and `python=3.11`, not `eslint-plugin-vue` and `@types/eslint`.
    let library = |t: &str| {
        let low = t.to_lowercase();
        let name = low.char_indices().skip(1).find(|(_, c)| matches!(c, '@' | '=' | '<' | '>' | '~' | '!' | '[' | ';' | ' ')).map_or(low.as_str(), |(i, _)| &low[..i]);
        !name.starts_with("@types/") && plain(name.rsplit('/').next().unwrap_or(name)) == want
    };
    let words: Vec<&str> = r.args.iter().map(|a| a.text.as_str()).collect();
    let program = crate::coding::launchers::program(&r.head.text);
    let program = program.trim_end_matches('3');
    // `wsl --install`, and a system in it: `wsl --install -d Ubuntu`
    if program == "wsl" && words.iter().any(|w| w.eq_ignore_ascii_case("--install")) {
        return want == "wsl" || words.iter().any(|w| named(w));
    }
    let verb = words.iter().take(3).position(|w| VERBS.contains(&w.to_lowercase().as_str()));
    // (`--id=Docker.DockerDesktop`)
    let value = |w: &str| if w.starts_with('-') { w.split_once('=').map(|(_, v)| v.to_string()) } else { Some(w.to_string()) };
    let given = |from: usize, is: &dyn Fn(&str) -> bool| words[from..].iter().filter_map(|w| value(*w)).any(|w| is(&w));
    let by_manager = match verb {
        _ if CMDLETS.contains(&program) => given(0, &named),
        // `uv python install 3.12`, `pyenv install 3.12`
        Some(k) if want == "python" && (program == "pyenv" || matches!(program, "uv" | "py") && (k == 0 || words[0] == "python")) && words[k] == "install" => true,
        Some(k) if OF_THE_PC.contains(&program) => given(k + 1, &named),
        Some(k) if OF_A_PROJECT.contains(&program) => given(k + 1, &library),
        _ => false,
    };
    let last = |t: &str| t.trim_matches(['"', '\'']).rsplit(['/', '\\']).next().unwrap_or("").to_string();
    by_manager || super::beyond::sets_up(r) && std::iter::once(r.head.text.as_str()).chain(words.iter().copied()).any(|t| named(&last(t)))
}

/// The names of libraries a manifest lists; `None` for other files.
pub(super) fn dependencies(path: &str, text: &str) -> Option<Vec<String>> {
    let name = path.rsplit(['/', '\\']).next().unwrap_or(path).to_ascii_lowercase();
    let mut out = Vec::new();
    match name.as_str() {
        "package.json" => {
            let v: serde_json::Value = serde_json::from_str(text.trim_start_matches('\u{feff}')).ok()?;
            for k in ["dependencies", "devDependencies", "peerDependencies", "optionalDependencies"] {
                out.extend(v.get(k).and_then(serde_json::Value::as_object).into_iter().flat_map(|o| o.keys().cloned()));
            }
        }
        "cargo.toml" | "pyproject.toml" => {
            let mut inside = false;
            for l in text.lines() {
                let t = l.trim();
                if t.starts_with('[') && t.ends_with(']') && !t.contains('=') {
                    let head = t.trim_matches(['[', ']']);
                    inside = head.ends_with("dependencies") || head.contains("dependencies.");
                    if let Some((_, one)) = head.split_once("dependencies.") {
                        out.push(one.trim_matches('"').to_string());
                        inside = false;
                    }
                    continue;
                }
                if inside {
                    if let Some((k, _)) = t.split_once('=').filter(|(k, _)| !k.trim().is_empty() && !k.trim_start().starts_with('#')) {
                        out.push(k.trim().trim_matches('"').split('.').next().unwrap_or("").to_string());
                    }
                }
            }
            // dependencies = ["requests>=2", …]
            if name == "pyproject.toml" {
                static LIST: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?s)\bdependencies\s*=\s*\[(.*?)\]").expect("list"));
                static ONE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r#"["']([A-Za-z0-9_.-]+)"#).expect("one"));
                for c in LIST.captures_iter(text) {
                    out.extend(ONE.captures_iter(&c[1]).map(|m| m[1].to_string()));
                }
            }
        }
        n if n.starts_with("requirements") && n.ends_with(".txt") => {
            out.extend(text.lines().map(str::trim).filter(|l| !l.is_empty() && !l.starts_with(['#', '-'])).map(|l| l.split(['=', '<', '>', '~', '!', '[', ';', ' ', '@']).next().unwrap_or("").to_lowercase()));
        }
        "go.mod" => {
            static NEED: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?m)^\s*(?:require\s+)?([\w.-]+\.[\w-]+/\S+)\s+v\d").expect("go"));
            out.extend(NEED.captures_iter(text).map(|c| c[1].to_string()));
        }
        n if n.ends_with(".csproj") || n.ends_with(".fsproj") => {
            static REF: LazyLock<Regex> = LazyLock::new(|| Regex::new(r#"<PackageReference\s+Include="([^"]+)""#).expect("ref"));
            out.extend(REF.captures_iter(text).map(|c| c[1].to_string()));
        }
        "gemfile" | "pubspec.yaml" | "composer.json" => {
            static GEM: LazyLock<Regex> = LazyLock::new(|| Regex::new(r#"(?m)^\s*gem\s+["']([^"']+)|^\s*"([\w.-]+/[\w.-]+)"\s*:"#).expect("gem"));
            out.extend(GEM.captures_iter(text).filter_map(|c| c.get(1).or(c.get(2)).map(|m| m.as_str().to_string())));
        }
        _ => return None,
    }
    out.retain(|d| !d.is_empty());
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ban(id: &str) -> &'static Ban {
        BANS.iter().find(|b| b.id == id).expect(id)
    }

    #[test]
    fn bans_find_code_and_leave_words_alone() {
        let hit = |id: &str, ext: &str, new: &str| ban(id).looks_at(ext) && ban(id).added("", new, ext).is_some();
        for (id, ext, code) in [
            ("any", "ts", "const x: Array<any> = []"),
            ("any", "ts", "function f(a: any): any {"),
            ("any", "tsx", "(window as any).x = 1"),
            ("any", "ts", "type T = Record<string, any>;"),
            ("unwrap", "rs", "let a = b.unwrap();"),
            ("console", "js", "for(let i=0;i<n;i++){ console.log(i) }"),
            ("var", "js", "  var a = 1;"),
            ("todo", "py", "# TODO: later"),
            ("placeholder", "ts", "// ... rest of the code"),
            ("placeholder", "ts", "// ..."),
            ("star import", "py", "from os import *"),
            ("star import", "ts", "import * as fs from 'fs'"),
            ("comments", "rs", "    // adds one\n    a + 1"),
            ("comments", "py", "# loads it\nx = 1"),
            ("tabs", "py", "\tx = 1"),
            ("print", "py", "    print(x)"),
            ("inline style", "html", "<p style=\"color:red\">"),
            ("inline style", "tsx", "<View style={{ flex: 1 }}>"),
            ("inline style", "tsx", "<View style={[styles.a, { flex: 1 }]}>"),
            ("todo", "ts", "const a = 1; // TODO later"),
            ("todo", "tsx", "<div>{/* FIXME: màu */}</div>"),
            ("todo", "ts", "/**\n * TODO: x\n */"),
            ("todo", "ts", " * TODO: x"),
            ("todo", "html", "<!-- TODO: thêm ảnh -->"),
            ("todo", "py", "def f():\n    \"\"\"TODO: viết sau.\"\"\""),
            ("todo", "sql", "-- TODO index"),
            ("todo", "sh", "cd a # TODO"),
            ("todo", "rs", "fn a() { todo!() }"),
            ("placeholder", "tsx", "{/* ... */}"),
            ("placeholder", "py", "# phần còn lại của code giữ nguyên"),
            ("comments", "js", "const a = 1; // tổng tiền"),
            ("comments", "py", "tong = gia * so_luong  # tính tổng"),
            ("comments", "css", ".a { color: red; /* đỏ */ }"),
            ("comments", "js", "/**\n * Adds two numbers.\n */\nfunction a() {}"),
            ("comments", "rs", "/// What it does.\nfn a() {}"),
            ("any", "ts", "export type Data = any;"),
            ("any", "ts", "export type Callback = (value: string) => any;"),
            ("any", "ts", "export class A<T = any> {}"),
            ("console", "js", "load().then(console.log);"),
            ("console", "html", "<p>x</p><script>\nconsole.log(1)\n</script>"),
            ("var", "html", "<script> var gia = 1; </script>"),
            ("debugger", "js", "if (a) debugger;"),
            ("inline style", "vue", "<p :style=\"{ color: 'red' }\">"),
            ("todo", "js", "const a = 1; // todo: sửa sau"),
            ("todo", "js", "// todo sửa sau"),
            ("print", "py", "if debug: print(x)"),
            ("print", "py", "[print(x) for x in y]"),
            ("select *", "tsx", "db.query(`SELECT DISTINCT * FROM a`)"),
            ("placeholder", "js", "throw new Error('Not implemented')"),
            ("placeholder", "rs", "unimplemented!()"),
            ("placeholder", "js", "function f() { // your code here\n}"),
        ] {
            assert!(hit(id, ext, code), "{id}: {code}");
        }
        for (id, ext, code) in [
            ("any", "ts", "// Note: any value is fine\nconst company = any_value"),
            ("any", "rs", "let x: any = 1"),
            ("unwrap", "rs", "x.unwrap_or(1)"),
            ("todo", "ts", "const todoList = todos.filter(t => t.todo)"),
            ("todo", "ts", "type Status = 'TODO' | 'IN_PROGRESS' | 'DONE'"),
            ("todo", "js", "a.b=[1,'TODO',c];".repeat(20_000).as_str()),
            ("todo", "html", "<h1>TODO list</h1>"),
            ("todo", "tsx", "<h1>TODO</h1> // list"),
            ("todo", "py", "STATES = {\"TODO\": 1}  # các trạng thái"),
            ("todo", "js", "const u = 'http://x/TODO'; const t = `# TODO ${n}`"),
            ("todo", "css", ".a { color: #fff } /* màu */"),
            ("inline style", "tsx", "<View style={styles.container}>"),
            ("inline style", "tsx", "<Text style={[styles.a, styles.b]}>"),
            ("placeholder", "ts", "// lấy phần còn lại của phép chia"),
            ("placeholder", "tsx", "<input placeholder=\"Enter your code here\" />"),
            ("placeholder", "ts", "type Status = 'TODO' | 'DONE'"),
            ("placeholder", "py", "class A:\n    def f(self):\n        raise NotImplementedError('not implemented')"),
            ("placeholder", "html", "<input placeholder=\"Nhập tên\">"),
            ("placeholder", "ts", "const all = [...a, ...b]; // spread"),
            ("var", "js", "const variable = 'var x'"),
            ("comments", "py", "#!/usr/bin/env python\n# noqa\nx = '# no'"),
            ("comments", "rs", "#[test]\nfn b() {}\nlet u = \"http://x\";"),
            ("comments", "js", "/** @type {import('vite').UserConfig} */\nexport default {}"),
            ("comments", "js", "const re = /^https?:\\/\\//;\nconst s = '// no';"),
            ("comments", "ts", "// eslint-disable-next-line\nconst a = 1; // @ts-expect-error"),
            ("any", "ts", "const x = any;\nconst any = 1;"),
            ("console", "js", "// console.log is not used here\nconst s = 'console.log';\nconsole.error(1)"),
            ("todo", "ts", "// todo list of the user\nconst a = 1; // the todo app"),
            ("inline style", "vue", "<p :style=\"styles.a\" class=\"b\">"),
            ("print", "py", "def print(x): pass\nlog.print(x)\ns = 'print(x)'"),
            ("var", "html", "<p>var x</p><script type=\"application/json\">{\"a\": \"var x\"}</script>"),
            ("tabs", "go", "\tx := 1"),
            ("print", "py", "footprint(x)"),
        ] {
            assert!(!hit(id, ext, code), "{id}: {code}");
        }
        // What was there before is not added by an edit that keeps it.
        assert_eq!(ban("any").added("let a: any;", "let a: any;\nlet b = 1;", "ts"), None);
        assert!(ban("any").added("let a: any;", "let a: any;\nlet b: any;", "ts").is_some());
        assert_eq!(ban("any").added("let a: any;", "let a: any = 1;", "ts"), None);
        assert_eq!(comment_in_script("1i // ghi chú", "js").as_deref(), Some("// ghi chú"));
        assert_eq!(comment_in_script("s/foo//", "js"), None);
        assert_eq!(comment_in_script("s#a#b#g", "py"), None);
    }

    #[test]
    fn manifests_name_their_libraries() {
        assert_eq!(dependencies("a/package.json", r#"{"dependencies":{"react":"1"},"devDependencies":{"vite":"2"}}"#).unwrap(), ["react", "vite"]);
        assert_eq!(dependencies("Cargo.toml", "[package]\nname = \"x\"\n[dependencies]\nserde = \"1\"\ntokio = { version = \"1\" }\n[dev-dependencies.rand]\nversion = \"1\"\n[features]\na = []").unwrap(), ["serde", "tokio", "rand"]);
        assert_eq!(dependencies("requirements.txt", "requests>=2\n# c\nflask==1\n").unwrap(), ["requests", "flask"]);
        assert_eq!(dependencies("pyproject.toml", "[project]\ndependencies = [\n \"httpx>=1\",\n \"rich\"\n]").unwrap(), ["httpx", "rich"]);
        assert_eq!(dependencies("main.rs", "x"), None);
    }

    #[test]
    fn comments_are_found_behind_code_and_over_several_lines() {
        assert_eq!(comments("let a = 1; // số một\nlet u = \"http://x\";\n// hai", "rs"), ["số một", "hai"]);
        assert_eq!(comments("x = 1  # số một\ny = '# không'", "py"), ["số một"]);
        assert_eq!(comments("/**\n * Tính tổng.\n * @param {number} gia giá\n */\nfunction a(gia) {}", "js"), ["Tính tổng.", "@param {number} gia giá"]);
        assert_eq!(comments("def a():\n    \"\"\"Tính tổng.\"\"\"\n", "py"), ["Tính tổng."]);
    }
}
