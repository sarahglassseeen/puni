//! What the entries of directive lines name: `Cấm sửa: thư mục KeToan, file
//! .env`, `Cấm lệnh: mọi lệnh git push`. People write them the way they talk.
//!
//! Nothing here guesses. An entry is taken as it stands when it can only be a
//! path or a command, else it is read like a sentence ("Cấm" + entry), and
//! what is still not understood is handed back: the line is then told to the
//! model, and Settings says which words name nothing. A pattern made of free
//! words would look like protection and stop nothing.

use super::*;

/// One entry of a line, between commas that stand outside quotation marks and
/// brackets ("file Excel (*.xlsx, *.xls)").
#[derive(Debug, Clone, PartialEq, Default)]
pub(in crate::rules) struct Part {
    pub raw: String,
    /// What stands in quotation marks in it.
    pub quoted: Vec<String>,
}

pub(in crate::rules) fn parts(value: &str) -> Vec<Part> {
    let chars: Vec<char> = value.chars().collect();
    let mut out = vec![Part::default()];
    let closes = chars.iter().rposition(|c| *c == ')');
    let (mut i, mut deep) = (0, 0usize);
    while i < chars.len() {
        let c = chars[i];
        let last = out.last_mut().expect("one at least");
        if let Some(end) = quotation(&chars, i) {
            last.raw.extend(&chars[i..=end]);
            last.quoted.push(chars[i + 1..end].iter().collect::<String>().trim().to_string());
            i = end + 1;
            continue;
        }
        match c {
            '(' if closes.is_some_and(|e| e > i) => deep += 1,
            ')' => deep = deep.saturating_sub(1),
            ',' | ';' | '，' if deep == 0 => {
                out.push(Part::default());
                i += 1;
                continue;
            }
            _ => {}
        }
        last.raw.push(c);
        i += 1;
    }
    for p in &mut out {
        p.raw = p.raw.trim().to_string();
        p.quoted.retain(|q| !q.is_empty());
    }
    out.retain(|p| p.raw.chars().any(char::is_alphanumeric) || p.raw.contains('*'));
    out
}

/// `raw` without the dot or the mark that ends the line.
fn bare_end(raw: &str) -> &str {
    let t = raw.trim().trim_end_matches(['!', ';', ':']).trim_end();
    // ... but not the folder in `git add .`.
    let t = t.strip_suffix('.').filter(|r| !r.is_empty() && !r.ends_with(['.', '\\', '/', ' '])).unwrap_or(t);
    t.trim_matches(|c| matches!(c, '"' | '“' | '”' | '`')).trim()
}

/// "KeToan (sổ sách)": the entry and the remark behind it.
fn remark(t: &str) -> (&str, Option<&str>) {
    match t.find(" (").filter(|_| t.ends_with(')')) {
        Some(i) => (t[..i].trim(), Some(t[i + 2..t.len() - 1].trim())),
        None => (t, None),
    }
}

// ------------------------------------------------------------------- files

/// What a line about files stands for.
#[derive(Debug, Default, PartialEq)]
pub(in crate::rules) struct Named {
    pub patterns: Vec<String>,
    /// The entries that name nothing.
    pub unread: Vec<String>,
    /// Every entry is its own pattern, whatever lies on the disk: the line
    /// itself need not be kept beside them.
    pub plain: bool,
    /// One of them at least can only be a file or a folder.
    pub sure: bool,
    /// An entry may be a name, which only the disk can tell.
    pub looked: bool,
}

/// Whether an entry behind the first lets something out: "src, trừ src/gen".
/// The entries in front of it then say more than their writer means.
fn lets_out(list: &[Part]) -> bool {
    list.iter().skip(1).any(|p| CONDITION.at(&Cx::new(&tokens(&p.raw)), 0).is_some())
}

/// The files and folders a line names. `there` tells whether one of that name
/// lies where the owner works.
pub(in crate::rules) fn files(value: &str, there: &dyn Fn(&str) -> bool) -> Named {
    let looked = std::cell::Cell::new(false);
    let there = &|name: &str| {
        looked.set(true);
        there(name)
    };
    let mut out = Named { plain: true, ..Default::default() };
    let list = parts(value);
    if lets_out(&list) {
        return Named { unread: vec![value.trim().to_string()], ..Default::default() };
    }
    for p in list {
        match file(&p, there) {
            Some(l) => {
                out.plain &= l.len() == 1 && (l[0] == bare_end(&p.raw) || p.quoted == l);
                out.sure |= !p.quoted.is_empty() || absolute(&p.raw) || path_like(bare_end(&p.raw));
                out.patterns.extend(l.into_iter().filter(|x| !x.is_empty()));
            }
            None => out.unread.push(p.raw),
        }
    }
    let mut seen: Vec<String> = Vec::new();
    out.patterns.retain(|p| !seen.contains(p) && { seen.push(p.clone()); true });
    out.looked = looked.get();
    out.plain &= !out.looked && out.unread.is_empty();
    out
}

