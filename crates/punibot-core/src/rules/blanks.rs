//! The net under the closed files (`closed.rs`): PUNI reads them itself and
//! takes what stands in them out of everything that is printed, so a script,
//! `docker compose config` or `env` shows none of it.
//!
//! It knows what is worth taking out: a key, a password, a line of a price
//! list. `NODE_ENV=production` or `PORT=3000` stand in a thousand other places,
//! and an output with holes there would only confuse. A value that could be any
//! word is taken out where its name stands beside it, and what a
//! `.env.example` says too is no secret.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::SystemTime;

use regex::Regex;

use super::checks::{ext_of, SOURCES};
use super::closed::{plain, tells_of_some, Closed};
use super::Rule;
use crate::tools::redact;
use crate::workspaces::path_is_within;

/// The largest closed file that is read, and all of them together.
const MOST_BYTES: u64 = 4_000_000;
const MOST_TEXT: usize = 16_000_000;

// ------------------------------------------------------------ what is worth it

/// Texts of one closed file that are looked for in what others print.
#[derive(Debug, Default)]
struct Telling {
    /// Wherever they stand: keys, passwords.
    values: Vec<Arc<str>>,
    /// Whole lines of a text or a table.
    lines: Vec<Arc<str>>,
    /// Values that could be any word: only beside their name.
    named: Vec<(Arc<str>, Arc<str>)>,
}

/// Values that say nothing about where they come from.
const COMMON: &[&str] = &[
    "production", "development", "staging", "localhost", "127.0.0.1", "0.0.0.0", "true", "false", "null", "none", "undefined", "enabled", "disabled", "default", "example", "password", "passwd", "changeme", "change-me", "secret", "secrets", "admin", "administrator", "host.docker.internal",
    "username", "postgres", "postgresql", "mysql", "mariadb", "mongodb", "redis", "sqlite", "database", "memory", "debug", "information", "warning", "verbose", "utf-8", "utf8mb4", "test", "testing", "sandbox", "your-key-here", "your_key_here", "root", "guest", "token", "local",
];

fn is_common(v: &str) -> bool {
    COMMON.contains(&v.to_lowercase().as_str())
}

/// Whether a name says that its value is a secret: `Some(true)` when it is one
/// by its last word (`DB_PASSWORD`, `apiKey`), `Some(false)` when it only
/// smells of one (`CACHE_KEY`, `AUTH_PROVIDER`).
fn secret_name(name: &str) -> Option<bool> {
    const SURE: &[&str] = &["password", "passwd", "pass", "pwd", "pw", "passphrase", "secret", "token", "apikey", "authtoken", "matkhau", "khau", "mnemonic"];
    const OTHERS: &[&str] = &["key", "keys", "secrets", "credential", "credentials", "auth", "salt", "cookie", "signature", "dsn", "webhook", "jwt", "otp", "pin", "seed", "khoa"];
    const OF_KEYS: &[&str] = &["api", "secret", "private", "access", "auth", "encryption", "signing", "master", "license", "licence", "service", "jwt", "app", "client", "admin", "session"];
    let mut words = vec![String::new()];
    let mut low = false;
    for c in name.chars() {
        if !c.is_alphanumeric() || low && c.is_uppercase() {
            words.push(String::new());
        }
        if c.is_alphanumeric() {
            words.last_mut().expect("one").extend(c.to_lowercase());
        }
        low = c.is_lowercase();
    }
    words.retain(|w| !w.is_empty() && !w.bytes().all(|b| b.is_ascii_digit()));
    let last = words.last().map_or("", String::as_str);
    let of_key = last == "key" && words.len() > 1 && OF_KEYS.contains(&words[words.len() - 2].as_str());
    let smells = words.iter().any(|w| SURE.contains(&w.as_str()) || OTHERS.contains(&w.as_str()));
    (SURE.contains(&last) || of_key).then_some(true).or(smells.then_some(false))
}

/// No word anybody would write: `a8f3k2m9`, a hash. `node18-alpine`,
/// `us-east-1` and `shop2026` are made of words and numbers.
fn looks_random(v: &str) -> bool {
    static WORD_AND_NUMBER: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^(?:[A-Za-z]+\d{0,4}|\d+[A-Za-z]{0,3}|v?\d+)$").expect("words"));
    v.split(|c: char| !c.is_alphanumeric()).any(|t| t.len() >= 8 && t.chars().any(|c| c.is_ascii_digit()) && t.chars().any(char::is_alphabetic) && !WORD_AND_NUMBER.is_match(t))
}

#[derive(Debug, PartialEq)]
enum Worth {
    Everywhere,
    /// Only where its name stands, too.
    Beside,
    Nothing,
}

fn worth(name: &str, v: &str) -> Worth {
    static LOGIN: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"://[^\s:/@]*:([^\s/@]+)@").expect("login"));
    // 10:30, 1.2.3, 2026-01-05, 20260105, localhost:3000
    static FIGURES: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^(?:[\d.,:/%\s-]*[.,:/%\s-][\d.,:/%\s-]*|(?:19|20)\d\d(?:0[1-9]|1[0-2])[0-3]\d|[A-Za-z][\w.-]*:\d{1,5})$").expect("figures"));
    let n = v.chars().count();
    if n < 4 || is_common(v) {
        return Worth::Nothing;
    }
    if let Some((_, rest)) = v.split_once("://") {
        let known = |p: &str| is_common(p) || p.starts_with(['$', '{', '<']);
        // (Eight characters at least, as everything that is looked for everywhere.)
        if n >= 8 && (LOGIN.captures(v).is_some_and(|c| !known(&c[1])) || !redact::secrets(v).is_empty() || v.split(['?', '&', '/']).any(looks_random)) {
            return Worth::Everywhere;
        }
        let host = rest.split(['/', '?', '#']).next().unwrap_or("").rsplit('@').next().unwrap_or("").split(':').next().unwrap_or("");
        return if is_common(host) || !host.contains('.') { Worth::Nothing } else { Worth::Beside };
    }
    let secret = secret_name(name);
    if v.bytes().all(|b| b.is_ascii_digit()) && !FIGURES.is_match(v) {
        // A tax code or an account, and no size like 10485760.
        let round = v.parse::<u128>().is_ok_and(|x| x % 1000 == 0 || x % 1024 == 0);
        return if n >= 8 && (secret.is_some() || n >= 9 && !round) { Worth::Everywhere } else if n >= 8 || secret.is_some() { Worth::Beside } else { Worth::Nothing };
    }
    if FIGURES.is_match(v) {
        return if secret == Some(true) { Worth::Beside } else { Worth::Nothing };
    }
    if n >= 8 && (!v.contains(char::is_whitespace) && looks_random(v) || !redact::secrets(&format!("{name}={v}")).is_empty()) {
        return Worth::Everywhere;
    }
    let odd = v.chars().any(|c| !c.is_alphanumeric() && !matches!(c, '-' | '_' | '.' | ' ' | '/' | ',' | ':'));
    match secret {
        Some(true) if n >= 8 => Worth::Everywhere,
        Some(false) if n >= 8 && odd => Worth::Everywhere,
        Some(_) => Worth::Beside,
        None if n >= 8 => Worth::Beside,
        None => Worth::Nothing,
    }
}

/// `NAME=value`, `export NAME="value"`, `"name": "value",`.
fn pair(line: &str) -> Option<(&str, &str)> {
    let t = line.trim().trim_start_matches(['#', ';']).trim_start();
    let t = ["export ", "set ", "setx ", "$env:"].iter().find_map(|p| t.strip_prefix(p)).unwrap_or(t);
    let name_like = |n: &str| !n.is_empty() && n.len() < 160 && !n.contains(char::is_whitespace);
    let (name, value) = match t.split_once('=').map(|(n, v)| (n.trim_end(), v)).filter(|(n, _)| name_like(n)) {
        Some(p) => p,
        None => t.split_once(':').filter(|(n, v)| name_like(n.trim()) && !v.starts_with("//") && (v.starts_with(char::is_whitespace) || v.starts_with(['"', '\'']) || v.starts_with(|c: char| c.is_alphanumeric())))?,
    };
    let v = value.trim().trim_end_matches([',', ';']).trim_end();
    let v = match v.chars().next() {
        Some(q @ ('"' | '\'')) => v[1..].split(q).next().unwrap_or(""),
        // `KEY=abc # a comment`
        _ => v.split(" #").next().unwrap_or(v).trim_end(),
    };
    Some((name.trim().trim_matches(['"', '\'']), v))
}