fn file(p: &Part, there: &dyn Fn(&str) -> bool) -> Option<Vec<String>> {
    if p.quoted.is_empty() {
        return written(bare_end(&p.raw), false, there);
    }
    // "src/** trừ `src/gen`": what is let out cannot be said by a pattern.
    if CONDITION.within(&Cx::new(&tokens(&p.raw)), 0) {
        return None;
    }
    let mut out = Vec::new();
    for q in &p.quoted {
        // In quotation marks any words are a name; "thư mục KeToan" in them
        // is most often still the folder KeToan.
        out.extend(patterns_of(q).unwrap_or_else(|| vec![q.clone()]));
        if q.contains(' ') && !absolute(q) {
            out.extend(written(q, false, there).unwrap_or_default());
        }
    }
    Some(out)
}

/// A path from a drive, the home folder or a variable on.
fn absolute(t: &str) -> bool {
    let b = t.as_bytes();
    b.len() > 2 && b[0].is_ascii_alphabetic() && b[1] == b':' && matches!(b[2], b'\\' | b'/') || t.starts_with("\\\\") || t.starts_with("~/") || t.starts_with("~\\") || t.starts_with('%') || t.to_ascii_lowercase().starts_with("$env:") || t.starts_with('/') && t.len() > 1
}

/// Ends where a path can end: at `*`, a stroke, or the ending of a file.
fn ends_as_path(t: &str) -> bool {
    t.ends_with(['*', '/', '\\']) || t.rsplit(['/', '\\', ' ']).next().is_some_and(|l| l.starts_with('.') && l.len() > 1 || l.rsplit_once('.').is_some_and(|(_, e)| EXTS.contains(&e.to_ascii_lowercase().as_str())))
}

static JOINT: LazyLock<regex::Regex> = LazyLock::new(|| regex::Regex::new(r"(?i)\s+(?:và|hoặc|hay|lẫn|and|or)\s+").expect("words"));

/// An entry with more joints than this is a list, and read once from left to right.
const MOST_JOINTS: usize = 12;

/// What pieces of an entry were read as. It is cut at every "và", and the same
/// pieces come up in every way to cut it: each read anew, the work would double
/// with every "và" (and a project's RULES.md is read before anybody approves it).
type Known<'t> = HashMap<(&'t str, bool), Option<Vec<String>>>;

/// "các thư mục Thu": it begins with a word for folders.
fn nouns(t: &str) -> bool {
    let toks = tokens(t);
    let cx = Cx::new(&toks);
    (0..toks.len()).take_while(|i| *i == 0 || BEFORE.at(&cx, i - 1).is_some()).any(|i| FOLDER.at(&cx, i).is_some())
}

/// "KeToan" of "các thư mục KeToan".
fn without_nouns(t: &str) -> String {
    let toks = tokens(t);
    let cx = Cx::new(&toks);
    let mut from = 0;
    while let Some(e) = BEFORE.at(&cx, from) {
        from = e;
    }
    t.split_whitespace().skip(from).collect::<Vec<_>>().join(" ")
}

/// "mọi thứ trong đó": the folder in front of it says it all.
fn is_therein(t: &str) -> bool {
    set!(THEREIN, "mọi thứ trong đó|mọi thứ ở trong|mọi thứ bên trong|mọi file trong đó|các file trong đó|tất cả file trong đó|tất cả trong đó|nội dung bên trong|nội dung trong đó|các thư mục con|mọi thư mục con|thư mục con|everything in it|everything inside|everything inside it|everything in there|anything in it|its contents|the contents|all its contents|all files in it|all files inside|its subfolders|subfolders|all subfolders");
    let toks = tokens(t);
    THEREIN.at(&Cx::new(&toks), 0) == Some(toks.len())
}

/// `t` can only begin a thing of its own.
fn opens(t: &str) -> bool {
    absolute(t) || t.starts_with(['.', '*', '~', '%']) || BEFORE.at(&Cx::new(&tokens(t)), 0).is_some()
}

/// An entry without quotation marks. `folder`: "thư mục" stood before the one
/// this is joined to.
fn written(t: &str, folder: bool, there: &dyn Fn(&str) -> bool) -> Option<Vec<String>> {
    apart(t, folder, there, &mut Known::new())
}