/// The part of a name that stands beside its value wherever it is printed:
/// `//registry.npmjs.org/:_authToken` → `_authToken`.
fn label(name: &str) -> &str {
    name.rsplit(|c: char| !is_label(c)).next().unwrap_or(name)
}

fn is_label(c: char) -> bool {
    c.is_alphanumeric() || matches!(c, '_' | '-' | '.')
}

/// Lines that stand in many files of this kind.
fn boilerplate(t: &str) -> bool {
    const STARTS: &[&str] = &[
        "import ", "from ", "use ", "using ", "#include", "package ", "export ", "return ", "require", "public ", "private ", "protected ", "static ", "//", "/*", "*", "#", "<!--", "@", "-----", "|--", "|:-", "```", "<?xml", "<!doctype", "cộng hòa xã hội", "cộng hoà xã hội", "độc lập - tự do",
        "độc lập – tự do",
    ];
    let low = t.to_lowercase();
    STARTS.iter().any(|s| low.starts_with(s))
}

/// Whether a line of a closed text or table is worth looking for.
fn line_tells(t: &str, code: bool) -> bool {
    let n = t.chars().count();
    let letters = t.chars().filter(|c| c.is_alphabetic()).count();
    let digits = t.chars().filter(char::is_ascii_digit).count();
    if n < 8 || letters + digits < 6 || boilerplate(t) {
        return false;
    }
    let words = t.split_whitespace().count();
    if code {
        return n >= 28 && words >= 4;
    }
    let value = pair(t).filter(|(k, _)| k.chars().all(is_label)).map(|(_, v)| v);
    match value {
        // `"version": "1.0.0"`, `"private": true` are in every package.json.
        Some(v) => {
            let figures = v.chars().filter(char::is_ascii_digit).count();
            v.chars().count() >= 8 && !is_common(v) && !v.contains("://") && (figures >= 5 || v.split_whitespace().count() >= 2 || looks_random(v)) || figures >= 6
        }
        None => digits >= 4 && letters >= 3 || digits >= 8 || words >= 2 && n >= 10 || n >= 24 && t.chars().any(char::is_uppercase) && t.chars().any(char::is_lowercase),
    }
}

/// What to look for of a closed file.
fn telling(path: &Path, text: &str) -> Telling {
    let name = path.file_name().map(|n| n.to_string_lossy().to_lowercase()).unwrap_or_default();
    let ext = ext_of(&name);
    // Closed to save room, not because of what is in them.
    let noise = name.ends_with(".lock") || name.ends_with(".map") || name.contains(".min.") || matches!(name.as_str(), "package-lock.json" | "pnpm-lock.yaml" | "npm-shrinkwrap.json");
    let settings = noise || name.starts_with(".env") || name.ends_with(".env") || matches!(ext.as_str(), "ini" | "cfg" | "conf" | "properties" | "toml" | "log" | "tfvars") || matches!(name.as_str(), ".npmrc" | ".pypirc");
    let code = SOURCES.contains(&ext.as_str()) && !matches!(ext.as_str(), "sql" | "html" | "css");
    let mut known: HashSet<&str> = HashSet::new();
    let mut out = Telling::default();
    let long = |t: &str| t.chars().count() >= 8;
    for (a, b, _) in redact::secrets(text) {
        // A key in JSON holds its line ends as `\n`.
        out.values.extend(text[a..b].split('\n').flat_map(|l| l.split("\\n")).map(str::trim).filter(|l| long(l) && !l.starts_with("-----")).map(Arc::from));
    }
    for line in text.lines().take(200_000) {
        let t = line.trim().trim_end_matches(',');
        if t.is_empty() || !known.insert(t) {
            continue;
        }
        if let Some((name, v)) = pair(t).filter(|_| !noise) {
            match worth(name, v) {
                Worth::Everywhere => {
                    out.values.push(v.into());
                    // The password of an address stands alone elsewhere.
                    let login = v.split_once("://").and_then(|(_, r)| r.split_once('@')).and_then(|(l, _)| l.split_once(':'));
                    out.values.extend(login.map(|(_, p)| p).filter(|p| long(p) && !is_common(p)).map(Arc::from));
                }
                Worth::Beside if out.named.len() < 2_000 && !label(name).is_empty() => out.named.push((label(name).into(), v.into())),
                _ => {}
            }
        }
        if !settings && line_tells(t, code) {
            out.lines.push(t.into());
        }
    }
    out
}

/// What the example beside a closed file says is known to everybody.
fn examples(path: &Path, closed: &Closed) -> Vec<PathBuf> {
    let Some((dir, name)) = path.parent().zip(path.file_name().map(|n| n.to_string_lossy().into_owned())) else { return Vec::new() };
    let mut names: Vec<String> = ["example", "sample", "template", "tmpl", "dist", "defaults"].iter().map(|e| format!("{name}.{e}")).collect();
    if name.to_lowercase().contains(".env") {
        names.extend([".env.example", ".env.sample", ".env.template", ".env.dist", "example.env", "sample.env", "env.example"].map(String::from));
    }
    names.into_iter().map(|n| dir.join(n)).filter(|p| p.is_file() && !closed.holds(p)).collect()
}

// ------------------------------------------------------------------ the net

/// Everything that is looked for, ready for looking.
#[derive(Default)]
struct Net {
    /// Sorted; each with the number of its file.
    texts: Vec<(Arc<str>, u32)>,
    /// How they begin: eight bytes tell almost every place at once.
    heads: HashSet<[u8; 8]>,
    named: HashMap<Arc<str>, Vec<(Arc<str>, u32)>>,
    labels: Vec<String>,
    /// See [`Self::may_hold`]; `None`: there is little to look through.
    inside: std::sync::OnceLock<Option<Vec<u64>>>,
}

/// From so many bytes on a piece of a text gives it away.
const PIECE: usize = 8;

/// Whether `piece` of `text` gives it away. Of a key a part is enough, of a line
/// of words it is not: "khách hàng" stands beside dots in every text.
fn tells(text: &str, piece: &str) -> bool {
    let n = piece.trim().chars().count();
    !text.trim().contains(' ') || n >= 24 && (piece.contains(|c: char| c.is_ascii_digit()) || piece.len() * 2 >= text.len())
}

/// The first eight bytes. (Filled up with zeros where there are fewer: whatever a
/// closed file holds, reading it must never end the program.)
fn head(b: &[u8]) -> [u8; 8] {
    b.first_chunk().copied().unwrap_or_else(|| std::array::from_fn(|i| b.get(i).copied().unwrap_or(0)))
}

/// How many bytes two texts begin with together, whole characters.
fn shared(a: &str, b: &str) -> usize {
    let n = a.bytes().zip(b.bytes()).take_while(|(x, y)| x == y).count();
    (0..=n).rev().find(|i| b.is_char_boundary(*i)).unwrap_or(0)
}

impl Net {
    /// The longest text that `rest` begins with.
    fn at(&self, rest: &str) -> Option<&(Arc<str>, u32)> {
        let mut upto = rest;
        loop {
            // The last one that is not behind `upto` in the order: every text
            // `rest` begins with stands there or further up.
            let i = self.texts.partition_point(|(t, _)| &**t <= upto).checked_sub(1)?;
            if rest.starts_with(&*self.texts[i].0) {
                return self.texts.get(i);
            }
            let n = shared(&self.texts[i].0, rest);
            if n < 8 {
                return None;
            }
            upto = &rest[..n];
        }
    }

    fn gap(&self, file: u32) -> String {
        format!("(left out: {})", self.labels[file as usize])
    }

    /// `text` without the pieces of them that are left where a line was cut
    /// ("…"): most of a long key is as good as all of it.
    fn pieces(&self, text: &str) -> Option<String> {
        if !text.contains('…') || self.texts.is_empty() {
            return None;
        }
        let mut found = false;
        let mut lines: Vec<String> = Vec::new();
        for line in text.split('\n') {
            let parts: Vec<&str> = line.split('…').collect();
            let last = parts.len() - 1;
            let mut out: Vec<String> = Vec::new();
            for (i, p) in parts.iter().enumerate() {
                let mut p = p.to_string();
                // It begins with the end of one, or lies inside of one.
                if let Some((n, file)) = Some(&p).filter(|_| i > 0).and_then(|p| self.goes_on(p)) {
                    p.replace_range(..n, &self.gap(file));
                    found = true;
                }
                // It ends with the beginning of one.
                if let Some((from, file)) = Some(&p).filter(|_| i < last).and_then(|p| self.begins(p)) {
                    p.replace_range(from.., &self.gap(file));
                    found = true;
                }
                out.push(p);
            }
            lines.push(out.join("…"));
        }
        found.then(|| lines.join("\n"))
    }