fn apart<'t>(t: &'t str, folder: bool, there: &dyn Fn(&str) -> bool, known: &mut Known<'t>) -> Option<Vec<String>> {
    let t = bare_end(t);
    if let Some(l) = known.get(&(t, folder)) {
        return l.clone();
    }
    // "D:\Thu và chi\**" is one folder, ".env và KeToan/**" are two things.
    let l = if !JOINT.is_match(t) || there(t) {
        whole(t, folder, there)
    } else if t.len() > 2_000 || JOINT.find_iter(t).nth(MOST_JOINTS).is_some() {
        long_list(t, folder, there)
    } else {
        cut(t, folder, there, known).unwrap_or_else(|| whole(t, folder, there))
    };
    known.insert((t, folder), l.clone());
    l
}

/// What the two things name that `t` is, cut at the first joint where both can be
/// read. `None`: at none.
fn cut<'t>(t: &'t str, folder: bool, there: &dyn Fn(&str) -> bool, known: &mut Known<'t>) -> Option<Option<Vec<String>>> {
    for m in JOINT.find_iter(t) {
        let (a, b) = (&t[..m.start()], &t[m.end()..]);
        let of_folder = folder || nouns(a);
        let closed = ends_as_path(a) || !absolute(a) && (!a.contains(' ') || of_folder || nouns(b));
        let opens = opens(b);
        if !(closed || opens) {
            continue;
        }
        // "thư mục KeToan và mọi thứ trong đó"
        if is_therein(b) {
            return Some(apart(a, folder, there, known));
        }
        let Some(mut l) = apart(a, folder, there, known) else { continue };
        if let Some(r) = apart(b, of_folder, there, known) {
            l.extend(r);
            // "thư mục Thu và chi" may as well be the name of one.
            if of_folder && !opens && !ends_as_path(a) && !ends_as_path(b) {
                l.push(without_nouns(t));
            }
            return Some(Some(l));
        }
    }
    None
}

/// "thư mục a và b và c …", longer than anybody has to try every way to cut it: one
/// name after the other, and none is left out unsaid.
fn long_list(t: &str, mut folder: bool, there: &dyn Fn(&str) -> bool) -> Option<Vec<String>> {
    let joints: Vec<(usize, usize)> = JOINT.find_iter(t).map(|m| (m.start(), m.end())).collect();
    let mut l: Vec<String> = Vec::new();
    let mut from = 0;
    let mut of_folder = folder || nouns(&t[..joints.first()?.0]);
    for (i, (end, next)) in joints.iter().copied().enumerate() {
        let to = joints.get(i + 1).map_or(t.len(), |j| j.0);
        let (a, b) = (&t[from..end], &t[next..to]);
        let opens = opens(b);
        // (What cannot end here goes on: "D:\Thu và chi\**".)
        if !(opens || ends_as_path(a) || !absolute(a) && (!a.contains(' ') || of_folder || nouns(b))) {
            continue;
        }
        if l.is_empty() || !is_therein(a) {
            l.extend(whole(bare_end(a), folder, there)?);
        }
        // The folder "Mua và bán" among them, when there is one.
        let both = without_nouns(&t[from..to]);
        if of_folder && !opens && !ends_as_path(a) && !ends_as_path(b) && there(&both) {
            l.push(both);
        }
        (from, folder) = (next, of_folder);
        of_folder |= nouns(b);
    }
    let last = &t[from..];
    if l.is_empty() || !is_therein(last) {
        l.extend(whole(bare_end(last), folder, there)?);
    }
    Some(l)
}