    /// Whether eight bytes like these stand anywhere in the texts, two bits for
    /// each: a wide table has a thousand cut lines, and each would have
    /// megabytes gone through.
    fn may_hold(&self, eight: [u8; 8]) -> bool {
        const BITS: u32 = 25;
        let places = |b: [u8; 8]| [0x9E37_79B9_7F4A_7C15u64, 0xC2B2_AE3D_27D4_EB4F].map(|k| (u64::from_le_bytes(b).wrapping_mul(k) >> (64 - BITS)) as usize);
        let seen = self.inside.get_or_init(|| {
            if self.texts.iter().map(|(t, _)| t.len()).sum::<usize>() < 64 * 1024 {
                return None;
            }
            let mut bits = vec![0u64; 1 << (BITS - 6)];
            for w in self.texts.iter().flat_map(|(t, _)| t.as_bytes().windows(8)) {
                for p in places(head(w)) {
                    bits[p >> 6] |= 1 << (p & 63);
                }
            }
            Some(bits)
        });
        seen.as_ref().is_none_or(|bits| places(eight).iter().all(|p| bits[p >> 6] & (1 << (p & 63)) != 0))
    }

    /// How much of the beginning of `p` belongs to a text that began before it.
    fn goes_on(&self, p: &str) -> Option<(usize, u32)> {
        if p.len() < PIECE || !self.may_hold(head(p.as_bytes())) {
            return None;
        }
        let head = &p[..p.char_indices().nth(PIECE).map_or(p.len(), |(i, _)| i)];
        self.texts.iter().find_map(|(t, file)| {
            t.match_indices(head).filter(|(at, _)| *at > 0).find_map(|(at, _)| {
                let rest = &t[at..];
                let n = if p.starts_with(rest) { rest.len() } else { Some(p.len()).filter(|_| rest.starts_with(p))? };
                tells(t, &p[..n]).then_some((n, *file))
            })
        })
    }

    /// Where at the end of `p` a text begins that is longer than what is left.
    fn begins(&self, p: &str) -> Option<(usize, u32)> {
        p.char_indices().map(|(i, _)| i).take_while(|i| p.len() - i >= PIECE).find_map(|i| {
            let rest = &p[i..];
            let k = self.texts.partition_point(|(t, _)| &**t < rest);
            self.texts.get(k).filter(|(t, _)| t.len() > rest.len() && t.starts_with(rest) && tells(t, rest)).map(|(_, file)| (i, *file))
        })
    }

    /// The text without them; `None` when none stands in it. `names`: also the
    /// values that count only beside their name.
    fn screen(&self, text: &str, names: bool) -> Option<String> {
        let b = text.as_bytes();
        let mut out = String::new();
        let (mut at, mut from) = (0, 0);
        while at + 8 <= b.len() && !self.texts.is_empty() {
            if text.is_char_boundary(at) && self.heads.contains(&head(&b[at..])) {
                if let Some((t, file)) = self.at(&text[at..]) {
                    out.push_str(&text[from..at]);
                    out.push_str(&self.gap(*file));
                    at += t.len();
                    from = at;
                    continue;
                }
            }
            at += 1;
        }
        let mut found = from > 0;
        out.push_str(&text[from..]);
        if let Some(less) = self.pieces(&out) {
            (out, found) = (less, true);
        }
        if names && !self.named.is_empty() {
            let lines: Vec<String> = out.split('\n').map(|l| self.beside(l).inspect(|_| found = true).unwrap_or_else(|| l.to_string())).collect();
            out = lines.join("\n");
        }
        found.then_some(out)
    }