/// `t` as one thing, whatever joins its words.
fn whole(t: &str, folder: bool, there: &dyn Fn(&str) -> bool) -> Option<Vec<String>> {
    if t.is_empty() {
        return None;
    }
    let toks = tokens(t);
    let (outer, inside) = remark(t);
    // `*`, `**/*`, `*.*`, `./`: everything there is.
    if outer.contains(['*', '/', '\\']) && !outer.contains("..") && outer.chars().all(|c| "*./\\".contains(c)) {
        return Some(vec!["*".to_string()]);
    }
    if absolute(t) {
        let outer = if inside.is_some_and(|i| i.eq_ignore_ascii_case("x86")) { t } else { outer };
        // Words behind the path: "C:\KeToan trừ file tạm" is no folder.
        let odd = outer.contains(' ') && !ends_as_path(outer) && conditional(&Cx::new(&toks));
        return (!odd || there(outer)).then(|| vec![outer.to_string()]);
    }
    // "file Excel (*.xlsx, *.xls)": the remark says it exactly.
    if let Some(l) = inside.map(parts).filter(|l| !l.is_empty()) {
        let l: Option<Vec<String>> = l.iter().map(|p| Some(p.raw.as_str()).filter(|r| path_like(r)).and_then(as_pattern)).collect();
        if let Some(l) = l {
            return Some(l);
        }
    }
    if !outer.contains(' ') && path_like(outer) {
        return patterns_of(outer).or_else(|| Some(vec![outer.to_string()]));
    }
    let toks = tokens(outer);
    let cx = Cx::new(&toks);
    // "Tháng 12/**", "Doanh thu.xlsx": nothing but the name of one.
    if outer.contains(' ') && ends_as_path(outer) && !conditional(&cx) && BEFORE.at(&cx, 0).is_none() && kind_of(&one_spelling(outer)).is_none() {
        return Some(vec![outer.to_string()]);
    }
    if let Some((Cap::Texts(l), _)) = paths_at(&cx, 0).into_iter().find(|(_, e)| *e == toks.len()) {
        return Some(l.iter().flat_map(|p| names::exact(p)).collect());
    }
    name(outer, &toks, &cx, folder, there)
}

/// Words that are no path of their own, whatever they are the name of.
const NO_NAME: &[&str] = &[
    "code", "source", "mã", "ui", "ux", "ci", "cd", "logo", "font", "fonts", "text", "giá", "màu", "color", "colors", "it", "this", "that", "them", "things", "nó", "này", "đó", "gì", "production", "prod", "layout", "style", "design",
    "ci/cd", "ui/ux", "html/css", "css/js", "css/html", "html/css/js", "frontend/backend", "backend/frontend", "front-end/back-end", "try/catch", "and/or",
];

/// The name of a file or a folder with the nouns around it: "mọi file trong
/// KeToan", "thư mục Hợp đồng", "các file".
fn name(text: &str, toks: &[Tok], cx: &Cx, mut folder: bool, there: &dyn Fn(&str) -> bool) -> Option<Vec<String>> {
    set!(IN, "trong|bên trong|ở|vào|in|inside|under|within|mọi thứ trong|anything in|anything inside|anything under|everything in|everything inside|everything under");
    set!(ALL, "các|mọi|tất cả|tất cả các|bất kỳ|toàn bộ|all|any|every|everything|anything|mọi thứ|bất cứ thứ gì");
    set!(JOINTS, "khi|nếu|trừ|ngoại trừ|của|cho|mà|đang|đã|chưa|không|này|đó|nào|trên|từ|về|với|muốn|cần|gì|ngoài|bên ngoài|liên quan|là|when|if|unless|except|of|for|that|which|with|without|outside|on|from|related");
    let words: Vec<&str> = text.split_whitespace().collect();
    // A word with a sign of its own ("là:") is part of a sentence.
    if words.len() != toks.len() || toks.iter().any(|t| matches!(t, Tok::Lit(..))) {
        return there(text).then(|| vec![text.to_string()]);
    }
    let (mut i, mut end) = (0, words.len());
    let (mut file, mut all) = (false, false);
    while let Some(e) = ALL.at(cx, i).or_else(|| BEFORE.at(cx, i)) {
        all |= ALL.at(cx, i).is_some();
        // "mọi file trong KeToan": what follows is a folder.
        folder |= FOLDER.at(cx, i).is_some() || IN.at(cx, i) == Some(e);
        file |= (i..e).any(|k| FILE.at(cx, k) == Some(e));
        i = e;
    }
    while let Some(k) = (i..end).find(|k| AFTER.at(cx, *k) == Some(end)) {
        folder |= FOLDER.at(cx, k).is_some();
        file |= FILE.at(cx, k).is_some();
        end = k;
    }
    if i >= end {
        // "tất cả các file", "everything".
        return ((file || all) && !folder).then(|| vec!["*".to_string()]);
    }
    let name = words[i..end].join(" ");
    let low = one_spelling(&name);
    if end - i > 1 {
        // Several words are a name where "thư mục" says so, or when such a
        // thing is there.
        let odd = JOINTS.within(&Cx::with(&toks[i..end], cx.marked), 0) || end - i > 6;
        return (!odd && (folder || there(&name))).then(|| vec![name]);
    }
    if let Some(mut l) = kind_of(&low).filter(|_| !folder) {
        // `Cấm sửa: css` may also mean the folder.
        if !file && name.is_ascii() {
            l.push(name);
        }
        return Some(l);
    }
    let fits = name.is_ascii() && name.chars().any(char::is_alphanumeric) && !name.starts_with('-') && !name.contains("://") && !PRODUCTS.contains(&low.as_str());
    // "file config" says what kind of file, not which.
    let vague = !folder && (NO_NAME.contains(&low.as_str()) || file && !name.contains(['.', '-', '_', '/'])) || is_pair(&name) && !name.chars().any(char::is_lowercase);
    let points = matches!(low.as_str(), "đó" | "này" | "nó" | "gì" | "nào" | "it" | "this" | "that" | "them" | "there");
    let named = !points && if name.is_ascii() { fits && !vague || fits && file && there(&name) } else { folder || !vague && there(&name) };
    named.then(|| patterns_of(&name).unwrap_or_else(|| vec![name]))
}