    /// A line whose values stand right behind their names: `DB_HOST=db.internal`,
    /// `DB_HOST: "db.internal"`.
    fn beside(&self, line: &str) -> Option<String> {
        let word = |c: Option<char>| c.is_some_and(|c| c.is_alphanumeric() || c == '_');
        let mut out = String::new();
        // `from`: what has been taken over, `at`: where the next name is looked for.
        let (mut from, mut at) = (0, 0);
        while let Some(start) = line[at..].find(is_label).map(|i| at + i) {
            let end = start + line[start..].find(|c| !is_label(c)).unwrap_or(line.len() - start);
            at = end;
            let Some(values) = self.named.get(&line[start..end]) else { continue };
            // Between the two stand only marks: `=`, `": "`, ` | `.
            let gap = line[end..].find(char::is_alphanumeric).unwrap_or(line.len() - end).min(40);
            let hit = values.iter().find_map(|(v, file)| {
                let k = (end..=end + gap).filter(|k| line.is_char_boundary(*k)).find(|k| line[*k..].starts_with(&**v) && !word(line[..*k].chars().next_back()) && !word(line[k + v.len()..].chars().next()))?;
                Some((k, k + v.len(), *file))
            });
            if let Some((k, behind, file)) = hit {
                out.push_str(&line[from..k]);
                out.push_str(&self.gap(file));
                (from, at) = (behind, behind);
            }
        }
        (from > 0).then(|| out + &line[from..])
    }

    /// Where the last line may be the beginning of a text whose end has not
    /// been printed yet.
    fn begun(&self, text: &str) -> Option<usize> {
        let line = text.rfind('\n').map_or(0, |i| i + 1);
        let many = text[line..].chars().count().saturating_sub(4_000);
        text[line..].char_indices().map(|(i, _)| line + i).skip(many).take_while(|i| text.len() - i >= 4).find(|i| {
            let rest = &text[*i..];
            let k = self.texts.partition_point(|(t, _)| &**t < rest);
            self.texts.get(k).is_some_and(|(t, _)| t.len() > rest.len() && t.starts_with(rest))
        })
    }
}

type Stamp = (PathBuf, u64, Option<SystemTime>);

fn stamp(p: &Path) -> Option<Stamp> {
    let m = std::fs::metadata(p).ok().filter(|m| m.is_file() && m.len() > 0 && m.len() <= MOST_BYTES)?;
    Some((p.to_path_buf(), m.len(), m.modified().ok()))
}

fn text_of(p: &Path) -> Option<String> {
    std::fs::read(p).ok().and_then(|b| crate::tools::text_file::decode(&b).ok()).map(|(t, _)| t)
}

impl Closed {
    /// The net for what is printed in these folders.
    fn net(&self, folders: &[&Path]) -> Option<Arc<Net>> {
        /// What was found in a file, as long as it is the same.
        static READ: LazyLock<Mutex<HashMap<PathBuf, (Stamp, Arc<Telling>)>>> = LazyLock::new(Default::default);
        type Made = (Vec<Stamp>, Vec<Stamp>, String, Arc<Net>);
        static NETS: LazyLock<Mutex<Vec<Made>>> = LazyLock::new(Default::default);
        let mut stamps: Vec<Stamp> = Vec::new();
        for (i, f) in folders.iter().enumerate() {
            if !folders[..i].iter().any(|g| path_is_within(g, f)) {
                stamps.extend(self.told_in(f).iter().filter_map(|p| stamp(p)));
            }
        }
        stamps.sort();
        stamps.dedup();
        if stamps.is_empty() {
            return None;
        }
        let shown: Vec<Stamp> = stamps.iter().flat_map(|s| examples(&s.0, self)).collect::<HashSet<_>>().iter().filter_map(|p| stamp(p)).collect::<std::collections::BTreeSet<_>>().into_iter().collect();
        let root = folders.first().map_or_else(String::new, |f| plain(f));
        if let Some((.., n)) = NETS.lock().unwrap_or_else(|p| p.into_inner()).iter().find(|(s, e, r, _)| *s == stamps && *e == shown && *r == root) {
            return Some(n.clone());
        }
        let mut public: HashSet<String> = HashSet::new();
        for t in shown.iter().filter_map(|s| text_of(&s.0)) {
            public.extend(t.lines().flat_map(|l| [Some(l.trim().trim_end_matches(',')), pair(l).map(|(_, v)| v)]).flatten().map(str::to_string));
        }
        let mut net = Net::default();
        let mut room = MOST_TEXT;
        // Prose that stands in many of them is a form, not a secret.
        let mut prose: HashMap<Arc<str>, u32> = HashMap::new();
        let mut all: Vec<Arc<Telling>> = Vec::new();
        for s in &stamps {
            let known = READ.lock().unwrap_or_else(|p| p.into_inner()).get(&s.0).filter(|(t, _)| t == s).map(|(_, t)| t.clone());
            let found = match known {
                Some(t) => t,
                None if s.1 as usize > room => continue,
                None => {
                    room -= s.1 as usize;
                    let t = Arc::new(text_of(&s.0).map(|t| telling(&s.0, &t)).unwrap_or_default());
                    let mut read = READ.lock().unwrap_or_else(|p| p.into_inner());
                    if read.len() > 1_000 {
                        read.clear();
                    }
                    read.insert(s.0.clone(), (s.clone(), t.clone()));
                    t
                }
            };
            let clean = PathBuf::from(crate::workspaces::clean_win_path(&s.0));
            let below = folders.iter().find_map(|f| clean.strip_prefix(crate::workspaces::clean_win_path(f)).ok().map(|r| r.to_string_lossy().replace('\\', "/")));
            net.labels.push(below.unwrap_or_else(|| clean.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default()));
            found.lines.iter().filter(|l| !l.bytes().any(|b| b.is_ascii_digit())).for_each(|l| *prose.entry(l.clone()).or_default() += 1);
            all.push(found);
        }
        for (file, found) in all.iter().enumerate() {
            let file = file as u32;
            net.texts.extend(found.values.iter().filter(|t| !public.contains(&***t)).map(|t| (t.clone(), file)));
            net.texts.extend(found.lines.iter().filter(|t| !public.contains(&***t) && prose.get(*t).is_none_or(|n| *n < 3)).map(|t| (t.clone(), file)));
            for (n, v) in found.named.iter().filter(|(_, v)| !public.contains(&**v)) {
                net.named.entry(n.clone()).or_default().push((v.clone(), file));
            }
        }
        net.texts.sort();
        net.texts.dedup_by(|a, b| a.0 == b.0);
        net.heads = net.texts.iter().map(|(t, _)| head(t.as_bytes())).collect();
        let net = Arc::new(net);
        let mut nets = NETS.lock().unwrap_or_else(|p| p.into_inner());
        if nets.len() > 5 {
            nets.remove(0);
        }
        nets.push((stamps, shown, root, net.clone()));
        Some(net)
    }

    /// `text` without what stands in closed files; `None` when nothing of it
    /// does. `folders`: the project, and where else it was printed.
    pub fn screen(&self, text: &str, folders: &[&Path]) -> Option<String> {
        self.without(text, folders, true)
    }

    fn without(&self, text: &str, folders: &[&Path], names: bool) -> Option<String> {
        if text.len() < 4 {
            return None;
        }
        let out = self.net(folders)?.screen(text, names)?;
        let ask = self.may_be_asked(folders).map(|t| format!("\n{t}")).unwrap_or_default();
        Some(format!("{}\n(What comes from files the owner's rules keep closed is left out.){ask}", out.trim_end()))
    }

    /// The text of a file PUNI itself puts in front of the model (AGENTS.md, a
    /// rule for some files): `None` when the file is closed, else without what
    /// is a secret wherever it stands.
    pub fn told(&self, file: &Path, text: String, project: &Path) -> Option<String> {
        if self.holds(file) {
            return None;
        }
        Some(self.net(&[project]).and_then(|n| n.screen(&text, false)).unwrap_or(text))
    }

    /// [`Self::screen`] for a program that still runs: also where a closed text
    /// may have begun whose end comes later. The text to show, and what to keep
    /// back until then.
    pub fn screen_running(&self, text: &str, folders: &[&Path]) -> (String, String) {
        let Some(net) = self.net(folders) else { return (text.to_string(), String::new()) };
        let cut = net.begun(text).unwrap_or(text.len());
        let (shown, held) = text.split_at(cut);
        (self.screen(shown, folders).unwrap_or_else(|| shown.to_string()), held.to_string())
    }