// ---------------------------------------------------------------- commands

/// Commands of the shells and programs of Windows that a line may name beside
/// those a sentence can ([`PROGRAMS`]). Left out are the ones that are words of
/// every sentence too: `start`, `find`, `type`, `move`, `set`.
const SHELL: &[&str] = &[
    "echo", "printf", "ls", "dir", "cat", "cp", "mv", "mkdir", "md", "ln", "dd", "tar", "zip", "unzip", "7z", "7za", "gzip", "sed", "awk", "gawk", "grep", "egrep", "rg", "findstr", "xargs", "tee", "touch", "nohup", "eval", "export", "chattr", "mkfs", "fdisk", "parted", "mount", "umount",
    "sh", "zsh", "dash", "fish", "wscript", "cscript", "mshta", "rundll32", "regsvr32", "certutil", "bitsadmin", "wmic", "attrib", "cacls", "cipher", "setx", "subst", "assoc", "ftype", "logoff", "whoami", "hostname", "ipconfig", "ping", "tracert", "nslookup", "netstat", "tasklist",
    "systeminfo", "explorer", "notepad", "sfc", "dism", "chkdsk", "nc", "ncat", "telnet", "ftp", "sftp", "openssl", "gpg", "nginx", "httpd", "pm2", "forever", "launchctl", "osascript", "sqlcmd", "sqlplus", "mongodump", "mongorestore", "pg_dump", "pg_restore", "mysqldump", "redis-server",
    "javac", "mvnw", "gradlew", "ant", "sbt", "mix", "elixir", "stack", "cabal", "zig", "perl", "rscript", "julia", "gcc", "g++", "clang", "msbuild", "nuget", "vsce", "claude", "codex", "gemini", "qwen", "opencode", "aizen", "kiro-cli", "ollama", "bower", "gulp", "grunt", "rollup", "parcel", "esbuild",
    "tsx", "ts-node", "nodemon", "lerna", "rush", "changeset", "semantic-release", "husky", "lint-staged", "playwright", "cypress", "storybook", "expo", "eas", "react-native", "ng", "vue", "nuxt", "next", "astro", "remix", "svelte-kit", "ansible", "ansible-playbook", "pulumi", "packer", "vagrant", "minikube",
    "k9s", "istioctl", "oc", "doctl", "linode-cli", "serverless", "sls", "sam", "cdk", "amplify", "railway", "render", "surge", "twine", "hatch", "pdm", "rye", "tox", "nox", "black", "flake8", "pylint", "isort", "bandit", "gunicorn", "uvicorn", "celery", "alembic", "artisan", "symfony", "phpunit", "phpstan",
    "rake", "rspec", "rubocop", "cap", "ktlint", "detekt", "fastlane", "pod", "swiftlint", "hg", "svn", "p4", "jj", "gt", "glab", "tea", "act", "just", "task", "mage",
];

/// A cmdlet of PowerShell: `Clear-RecycleBin`, `Set-ExecutionPolicy`.
fn cmdlet(first: &str) -> bool {
    const VERBS: &[&str] = &[
        "add", "clear", "close", "compress", "connect", "convertto", "convertfrom", "copy", "disable", "disconnect", "dismount", "enable", "enter", "exit", "expand", "export", "format", "get", "import", "install", "invoke", "mount", "move", "new", "optimize", "out", "read", "register", "remove", "rename",
        "repair", "reset", "resize", "restart", "restore", "resume", "save", "send", "set", "start", "stop", "suspend", "test", "uninstall", "unregister", "update", "wait", "write",
    ];
    first.split_once('-').is_some_and(|(v, n)| VERBS.contains(&v) && n.len() > 2 && n.chars().all(|c| c.is_ascii_alphanumeric()))
}

/// Something with an option, a path or a script in it, also when nobody here
/// knows the program.
fn looks_run(t: &str) -> bool {
    let first = t.split_whitespace().next().unwrap_or("");
    // `./deploy.sh prod`
    let script = !is_pair(first) && first.len() > 1 && (first.contains(['/', '\\']) || ends_as_path(first)) && t.split_whitespace().count() <= 6;
    t.is_ascii() && (script || t.contains('*') || t.split_whitespace().skip(1).any(|w| w.starts_with(['-', '/']) || w.contains(['/', '\\', '='])))
}

/// Whether a line of text can be a command: for the sample an owner tries.
pub(in crate::rules) fn is_command(t: &str) -> bool {
    let t = t.trim();
    // (Letters of any kind may stand behind the program: `mv "Hợp đồng" x`.)
    let first = t.split_whitespace().next().unwrap_or("").to_ascii_lowercase();
    let first = first.trim_end_matches(".exe");
    known_program(t) || !t.contains(' ') && t.is_ascii() || looks_run(t) || t.contains(' ') && (PROGRAMS.contains(&first) || SHELL.contains(&first) || cmdlet(first))
}

/// `sed -i`: a command of the shell with an option can be nothing else.
pub(super) fn with_switch(t: &str) -> bool {
    let first = t.split_whitespace().next().unwrap_or("").to_ascii_lowercase();
    (SHELL.contains(&first.as_str()) || cmdlet(&first)) && t.split_whitespace().skip(1).any(|w| w.starts_with('-') && w.len() > 1)
}

/// `t` begins with a program. "make sure all tests pass" does not, `make
/// release` does.
fn runs_program(t: &str) -> bool {
    let toks = tokens(t);
    let first = t.split_whitespace().next().unwrap_or("").to_ascii_lowercase();
    let first = first.trim_end_matches(".exe");
    PROGRAMS.contains(&first) || cmdlet(first) || (known_program(t) || SHELL.contains(&first)) && (t.split_whitespace().count() <= 3 || looks_run(t) || plain_command(&Cx::new(&toks), 0).is_some())
}

// Words no command holds: "git push without asking" is a sentence.
set!(TALKED, "to|on|the|when|without|if|unless|for|with|from|before|after|because|until|only|directly|any|into|by|me|asking|khi|cho|neu|tru|vi|de|trong|ngoai|len|vao|truoc|truc tiep");

/// What may be a command of a program nobody here knows: "acme sync prod". It
/// is held as it stands, and the line says that PUNI is not sure of it.
pub(in crate::rules) fn perhaps(entry: &str) -> bool {
    let toks = tokens(entry);
    let cx = Cx::new(&toks);
    entry.is_ascii() && (2..=5).contains(&toks.len()) && toks.iter().all(|t| t.word().is_some()) && !TALKED.within(&cx, 1) && !CONDITION.within(&cx, 0) && NEG.at(&cx, 0).is_none() && entry.starts_with(|c: char| c.is_ascii_alphanumeric())
}

/// Several commands an entry names at once: "git push | npm publish",
/// "npm/yarn". `curl | sh` is one.
fn several(t: &str) -> Vec<&str> {
    static BETWEEN: LazyLock<regex::Regex> = LazyLock::new(|| regex::Regex::new(r"\s+[|+–-]\s+|\s*/\s*").expect("signs"));
    let whole = |p: &str| {
        let toks = tokens(p);
        plain_command(&Cx::new(&toks), 0).is_some_and(|(_, e)| e == toks.len())
    };
    let l: Vec<&str> = BETWEEN.split(t).map(str::trim).collect();
    if l.len() > 1 && l.iter().all(|p| whole(p)) { l } else { vec![t] }
}