    /// [`Self::screen`] on a thread of its own: closed files may have to be
    /// read first. `files`: the text is a file that may be read; only what is a
    /// secret wherever it stands is taken out of it.
    pub async fn screened(self: &Arc<Self>, text: String, folders: Vec<PathBuf>, files: bool) -> String {
        if text.is_empty() {
            return text;
        }
        let me = self.clone();
        let done = tokio::task::spawn_blocking(move || {
            let list: Vec<&Path> = folders.iter().map(PathBuf::as_path).collect();
            if let Some(out) = me.without(&text, &list, !files) {
                return out;
            }
            // (A search has passed files over: it says how many.)
            match tells_of_some(&text).then(|| me.may_be_asked(&list)).flatten() {
                Some(ask) => format!("{text}\n{ask}"),
                None => text,
            }
        });
        // (Were it to fail, nothing is shown rather than too much.)
        done.await.unwrap_or_else(|_| "(The output could not be held against the owner's rules, so it is not shown.)".into())
    }
}

/// So much of a line is looked for in an answer that may have cut it.
const QUOTED: usize = 120;

impl Closed {
    /// What stands in the closed ones of the files a call is about to change:
    /// its answer must not quote them (`write_file` tells what it replaced,
    /// `edit_file` what comes closest). `None`: none of them is closed.
    pub(crate) fn quotable(&self, files: &[PathBuf]) -> Option<Vec<String>> {
        let own: Vec<&PathBuf> = files.iter().filter(|f| self.reaches(f)).collect();
        if own.is_empty() {
            return None;
        }
        let mut lines: Vec<String> = own.into_iter().filter_map(|f| text_of(f)).flat_map(|t| t.lines().map(|l| l.trim().chars().take(QUOTED).collect::<String>()).filter(|l| l.len() >= 4).collect::<Vec<_>>()).collect();
        lines.sort_by_key(|l| std::cmp::Reverse(l.len()));
        lines.dedup();
        Some(lines)
    }
}

/// An answer about a closed file without a line of it ([`Closed::quotable`]).
pub(crate) fn unquoted(answer: &str, lines: &[String]) -> String {
    // `12| text`, `> 12| text`
    static ROW: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?m)^(\s*[>+-]?\s*\d+\s*\|).*$").expect("row"));
    let rows = ROW.replace_all(answer, "$1 (left out)");
    let heads: HashSet<&[u8]> = lines.iter().map(|l| &l.as_bytes()[..4]).collect();
    let mut out = String::new();
    let mut rest = &*rows;
    while let Some(c) = rest.chars().next() {
        let known = rest.len() >= 4 && heads.contains(&rest.as_bytes()[..4]);
        // (The longest come first.)
        let Some(l) = lines.iter().filter(|_| known).find(|l| rest.starts_with(l.as_str())) else {
            out.push(c);
            rest = &rest[c.len_utf8()..];
            continue;
        };
        out.push_str("(left out)");
        rest = &rest[l.len()..];
        // A long line may be cut there: it goes to its end.
        if l.chars().count() >= QUOTED {
            rest = &rest[rest.find(['\n', '`']).unwrap_or(rest.len())..];
        }
    }
    if out == answer { out } else { format!("{}\n(The owner's rules keep this file closed, so nothing of it is shown.)", out.trim_end()) }
}

/// Tools whose results are texts of others: they go through the net. `Some`:
/// whether what they show are files of the project, which may be read.
pub(crate) fn prints(name: &str) -> Option<bool> {
    match name {
        // A program may have written there what it read in a closed file.
        // (An edit answers with the lines around it.)
        "read_file" | "grep" | "search_content" | "code_search" | "write_file" | "edit_file" | "apply_patch" => Some(true),
        "run_cli_app" | "coding_agent" | "crew" | "call_tool" | "lsp" | "git" | "rg" => Some(false),
        n => n.starts_with("mcp_").then_some(false),
    }
}

/// The result of a tool without what the rules keep closed: for what did not
/// go through the net on its way (hooks, the lab). `None`: as it is.
pub fn withheld(rules: &[Rule], name: &str, output: &str, scope: &crate::state::WorkspaceScope) -> Option<String> {
    let files = prints(name).or_else(|| matches!(name, "hook" | "exec" | "exec_session").then_some(false))?;
    Closed::of(rules)?.without(output, &[Path::new(&scope.project_path)], !files)
}

#[cfg(test)]
#[path = "blanks_tests.rs"]
mod tests;