/// What an entry of `Cấm lệnh` forbids: a command as it stands, or what its
/// words say ("xoá file", "git push lên main"). `line` is the owner's.
pub(in crate::rules) fn command(p: &Part, line: &str) -> Option<Vec<Item>> {
    let plain = |pattern: &str, instead: &str| Item::new(Check::Command { pattern: pattern_of(pattern.trim()), instead: instead.trim().to_string() }, line);
    let raw = p.raw.replace('→', "->");
    // `npm -> pnpm`
    if let Some((from, to)) = raw.split_once("->") {
        let from = Part { quoted: tokens(from).into_iter().filter_map(|t| if let Tok::Lit(t, _) = t { Some(t) } else { None }).collect(), raw: from.trim().to_string() };
        let to = to.trim().trim_matches(['`', '"', '“', '”', '\'']).trim_end_matches('.').trim();
        return command(&from, line)?.into_iter().map(|i| if let Check::Command { pattern, .. } = &i.check { Some(plain(pattern, to)) } else { None }).collect();
    }
    let said = |t: &str| -> Option<Vec<Item>> {
        ["never ", "never run "].iter().find_map(|v| {
            let l = sentence(&tokens(&format!("{v}{t}")), line, &Around::default());
            (l.reading == Reading::Enforced && l.items.iter().all(|i| i.check.is_action() && !i.check.is_said())).then_some(l.items)
        })
    };
    if !p.quoted.is_empty() {
        // "`git push` trừ khi tôi yêu cầu"
        if CONDITION.within(&Cx::new(&tokens(&p.raw)), 0) {
            return said(&p.raw);
        }
        return Some(p.quoted.iter().map(|q| plain(quoted_command(q).as_deref().unwrap_or(q), "")).collect());
    }
    let t = bare_end(&raw);
    let t = remark(t.strip_prefix("$ ").or_else(|| t.strip_prefix("> ")).unwrap_or(t)).0;
    let list = several(t);
    if list.len() > 1 {
        return Some(list.into_iter().map(|c| plain(c, "")).collect());
    }
    set!(EVERY, "tất cả|mọi lệnh|tất cả lệnh|tất cả các lệnh|mọi câu lệnh|everything|anything|all|all commands|any command|every command");
    let toks = tokens(t);
    let cx = Cx::new(&toks);
    if EVERY.at(&cx, 0) == Some(toks.len()) {
        return Some(vec![plain("*", "")]);
    }
    let talked = !t.is_ascii() || TALKED.within(&cx, 1);
    if runs_program(t) && !talked {
        return Some(vec![plain(t, "")]);
    }
    said(t).or_else(|| (!talked && (looks_run(t) || !t.contains(' ') && !NO_NAME.contains(&t.to_ascii_lowercase().as_str()))).then(|| vec![plain(t, "")]))
}

/// The commands a line names, each with the owner's `line`, and the entries
/// that name none.
pub(in crate::rules) fn commands_in(value: &str, line: &str) -> (Vec<Item>, Vec<String>) {
    let (mut out, mut unread) = (Vec::new(), Vec::new());
    let list = parts(value);
    if lets_out(&list) {
        return (out, vec![value.trim().to_string()]);
    }
    for p in list.into_iter().flat_map(joined) {
        match command(&p, line) {
            Some(l) => out.extend(l),
            None => unread.push(p.raw),
        }
    }
    (out, unread)
}

/// "git push và npm publish": two entries, when each can stand alone or the
/// first is a command whatever stands behind it.
fn joined(p: Part) -> Vec<Part> {
    static AND: LazyLock<regex::Regex> = LazyLock::new(|| regex::Regex::new(r"(?i)\s+(?:và|hoặc|hay|and|or)\s+").expect("words"));
    let l: Vec<Part> = AND.split(&p.raw).flat_map(parts).collect();
    let quotes = l.iter().map(|x| x.quoted.len()).sum::<usize>();
    let reads = |x: &Part| command(x, "").is_some();
    if l.len() > 1 && quotes == p.quoted.len() && (l.iter().all(reads) || runs_program(bare_end(&l[0].raw)) && reads(&l[0])) { l } else { vec![p] }
}

/// What an entry of `Hỏi trước` names: "git commit", "xoá tệp",
/// `C:\KeToan\**`, "thêm thư viện".
pub(in crate::rules) fn action(entry: &str, there: &dyn Fn(&str) -> bool) -> Option<Vec<Check>> {
    let toks = tokens(entry);
    let cx = Cx::new(&toks);
    let deed = |cx: &Cx| acts_at(cx, 0).into_iter().filter(|(_, e)| harmless(cx, *e)).find_map(|(c, _)| if let Cap::Checks(c) = c { Some(c) } else { None });
    // (An entry names one deed: "chuyển file vào KeToan/" is about its border.)
    let understood = deed(&Cx::carrying(&toks)).or_else(|| deed(&cx));
    // "sửa ghi chú.txt", "xoá Tháng 12/**": the deed, then a name of several words.
    let done_to = || {
        const DEEDS: [(&str, fn(String) -> Check); 4] = [("edit", Check::Edit), ("del", Check::Delete), ("create", Check::Create), ("read", Check::Read)];
        DEEDS.iter().find_map(|(verbs, does)| {
            let e = Set::new(group(verbs)).at(&cx, 0)?;
            let name = entry.split_whitespace().skip(e).collect::<Vec<_>>().join(" ");
            let p = parts(&name).into_iter().next().filter(|p| p.raw.contains(' '))?;
            Some(file(&p, there)?.into_iter().map(does).collect::<Vec<_>>())
        })
    };
    understood.filter(|c| c.iter().all(|c| !c.is_said())).or_else(done_to).or_else(|| {
        let p = parts(entry).into_iter().next()?;
        let command = || command(&p, "").filter(|l| l.iter().all(|i| matches!(i.check, Check::Command { .. })));
        let file = || file(&p, there).map(|l| l.into_iter().map(Check::Edit).collect::<Vec<_>>());
        if runs_program(bare_end(&p.raw)) {
            return command().map(|l| l.into_iter().map(|i| i.check).collect());
        }
        file().or_else(|| command().filter(|_| p.raw.contains(' ')).map(|l| l.into_iter().map(|i| i.check).collect()))
    })
}

/// What an entry of `Trước khi xong` runs; "" stands for the tests. A word
/// alone ("lint") is a program only when it is known as one: as a command it
/// would fail every time.
pub(in crate::rules) fn step(entry: &str) -> Option<String> {
    let toks = tokens(entry);
    let cx = Cx::new(&toks);
    static RUN: LazyLock<Set> = LazyLock::new(|| Set::new(group("runv")));
    let from = RUN.at(&cx, 0).unwrap_or(0);
    let found = checks_at(&cx, from).into_iter().find(|(_, e)| *e == toks.len()).and_then(|(c, _)| if let Cap::Texts(t) = c { t.into_iter().next() } else { None });
    let t = bare_end(entry);
    found.or_else(|| (t.is_ascii() && !TALKED.within(&cx, 1) && (runs_program(t) || looks_run(t))).then(|| t.to_string()))
}

/// "5 câu", "100 words": how long an answer may be.
pub(in crate::rules) fn limit(value: &str) -> Option<Check> {
    let toks = tokens(value);
    let cx = Cx::new(&toks);
    let (n, at) = number_at(&cx, 0).into_iter().find_map(|(c, e)| if let Cap::Number(n, false) = c { Some((n, e)) } else { None })?;
    let (unit, end) = unit_at(&cx, at).into_iter().find_map(|(c, e)| if let Cap::Unit(u) = c { Some((u, e)) } else { None })?;
    (n >= 1.0 && harmless(&cx, end)).then_some(Check::Max { n: n as usize, unit })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What a line names when only `real` lies on the disk, and how often the disk
    /// was asked.
    fn named(line: &str, real: &str) -> (Vec<String>, usize) {
        let asked = std::cell::Cell::new(0usize);
        let n = files(line, &|name: &str| {
            asked.set(asked.get() + 1);
            name == real
        });
        (n.patterns, asked.get())
    }

    /// "KeToan1 và KeToan2 …"
    fn row(n: usize) -> String {
        (1..=n).map(|i| format!("KeToan{i}")).collect::<Vec<_>>().join(" và ")
    }

    #[test]
    fn a_long_row_of_names_is_soon_read() {
        // The last word names nothing: every way to cut the row fails.
        for n in [4, 8, 12, 13, 40, 500] {
            let (found, asked) = named(&format!("thư mục {} và đó", row(n)), "");
            assert!(found.is_empty() && asked < 400 + 3 * n, "{n}: {asked} {found:?}");
        }
        // One that is meant so is held, whatever its length.
        for n in [3, 12, 13, 14, 40] {
            for line in [format!("thư mục {}", row(n)), format!("thư mục {} và mọi thứ trong đó", row(n))] {
                let found = named(&line, "").0;
                assert!((1..=n).all(|i| found.contains(&format!("KeToan{i}"))), "{line}: {found:?}");
                assert!(n < 14 || found.len() == n, "{line}: {found:?}");
            }
        }
    }

    #[test]
    fn a_name_with_an_and_in_it_is_found() {
        assert!(named("thư mục Mua và bán", "Mua và bán").0.contains(&"Mua và bán".to_string()));
        let line = format!("thư mục {} và Mua và bán và HoaDon", row(20));
        assert!(named(&line, "Mua và bán").0.contains(&"Mua và bán".to_string()));
        assert!(!named(&line, "").0.contains(&"Mua và bán".to_string()));
        // A path that goes on behind the word is one.
        let many = (1..=20).map(|i| format!(r"D:\Kho{i}\**")).collect::<Vec<_>>().join(" và ");
        let found = named(&format!(r"D:\Thu và chi\** và {many}"), "").0;
        assert!(found.len() == 21 && found[0] == r"D:\Thu và chi\**", "{found:?}");
        // Short rows are read as they always were.
        assert_eq!(named("thư mục KeToan và HoaDon và Kho", "").0, ["KeToan", "HoaDon", "Kho", "HoaDon và Kho", "KeToan và HoaDon và Kho"]);
        assert_eq!(named(".env và KeToan/**", "").0, [".env", "KeToan/**"]);
    }
}
