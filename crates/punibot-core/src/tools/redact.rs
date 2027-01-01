//! Keys, tokens and passwords in text: what must never be written to memory or
//! the journal, where it would go into every later request.
//!
//! Three kinds of evidence are looked at: the fixed beginning a service gives
//! its keys (`ghp_`, `AKIA`, `sk-ant-` …), the place where a secret stands (a
//! password in a URL, an Authorization header, a PEM block), and a name that
//! says so (`DB_PASSWORD=`, "mật khẩu wifi là"). What only looks like one is
//! left alone: hashes, UUIDs, pictures in base64, examples (`sk-xxxx`,
//! `YOUR_KEY`), names of variables, and code (`token = tokenizer.next()`).

use regex::Regex;
use std::sync::LazyLock;

/// How a match is checked before it counts.
#[derive(Clone, Copy, PartialEq)]
enum Check {
    /// The shape says enough; only examples are let through.
    Shape,
    /// What follows the beginning has to look random.
    Random,
    /// A value behind a name like `token` or `api_key`.
    Value,
    /// A value behind a name like `password`.
    Password,
    /// "The password is …" in a sentence.
    Prose,
    /// Right behind the word: "tài khoản admin, mật khẩu admin@123".
    Bare,
    /// A few digits: "Mã OTP: 482913".
    Code,
}

struct Rule {
    kind: &'static str,
    re: Regex,
    check: Check,
}

/// Keys that can be told by how they begin.
const TOKENS: &[(&str, &str)] = &[
    ("Anthropic key", r"sk-ant-[A-Za-z0-9_-]{20,}"),
    ("API key", r"sk-[A-Za-z0-9_-]{20,}"),
    ("GitHub token", r"gh[opsur]_[A-Za-z0-9]{20,}|github_pat_[A-Za-z0-9_]{20,}"),
    ("GitLab token", r"gl(?:pat|dt|rt|ptt|cbt|soat|ft)-[A-Za-z0-9_.-]{20,}"),
    ("Slack token", r"xox[abeoprs]-[A-Za-z0-9-]{10,}|xapp-[A-Za-z0-9-]{20,}"),
    ("Google key", r"AIza[A-Za-z0-9_-]{30,}|GOCSPX-[A-Za-z0-9_-]{20,}"),
    ("Google token", r"ya29\.[A-Za-z0-9._-]{20,}|1//0[A-Za-z0-9_-]{30,}"),
    ("Stripe key", r"[rs]k_(?:live|test)_[A-Za-z0-9]{16,}|whsec_[A-Za-z0-9+/=]{20,}"),
    ("Hugging Face token", r"hf_[A-Za-z0-9]{30,}"),
    ("npm token", r"npm_[A-Za-z0-9]{30,}"),
    ("PyPI token", r"pypi-[A-Za-z0-9_-]{40,}"),
    ("SendGrid key", r"SG\.[A-Za-z0-9_-]{16,}\.[A-Za-z0-9_-]{32,}"),
    ("Telegram bot token", r"[0-9]{8,10}:(?:AA[A-Za-z0-9_-]{32,34}|[A-Za-z0-9_-]{35})"),
    ("Discord bot token", r"[MNO][A-Za-z0-9_-]{23,27}\.[A-Za-z0-9_-]{6}\.[A-Za-z0-9_-]{27,}"),
    ("Shopify token", r"shp(?:at|ca|pa|ss)_[A-Fa-f0-9]{30,}"),
    ("DigitalOcean token", r"do[opr]_v1_[a-f0-9]{40,}"),
    ("Linear key", r"lin_(?:api|oauth)_[A-Za-z0-9]{30,}"),
    ("Notion token", r"(?:ntn|secret)_[A-Za-z0-9]{40,}"),
    // ElevenLabs, Groq, xAI, Replicate, Perplexity, Tavily, NVIDIA, Firecrawl, Docker, Supabase, Grafana, Databricks, Figma, age.
    (
        "API key",
        r"sk_[a-f0-9]{40,}|gsk_[A-Za-z0-9]{30,}|xai-[A-Za-z0-9]{30,}|r8_[A-Za-z0-9]{30,}|pplx-[A-Za-z0-9]{30,}|tvly-[A-Za-z0-9-]{20,}|nvapi-[A-Za-z0-9_-]{40,}|fc-[a-f0-9]{32}|dckr_pat_[A-Za-z0-9_-]{20,}|sbp_[a-f0-9]{40}|glsa_[A-Za-z0-9_]{30,}|dapi[a-f0-9]{32}|figd_[A-Za-z0-9_-]{30,}|AGE-SECRET-KEY-1[A-Z0-9]{50,}",
    ),
];

/// The end of a name that holds a password or a key, e.g. `DB_PASSWORD`, `clientSecret`.
const PASS_NAMES: &str = r"(?:[A-Za-z0-9]+[_.-])*(?:[A-Za-z0-9]*?(?:password|passwd|passphrase|passcode|pwd)|pass|mk)s?|mật\s?khẩu|mat\s?khau";
const KEY_NAMES: &str = r"(?:[A-Za-z0-9]+[_.-])*[A-Za-z0-9]*?(?:secret|token|credential|(?:api|access|private|account|secret|auth|encryption|signing|master|licen[cs]e)[_ -]?key)s?|(?:khoá|khóa|khoa|mã|key)\s?(?:api|bí mật|bi mat|truy cập|truy cap)";
/// What stands between a name and its value: `=`, `: `, `=>`, also with the
/// end of a quoted name (`"token": `), a type (`key: &str = `) or the marks of
/// Markdown (`**Mật khẩu**: `, `**Mật khẩu:** `).
const SEP: &str = r#"(?:[_-]?[0-9]{1,2})?["'`\]*_]{0,4}\s{0,3}(?::\s{0,2}&?(?:'static\s)?(?:str|String|string)\s{0,2}=|=>|:=|==|=|:)[*_]{0,3}\s{0,3}[*_]{0,3}"#;
/// The value, in one of four forms; the last has no quotes.
const VALUE: &str = r#"(?:"([^"\n]+)"|'([^'\n]+)'|`([^`\n]+)`|([^\s"'`,;<>(){}\[\]|]+))"#;

fn rules() -> &'static [Rule] {
    static RULES: LazyLock<Vec<Rule>> = LazyLock::new(|| {
        let mut out: Vec<Rule> = Vec::new();
        let mut add = |kind: &'static str, re: String, check: Check| out.push(Rule { kind, re: Regex::new(&re).unwrap(), check });
        for (kind, body) in TOKENS {
            add(kind, format!(r"(?:^|[^A-Za-z0-9_-])({body})"), Check::Random);
        }
        add("AWS key", r"(?:^|[^A-Za-z0-9_-])((?:AKIA|ASIA)[A-Z0-9]{16})(?:[^A-Za-z0-9]|$)".into(), Check::Shape);
        add("sign-in token", r"(?:^|[^A-Za-z0-9_-])(eyJ[A-Za-z0-9_-]{10,}\.eyJ[A-Za-z0-9_-]{10,}\.[A-Za-z0-9_-]{10,})".into(), Check::Shape);
        add("webhook address", r"(?i)https://(?:hooks\.slack\.com/(?:services|workflows|triggers)|(?:[a-z]+\.)?discord(?:app)?\.com/api/webhooks)/([A-Za-z0-9/_-]{20,})".into(), Check::Random);
        add("sign-in header", r#"(?i)\bauthorization["']?\s{0,3}[:=]\s{0,3}["']?(?:basic|bearer|token|apikey)\s+([A-Za-z0-9._~+/=-]{12,})"#.into(), Check::Shape);
        add("sign-in header", r"(?i)\bbearer\s+([A-Za-z0-9._~+/=-]{20,})".into(), Check::Random);
        add("cookie", r#"(?:__(?:Secure|Host)-[A-Za-z0-9.]+|\b(?:SID|HSID|SSID|APISID|SAPISID|PHPSESSID|JSESSIONID|sessionid|connect\.sid))=([^\s;,"'<>]{16,})"#.into(), Check::Random);
        add("signature", r"(?i)[?&](?:sig|signature|x-amz-signature)=([A-Za-z0-9%+/=_-]{20,})".into(), Check::Random);
        add("key or token", format!(r"(?i)(?:^|[^A-Za-z0-9])(?:{KEY_NAMES}){SEP}{VALUE}"), Check::Value);
        add("password", format!(r"(?i)(?:^|[^\w])(?:{PASS_NAMES}){SEP}{VALUE}"), Check::Password);
        add("key or token", format!(r"(?i)--(?:[a-z0-9]+-)*(?:token|secret|api-key|access-key)\s+{VALUE}"), Check::Value);
        add("password", format!(r"(?i)--(?:[a-z0-9]+-)*(?:password|passwd|passphrase)\s+{VALUE}"), Check::Password);
        add("password", r"(?i)<(?:password|passwd|secret|token|api_?key)>([^<\s]+)</".into(), Check::Password);
        add("password", r"(?i)\blogin\s+\S+\s+password\s+(\S+)".into(), Check::Password);
        // "mật khẩu wifi nhà mình là …", "the password for the router is …"
        add(
            "password",
            r#"(?i)(?:^|[^\w])(?:mật\s?khẩu|mat\s?khau|password|passcode|pass)(?:\s+\(?[\w.@/-]+\)?){0,5}?[*_]{0,3}(?:\s{0,2}[:=]|\s+(?:là|la|is|was))[*_]{0,3}\s{1,2}[*_`]{0,3}["'“‘]?([^\s"'`”’,;]+)"#.into(),
            Check::Prose,
        );
        // Alone in a block of code: "Mật khẩu:", "```", the word, "```".
        for (kind, names, check) in [("password", PASS_NAMES, Check::Password), ("key or token", KEY_NAMES, Check::Value)] {
            add(kind, format!(r"(?i)(?:^|[^\w])(?:{names})(?:[ \t]+[^\s:`]+){{0,6}}[ \t]{{0,2}}[*_]{{0,3}}:[*_]{{0,3}}\s{{1,4}}```[a-z]{{0,12}}\r?\n[ \t]*([^\s`]+)[ \t]*\r?\n?[ \t]*```"), check);
        }
        // "Mã OTP: 482913", "mã PIN là 4821". ("Pin: 5000 mAh" is a battery.)
        add(
            "one-time code or PIN",
            r#"(?i)(?:^|[^\w])(?:(?:mã|ma)\s?(?:otp|pin|xác thực|xac thuc)|otp|pin code|one-time (?:code|password)|verification code)(?:\s+[^\W\d_]+){0,3}?[*_`]{0,3}\s{0,2}(?:[:=]|\s(?:là|la|is))[*_]{0,3}\s{0,3}[*_`"'“‘]{0,3}([0-9]{4,8})(?:[^0-9\w%]|$)"#.into(),
            Check::Code,
        );
        add("password", r#"(?i)(?:^|[^\w])(?:mật\s?khẩu|mat\s?khau|password|passcode)[*_]{0,3}\s{1,2}[*_`"'“‘]{0,3}([^\s"'`”’,;*]+)"#.into(), Check::Bare);
        out
    });
    &RULES
}

/// Words that show a value is made up for an example.
const EXAMPLES: &[&str] = &[
    "xxx", "***", "...", "…", "your", "example", "sample", "placeholder", "changeme", "change-me", "change_me", "dummy", "insert", "replace", "redacted", "removed", "hidden", "fake", "test-key", "test_key", "my-key", "my_key", "foobar",
    "cua-ban", "cua_ban", "nhap_", "nhập",
];

fn example(v: &str) -> bool {
    let low = v.to_lowercase();
    EXAMPLES.iter().any(|e| low.contains(e)) || v.starts_with(['<', '[', '{', '*'])
}

/// `sk-1234567890abcdef…` in a manual. (As a password, 12345678 is real.)
fn counted(v: &str) -> bool {
    let low = v.to_lowercase();
    ["1234567", "7654321", "0123456", "abcdefg"].iter().any(|e| low.contains(e))
}

fn letter_and_digit(s: &str) -> bool {
    s.bytes().any(|b| b.is_ascii_digit()) && s.chars().any(char::is_alphabetic)
}

/// Different characters in a text: `aaaaaaaa` is not a key.
fn varied(s: &str, least: usize) -> bool {
    let mut seen: Vec<char> = Vec::new();
    for c in s.chars() {
        if !seen.contains(&c) {
            seen.push(c);
            if seen.len() >= least {
                return true;
            }
        }
    }
    false
}

/// Some part between dashes mixes letters and digits: `sk-estimator-doc-link`
/// is a CSS class, not a key.
fn random(s: &str) -> bool {
    s.split(['-', '_', '.', '/', '+', '=', ':']).any(|p| p.len() >= 8 && letter_and_digit(p)) && varied(s, 8) && !example(s) && !counted(s)
}

/// Says where the secret is instead of what it is, or is no literal at all.
fn reference(v: &str) -> bool {
    let low = v.to_lowercase();
    let prefixes = ["$", "%", "@", "{", "<", "[", "env:", "env.", "process.env", "os.environ", "os.getenv", "vault:", "op://", "ref:", "file:", "secrets.", "http://", "https://", "/", "./", "../", "~", "\\\\"];
    if prefixes.iter().any(|p| low.starts_with(p)) || low.contains("://") || v.as_bytes().get(1) == Some(&b':') && v.contains(['\\', '/']) {
        return true;
    }
    // SHOUTING_NAMES of variables, `config.password`, `Self::token`.
    let shouting = v.contains('_') && v.chars().all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_') && v.starts_with(|c: char| c.is_ascii_uppercase());
    let dotted = v.contains(['.', ':']) && v.split(['.', ':']).all(|p| p.is_empty() || p.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_') && p.chars().all(|c| c.is_ascii_alphanumeric() || c == '_'));
    shouting || dotted && !v.bytes().any(|b| b.is_ascii_digit())
}

/// 16/12/2026, 2026-12-16, 10:30, 1.2.3, 12-16: numbers with marks between them.
fn figures(v: &str) -> bool {
    v.chars().any(|c| c.is_ascii_digit()) && v.chars().all(|c| c.is_ascii_digit() || matches!(c, '.' | ',' | ':' | '/' | '-' | '%')) && !v.chars().all(|c| c.is_ascii_digit())
}

/// `'password' => 'required|string|min:8|confirmed'`: what a form checks.
fn is_validation(v: &str) -> bool {
    static PART: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^[a-z_]{2,20}(?::[\w,.%-]{1,40})?$").unwrap());
    static ALONE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^(?:min|max|size|between|length|digits|same|confirmed|required)(?::[\d,]+|_\w+)?$").unwrap());
    v.contains('|') && v.split('|').all(|p| PART.is_match(p)) || ALONE.is_match(v)
}

/// `call`: the value runs into a bracket, as in `token = next(…)` or `d["x"]`.
fn counts(check: Check, v: &str, call: bool) -> bool {
    if matches!(check, Check::Password | Check::Prose | Check::Bare | Check::Value) && is_validation(v) {
        return false;
    }
    match check {
        Check::Shape => varied(v, 6) && !example(v),
        // (`123456` is what a manual shows.)
        Check::Code => varied(v, 2) && !matches!(v, "1234" | "12345" | "123456" | "1234567" | "12345678"),
        Check::Random => random(v),
        Check::Value => !call && v.chars().count() >= 10 && letter_and_digit(v) && varied(v, 6) && !v.contains(char::is_whitespace) && !example(v) && !counted(v) && !reference(v),
        // `password VARCHAR(255)`, `password = models.CharField(max_length=128)`:
        // a type or a call.
        Check::Prose | Check::Bare if v.find('(').is_some_and(|i| i > 0 && v[..i].chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | ':'))) => false,
        // "password sha256", "mật khẩu Windows11" name something else.
        Check::Bare if v.chars().all(|c| c.is_ascii_digit()) || known_name(v) => false,
        Check::Password | Check::Prose | Check::Bare => {
            let digits = v.chars().all(|c| c.is_ascii_digit());
            let least = if digits && check == Check::Prose { 8 } else { 6 };
            let marks = v.contains(['!', '@', '#', '$', '%', '^', '&', '*', '?', '+', '~']);
            let strong = digits || letter_and_digit(v) || marks && v.chars().any(char::is_alphabetic);
            !call && v.chars().count() >= least && strong && varied(v, 3) && !v.contains(char::is_whitespace) && !figures(v) && !example(v) && !reference(v)
        }
    }
}

/// A program, a protocol or a method with its number.
fn known_name(v: &str) -> bool {
    // "quên mật khẩu lan@shop.vn": whose it is.
    if v.split_once('@').is_some_and(|(n, d)| !n.is_empty() && d.contains('.') && d.split('.').all(|p| !p.is_empty() && p.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')) && d.rsplit('.').next().is_some_and(|e| e.chars().all(|c| c.is_ascii_alphabetic()))) {
        return true;
    }
    static KNOWN: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)^(?:windows|office|excel|word|iphone|ipad|ios|macos|android|galaxy|mysql|postgres|postgresql|python|node|php|java|sha|md|aes|rsa|hmac|bcrypt|argon|scrypt|pbkdf|oauth|wpa|wep|tls|ssl|utf|base|web|http|v|version|level|chapter|step|field|input|reset|page)[-_ ]?\d[\d.]*[a-z]?$").unwrap());
    KNOWN.is_match(v)
}

/// What a cell of a table says of the ones below or beside it: 0 for passwords, 1 for
/// keys.
fn named(cell: &str) -> Option<usize> {
    static NAME: LazyLock<[Regex; 2]> = LazyLock::new(|| [PASS_NAMES, KEY_NAMES].map(|n| Regex::new(&format!(r"(?i)^(?:{n})(?:\s+[\w/-]+){{0,2}}$")).unwrap()));
    let bare = cell.trim_matches(|c: char| c.is_whitespace() || matches!(c, '*' | '_' | '`' | '"'));
    NAME.iter().position(|n| n.is_match(bare))
}

/// Whether a line of a table has a cell that says so: whoever looks at a text line by
/// line has to remember it as long as the table goes on.
pub(crate) fn names_column(row: &str) -> bool {
    row.matches('|').count() > 1 && row.split('|').any(|c| named(c).is_some())
}

/// Passwords and keys in tables of Markdown: below a column that is called so,
/// or beside a cell that is.
fn in_tables(text: &str, out: &mut Vec<(usize, usize, &'static str)>) {
    // The columns of the table we are in that hold one.
    let mut columns: Vec<(usize, usize)> = Vec::new();
    let mut at = 0;
    for line in text.split_inclusive('\n') {
        let start = at;
        at += line.len();
        if line.matches('|').count() < 2 {
            columns.clear();
            continue;
        }
        // Each cell with where it begins.
        let mut cells: Vec<(usize, &str)> = Vec::new();
        let mut from = 0;
        for (i, _) in line.match_indices('|').chain([(line.len(), "")]) {
            cells.push((start + from, &line[from..i]));
            from = (i + 1).min(line.len());
        }
        let mut take = |cell: &(usize, &str), kind: usize| {
            let value = cell.1.trim_matches(|c: char| c.is_whitespace() || matches!(c, '*' | '`' | '"'));
            if counts(if kind == 0 { Check::Password } else { Check::Value }, value, false) {
                let from = cell.0 + cell.1.find(value).unwrap_or(0);
                out.push((from, from + value.len(), if kind == 0 { "password" } else { "key or token" }));
            }
        };
        let names: Vec<(usize, usize)> = cells.iter().enumerate().filter_map(|(i, c)| named(c.1).map(|k| (i, k))).collect();
        for (i, k) in &names {
            if let Some(next) = cells.get(i + 1) {
                take(next, *k);
            }
        }
        for (i, k) in &columns {
            if let Some(cell) = cells.get(*i) {
                take(cell, *k);
            }
        }
        if columns.is_empty() {
            columns = names;
        }
    }
}

static KEY_HEAD: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"-----BEGIN (?:[A-Z0-9]+ ){0,4}PRIVATE KEY(?: BLOCK)?-----").unwrap());

fn is_base64(l: &str) -> bool {
    l.bytes().all(|b| b.is_ascii_alphanumeric() || b"+/=\\".contains(&b))
}

/// What a line holds besides what code, a diff or a quotation puts around it: marks,
/// joins, a written line break.
fn bare(l: &str) -> &str {
    let l = l.trim_matches(|c: char| c.is_whitespace() || "\"'+-,;()[]{}>".contains(c));
    l.trim_end_matches('\\').trim_end_matches("\\n").trim_end_matches("\\r")
}

/// A line of a private key, or one of those above it (`Proc-Type: 4,ENCRYPTED`).
fn fits_key(l: &str) -> bool {
    const ABOVE: &[&str] = &["Proc-Type: ", "DEK-Info: ", "Version: ", "Comment: ", "Hash: ", "Charset: ", "MessageID: "];
    let b = bare(l);
    b.is_empty() || ABOVE.iter().any(|h| l.contains(h)) || b.len() >= 16 && is_base64(b) || key_text(l)
}

/// (Code between the two markers that makes the text of a key has long words, too:
/// `process.env.KEY.match(/.{1,64}/g).join(…)`.)
fn holds_key(body: &str) -> bool {
    body.split([' ', '\n', '\r', '\\']).any(|w| w.len() >= 40 && varied(w, 12) && !w.contains('('))
}

/// `text` without what is called a checksum in it: the fingerprint of a server
/// (`SHA256:+DiY…`), the `integrity` of a package (`sha512-…`).
fn without_checksums(text: &str) -> std::borrow::Cow<'_, str> {
    static SUM: LazyLock<Regex> = LazyLock::new(|| Regex::new(r#"(?i)\bsha-?\d{1,3}[ \t*`"']{0,4}[:/|=-][ \t*`"']{0,4}[a-z0-9+/]{20,}=*"#).unwrap());
    SUM.replace_all(text, " ")
}

/// What a private key consists of: a long run of small and capital letters and digits.
fn is_key_run(r: &str) -> bool {
    let has = |f: fn(&u8) -> bool| r.as_bytes().iter().any(f);
    r.len() >= 40 && !r.starts_with("AAAA") && varied(r, 12) && has(u8::is_ascii_digit) && has(u8::is_ascii_lowercase) && has(u8::is_ascii_uppercase)
}

/// Whether such a run stands in `text`, whatever is put around it. An address holds one,
/// too, and so do a checksum and the public half of a key (`ssh-ed25519 AAAA…`).
pub(crate) fn key_text(text: &str) -> bool {
    let runs = |w: &str| w.split(|c: char| !c.is_ascii_alphanumeric() && !"+/=".contains(c)).any(is_key_run);
    without_checksums(text).split_whitespace().any(|w| !w.contains("://") && runs(w))
}

/// The strings of a line that code can put a key together from, each too short to be known
/// alone, one behind the other, and how long the words and names among them are (`users`,
/// `createdAt`, `RS256`, `image/png`): few pieces of a key are one. `inside`: the line begins
/// in a string. `None`: it is an ordinary line, which a key ends at. That is a sentence, a
/// field (`"userId": 12`), a list with a name of its own (`const IDS = ["a1", "b2"]`), and
/// other code than what stood around the pieces above (`frame`: `k +=`, `echo >> k.pem`).
fn pieces(l: &str, inside: bool, frame: &mut String) -> Option<(String, usize)> {
    static STRING: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^[A-Za-z0-9+/]+={0,2}$").unwrap());
    static NAME: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^(?:[a-z]+|[A-Z]+)?(?:[A-Z][a-z]+)*[0-9]*$").unwrap());
    if speaks(l) {
        return None;
    }
    let l = without_checksums(l);
    let quoted = l.contains(['"', '\'']);
    let (mut found, mut names, mut strings, mut around) = (String::new(), 0, 0, String::new());
    for (i, part) in l.split(['"', '\'']).enumerate() {
        if quoted && (i % 2 == 1) == inside {
            around.push_str(part);
            continue;
        }
        let before = found.len() + names;
        for (k, p) in part.split('\\').enumerate() {
            // (Behind a backslash stands the letter of a written line break.)
            let p = if k > 0 { p.strip_prefix(['n', 'r']).unwrap_or(p) } else { p };
            let string = p.trim_matches(|c: char| c.is_whitespace() || "+-,;()[]{}>#".contains(c));
            if !STRING.is_match(string) {
                around.push_str(p);
            } else if !quoted && string.len() < 4 || string.len() > 2 && string.split(['/', '+']).all(|w| NAME.is_match(w)) {
                names += string.len();
            } else {
                found.push_str(string);
            }
        }
        strings += usize::from(found.len() + names > before);
    }
    if strings == 0 || around.contains(':') {
        return None;
    }
    let code: String = around.chars().filter(|c| c.is_alphanumeric()).collect();
    if !code.is_empty() {
        if strings > 1 && !around.contains('+') || !frame.is_empty() && *frame != code {
            return None;
        }
        *frame = code;
    }
    Some((found, names))
}

/// Two words of a sentence side by side: the code around the lines of a key has them apart
/// (`key = key + "abcd12"`). What is in quotes, or an option (`-Value "abcdef"`), is none.
fn speaks(l: &str) -> bool {
    let word = |w: &str| {
        let mut c = w.trim_matches(|c: char| !c.is_alphanumeric()).chars();
        !w.starts_with(['-', '"', '\'']) && c.next().is_some_and(char::is_alphabetic) && c.next().is_some_and(char::is_lowercase) && c.all(char::is_lowercase)
    };
    let words: Vec<bool> = l.split_whitespace().map(word).collect();
    words.windows(2).any(|w| w[0] && w[1])
}

/// A comment of code. (Two signs are a heading.)
fn is_comment(l: &str) -> bool {
    let l = l.trim_start();
    l.starts_with("# ") || l.starts_with("//")
}

/// A sentence of an answer: with it ends what may be a key.
fn is_sentence(l: &str) -> bool {
    speaks(l) && !is_comment(l) && !without_checksums(l).split(|c: char| !c.is_ascii_alphanumeric() && !"+/=".contains(c)).any(|r| r.len() >= 8 && letter_and_digit(r))
}

/// Whether what the marker of a private key has begun ends here: its own end has come, or
/// something else begins (the public half, a certificate).
pub(crate) fn ends_key(line: &str) -> bool {
    line.contains("-----END") || line.contains("-----BEGIN")
}

/// What stands behind the marker of a private key whose end has not come.
pub(crate) fn open_key(text: &str) -> Option<&str> {
    let m = KEY_HEAD.find_iter(text).last()?;
    Some(&text[m.end()..]).filter(|b| !ends_key(b))
}

/// Whether the last lines of `text`, which comes line by line, may be the beginning of
/// a private key whose end is still to come: until a sentence stands behind the marker, or
/// any ordinary line when no line of a key has come. Whether what came before that is one,
/// [`private_keys`] can tell then.
pub(crate) fn may_be_key(text: &str) -> bool {
    open_key(text).is_some_and(|body| !body.split('\n').any(is_sentence) && (key_text(body) || reach(body).2))
}

/// How far a key goes whose end is missing: over the lines that look like one, and over
/// the strings that code puts it together from. With it whether these make a key, and
/// whether it can still go on. A string that could be a word (`"MIIE" +`) or a comment may
/// stand between them; behind words that only name the marker, strings are no part of it.
fn reach(body: &str) -> (usize, bool, bool) {
    // `" > k.pem`, `" | Out-File k.pem`, `" -Encoding ascii`: what writes the marker to a file.
    static WRITES: LazyLock<Regex> = LazyLock::new(|| Regex::new(r#"^["'][\s;)]*[|>-]"#).unwrap());
    let (mut at, mut end, mut begun, mut goes_on) = (0, 0, true, true);
    let (mut found, mut names, mut frame) = (String::new(), 0, String::new());
    for (i, l) in body.split_inclusive('\n').enumerate() {
        let (from, blank, had) = (at, bare(l).is_empty(), found.len());
        at += l.len();
        let more = if begun { pieces(l, i == 0, &mut frame) } else { None };
        if i == 0 {
            begun = blank || more.is_some() || WRITES.is_match(l);
            frame.clear();
        }
        let ordinary = more.is_none();
        if let Some((p, n)) = more {
            found.push_str(&p);
            names += n;
        }
        if i == 0 && !speaks(l) || fits_key(l) && (!blank || end == from) || found.len() > had {
            end = at;
        } else if ordinary && !(begun && is_comment(l)) {
            goes_on = false;
            break;
        }
    }
    (end, is_key_run(&found) && found.len() * 2 >= names, goes_on)
}

/// PEM blocks with a private key; a block without its end counts as far as its
/// lines look like one.
fn private_keys(text: &str, out: &mut Vec<(usize, usize, &'static str)>) {
    for m in KEY_HEAD.find_iter(text) {
        let body = &text[m.end()..];
        // (What else begins there is not its own: the public half, a certificate.)
        let body = &body[..body.find("-----BEGIN").unwrap_or(body.len())];
        let whole = body.find("-----END ");
        let (upto, made, _) = reach(&body[..whole.unwrap_or(body.len())]);
        let end = whole.map_or(upto, |e| e + 9 + body[e + 9..].find("-----").map_or(0, |c| c + 5));
        let key = &body[..end];
        // A sentence that only names the two markers has no such line.
        if whole.is_some() && holds_key(key) || key_text(key) || made {
            out.push((m.start(), m.end() + end, "private key"));
        }
    }
}

/// Passwords in addresses: `postgres://app:pass@db/…`. The ones every
/// tutorial uses (`postgres:postgres`) are no secret.
fn url_passwords(text: &str, out: &mut Vec<(usize, usize, &'static str)>) {
    const COMMON: &[&str] = &["password", "passwd", "pass", "pwd", "secret", "postgres", "root", "admin", "guest", "user", "test", "mysql", "mongo", "redis", "rabbitmq", "minio", "minioadmin", "token"];
    static URL: LazyLock<Regex> = LazyLock::new(|| Regex::new(r#"(?i)\b[a-z][a-z0-9+.-]{1,20}://([^\s:/@"'<>\\]*):([^\s/@"'<>\\]+)@[^\s/]"#).unwrap());
    for c in URL.captures_iter(text) {
        let (Some(user), Some(pass)) = (c.get(1), c.get(2)) else { continue };
        let low = pass.as_str().to_lowercase();
        if low.chars().count() >= 3 && !COMMON.contains(&low.as_str()) && low != user.as_str().to_lowercase() && !example(pass.as_str()) && !pass.as_str().starts_with(['$', '%', '{']) {
            out.push((pass.start(), pass.end(), "password"));
        }
    }
}

/// Secrets in `text` as `(start, end, what it is)`: byte offsets, in order,
/// never overlapping.
pub fn secrets(text: &str) -> Vec<(usize, usize, &'static str)> {
    let mut found: Vec<(usize, usize, &'static str)> = Vec::new();
    private_keys(text, &mut found);
    url_passwords(text, &mut found);
    in_tables(text, &mut found);
    for rule in rules() {
        let mut at = 0;
        while let Some(c) = rule.re.captures_at(text, at) {
            let Some((group, m)) = c.iter().enumerate().skip(1).find_map(|(i, m)| m.map(|m| (i, m))) else { break };
            // Without quotes it may run into the end of the sentence.
            let bare = c.len() < 5 || group == 4;
            let value = if bare { m.as_str().trim_end_matches(['.', ':', ')', '…', '?', '*']) } else { m.as_str() };
            let end = m.start() + value.len();
            let call = group == 4 && text[m.end()..].starts_with(['(', '[', '{', '<']);
            if counts(rule.check, value, call) {
                found.push((m.start(), end, rule.kind));
                at = end;
            } else {
                // What was no secret may hold the name of one.
                at = m.start();
            }
            at = at.max(c.get(0).map_or(0, |w| w.start() + w.as_str().chars().next().map_or(1, char::len_utf8)));
        }
    }
    if found.is_empty() {
        return found;
    }
    // A picture in base64 can hold anything.
    static PICTURE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"data:[\w.+-]+/[\w.+-]+(?:;[\w=-]+)*;base64,[A-Za-z0-9+/=]+").unwrap());
    let pictures: Vec<(usize, usize)> = PICTURE.find_iter(text).map(|m| (m.start(), m.end())).collect();
    found.retain(|(a, b, _)| !pictures.iter().any(|(x, y)| a >= x && b <= y));
    found.sort_by_key(|(a, b, _)| (*a, std::cmp::Reverse(*b)));
    let mut out: Vec<(usize, usize, &'static str)> = Vec::new();
    for f in found {
        match out.last_mut() {
            Some(last) if f.0 < last.1 => last.1 = last.1.max(f.1),
            _ => out.push(f),
        }
    }
    out
}

/// `text` with every secret replaced by a note of what stood there.
pub fn redact(text: &str) -> String {
    let found = secrets(text);
    if found.is_empty() {
        return text.to_string();
    }
    let mut out = String::with_capacity(text.len());
    let mut at = 0;
    for (a, b, kind) in found {
        out.push_str(&text[at..a]);
        out.push_str(&format!("[removed: {kind}]"));
        at = b;
    }
    out.push_str(&text[at..]);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Made up, and put together here so that no scanner takes the source for a leak.
    fn fake(prefix: &str, n: usize) -> String {
        let pool = "q7Zt2KfW9xLmB4vNc8RyH3sJd6TgP5aEuXo1iQ0wCkGzVbYpMr";
        format!("{prefix}{}", pool.chars().cycle().take(n).collect::<String>())
    }

    fn hex(prefix: &str, n: usize) -> String {
        format!("{prefix}{}", "9f3b7c0e52d8a64f1b".chars().cycle().take(n).collect::<String>())
    }

    fn kinds(text: &str) -> Vec<&'static str> {
        secrets(text).into_iter().map(|(_, _, k)| k).collect()
    }

    #[test]
    fn keys_of_known_services() {
        let aws = format!("AKIA{}", "Q7ZT2KFW9XLMB4VN");
        let jwt = format!("{}.{}.{}", fake("eyJ", 20), fake("eyJ", 40), fake("", 43));
        for (key, kind) in [
            (fake("sk-ant-api03-", 80), "Anthropic key"),
            (fake("sk-proj-", 48), "API key"),
            (hex("sk-", 32), "API key"),
            (hex("sk-or-v1-", 64), "API key"),
            (fake("ghp_", 36), "GitHub token"),
            (fake("github_pat_", 60), "GitHub token"),
            (fake("glpat-", 20), "GitLab token"),
            (fake("xoxb-830164259307-", 24), "Slack token"),
            (fake("AIza", 35), "Google key"),
            (fake("GOCSPX-", 28), "Google key"),
            (fake("ya29.", 60), "Google token"),
            (fake("sk_live_", 24), "Stripe key"),
            (fake("hf_", 34), "Hugging Face token"),
            (fake("npm_", 36), "npm token"),
            (fake("pypi-AgEIcHlwaS5vcmc", 60), "PyPI token"),
            (format!("{}.{}", fake("SG.", 22), fake("", 43)), "SendGrid key"),
            (fake("8301642593:AA", 33), "Telegram bot token"),
            (fake("gsk_", 52), "API key"),
            (hex("sk_", 48), "API key"),
            (fake("lin_api_", 40), "Linear key"),
            (aws, "AWS key"),
            (jwt, "sign-in token"),
        ] {
            for text in [key.clone(), format!("khoá là {key} nhé"), format!("KEY=\"{key}\""), format!("({key})."), format!("a {key} {key} b")] {
                let hidden = redact(&text);
                assert!(!hidden.contains(&key[key.len() - 8..]), "{kind}: {text} -> {hidden}");
                assert!(kinds(&text).contains(&kind) || kinds(&text).contains(&"key or token"), "{kind}: {:?}", kinds(&text));
            }
            assert_eq!(kinds(&key), [kind], "{key}");
        }
    }

    #[test]
    fn secrets_told_by_their_place() {
        let pem = format!("-----BEGIN RSA PRIVATE KEY-----\n{}\n{}\n-----END RSA PRIVATE KEY-----", fake("MIIE", 64), fake("", 64));
        assert_eq!(redact(&format!("key:\n{pem}\nafter")), "key:\n[removed: private key]\nafter");
        // Cut off in the middle, and with escaped line breaks as in a JSON key file.
        let cut = format!("-----BEGIN PRIVATE KEY-----\n{}\n{}", fake("MIIE", 64), fake("", 64));
        assert_eq!(redact(&format!("{cut}\n\nThanks for looking, it works.")), "[removed: private key]Thanks for looking, it works.");
        // An apostrophe and a word in quotes are no strings of code: the sentence stays.
        for s in ["It's cut off here, please send me the rest.", "I'm missing the last lines, so I can't use it.", "Khoá bị thiếu đoạn cuối, trường \"id\" cũng trống.", "Mình chưa thấy mã \"a8K2\" đâu cả."] {
            for gap in ["\n", "\n\n"] {
                assert_eq!(redact(&format!("{cut}{gap}{s}\nThen run the script again.")), format!("[removed: private key]{s}\nThen run the script again."));
            }
            assert!(may_be_key(&cut) && !may_be_key(&format!("{cut}\n{s}")), "{s}");
        }
        assert!(redact(&pem.replace('\n', "\\n")).starts_with("[removed: private key]"));
        // Written by code, and not to its end.
        let js = format!("const key = \"-----BEGIN PRIVATE KEY-----\\n\" +\n  \"{}\\n\" +\n  \"{}", fake("MIIE", 64), fake("", 20));
        assert_eq!(redact(&js), "const key = \"[removed: private key]");
        let sh = format!("echo \"-----BEGIN PRIVATE KEY-----\" > k.pem\necho \"{}\" >> k.pem\nls", fake("MIIE", 64));
        assert_eq!(redact(&sh), "echo \"[removed: private key]ls");
        // The public half and an address below a sentence that names the marker.
        for below in [format!("ssh-ed25519 {} may@nha", fake("AAAAC3NzaC1lZDI1", 52)), format!("https://docs.google.com/spreadsheets/d/{}/edit", fake("1B", 42))] {
            let t = format!("It starts with `-----BEGIN OPENSSH PRIVATE KEY-----`.\n{below}");
            assert_eq!(redact(&t), t);
        }
        // Checksums are none either, and without its end a key begins at a line that is one.
        let sum = fake("", 43);
        for t in [format!("SHA256:{sum}"), format!("**SHA-256:** `{sum}`"), format!("| SHA256 | {sum} |"), format!("\"integrity\": \"sha512-{}==\"", fake("", 86)), format!("'sha384-{}'", fake("", 64))] {
            assert!(!key_text(&t), "{t}");
        }
        assert!(key_text(&fake("MIIE", 64)) && key_text(&format!("ssl_key: \"{}\"", fake("", 44))));
        let list = format!("- Key: `-----BEGIN PRIVATE KEY-----`\n- Host: github.com\n- Its print: SHA256:{sum}\n\nI look at it now.");
        assert_eq!(redact(&list), list);
        let head = format!("-----BEGIN RSA PRIVATE KEY-----\nProc-Type: 4,ENCRYPTED\nDEK-Info: AES-128-CBC,8A2F\n\n{}\nHost: a.vn", fake("MIIE", 64));
        assert_eq!(redact(&head), "[removed: private key]Host: a.vn");
        // Another block is not what the marker has begun.
        let public = format!("`-----BEGIN PRIVATE KEY-----` is secret.\n-----BEGIN PUBLIC KEY-----\n{}\n-----END PUBLIC KEY-----", fake("MIIB", 64));
        assert_eq!(redact(&public), public);

        assert_eq!(redact("postgres://app:Tr0ub4dor@db.local:5432/x"), "postgres://app:[removed: password]@db.local:5432/x");
        assert_eq!(redact("mongodb+srv://u:m%40tKhau9@c0.mongodb.net"), "mongodb+srv://u:[removed: password]@c0.mongodb.net");
        assert_eq!(redact("Server=db;User Id=sa;Password=Quynh#1990;Encrypt=no"), "Server=db;User Id=sa;Password=[removed: password];Encrypt=no");
        let t = fake("", 30);
        assert_eq!(redact(&format!("curl -H 'Authorization: Bearer {t}' https://x")), "curl -H 'Authorization: Bearer [removed: sign-in header]' https://x");
        assert!(redact(&format!("https://hooks.slack.com/services/T0{}/B0{}/{t}", &t[..8], &t[..8])).ends_with("/services/[removed: webhook address]"));
        assert!(redact(&format!("Cookie: __Secure-1PSID=g.a000{t}; OTHER=1")).contains("__Secure-1PSID=[removed: cookie]; OTHER=1"));
    }

    /// Code that puts a key together from strings, each too short to be known alone.
    #[test]
    fn a_private_key_in_short_pieces() {
        let (begin, end) = ("-----BEGIN PRIVATE KEY-----", "-----END PRIVATE KEY-----");
        let key = fake("MIIE", 124);
        for n in [6, 8, 13, 30] {
            let all: Vec<&str> = key.as_bytes().chunks(n).map(|c| std::str::from_utf8(c).unwrap()).collect();
            let each = |before: &str, behind: &str| all.iter().map(|p| format!("{before}{p}{behind}")).collect::<String>();
            for (t, want) in [
                (format!("const key = \"{begin}\\n\" +\n{}  \"{end}\";\nrun(key);", each("  \"", "\" +\n")), "const key = \"[removed: private key]\";\nrun(key);"),
                (format!("k = [\"{begin}\", {}\"{end}\"]\nprint(k)", each("\"", "\", ")), "k = [\"[removed: private key]\"]\nprint(k)"),
                (format!("k = ('{begin}\\n'\n{} '{end}')\nx = 1", each(" '", "\\n'\n")), "k = ('[removed: private key]')\nx = 1"),
                (format!("k += \"{begin}\";\n{}k += \"{end}\";\nrun(k);", each("k += \"", "\";\n")), "k += \"[removed: private key]\";\nrun(k);"),
                (format!("{{\"key\": \"{begin}\\n{}{end}\\n\", \"id\": 7}}", each("", "\\n")), "{\"key\": \"[removed: private key]\\n\", \"id\": 7}"),
                (format!("{begin}\n{}{end}\nXong.", each("", "\n")), "[removed: private key]\nXong."),
                // Its end is missing.
                (format!("const key = \"{begin}\\n\"\n{}const app = express();\n\napp.listen(3000);", each("  + \"", "\"\n")), "const key = \"[removed: private key]const app = express();\n\napp.listen(3000);"),
            ] {
                assert_eq!(redact(&t), want, "{n}: {t}");
            }
            // While it comes, all of it waits for the end, also below a comment.
            for (head, before, behind) in [("k += \"", "Add-Content -Path k.pem -Value \"", "\"\n"), ("k = [\n  \"", "  \"", "\",\n"), ("echo \"", "echo \"", "\" >> k.pem\n"), ("key = \"", "key = key + \"", "\"\n")] {
                for between in ["", "# phần thân của khoá\n"] {
                    let t = format!("{head}{begin}\"\n{between}{}", each(before, behind));
                    assert!(may_be_key(&t) && !redact(&t).contains(all[1]), "{t}");
                }
            }
        }
        // Code and words between the two markers, or below one, are no pieces of it.
        for t in [
            format!("const pem = \"{begin}\\n\" + process.env.PRIVATE_KEY_BASE64.match(/.{{1,64}}/g).join(\"\\n\") + \"\\n{end}\";"),
            format!("const pem = `{begin}\n${{arrayBufferToBase64(exportedPrivateKey)}}\n{end}`;"),
            format!("pem = \"{begin}\\n\" + textwrap.fill(base64.b64encode(der).decode(), 64) + \"\\n{end}\\n\""),
            format!("PRIVATE_KEY=\"{begin}\"\nPORT=3000\nHOST=localhost\nDEBUG=true\nREGION=apSoutheast1\nAPP=ShopHoaMai2026"),
            format!("Khoá nằm giữa \"{begin}\" và \"{end}\"; thuật toán \"RS256\", \"ES384\", kiểu \"pkcs8\", hàm \"createPrivateKey\", biến \"privateKeyBase64\"."),
            format!("const HEADER = \"{begin}\";\nconst names = [\"users\", \"orders2026\", \"ShopHoaMai\", \"sha256\", \"base64\", \"RS256\", \"image/png\", \"api/v1/users\"];"),
            format!("fn head() -> &str {{ \"{begin}\" }}\nconst ID: &str = \"a8Kd93Lm\";\nlet salt = \"Zx81Qw92Er73\";\nfn foot() -> &str {{ \"{end}\" }}"),
            format!("{begin}\nMIIEvQIBADANBgkq...\n(các dòng base64, mỗi dòng 64 ký tự)\n{end}"),
        ] {
            assert_eq!(redact(&t), t);
        }
        // Nor is what stands below a line that names the marker, in words or in code.
        let codes = "\"SP01A\", \"SP02B\", \"ao3XL\", \"Quan7M\", \"Giay9T\", \"SP10Cx\", \"Mu2Den\", \"Vay4Hong\"";
        let fields = "\"id\",\n  \"userId\",\n  \"orderId\",\n  \"createdAt\",\n  \"updatedAt\",\n  \"paidAt\",\n  \"address1Id\",\n  \"vatId\",\n  \"expiresIn\",\n  \"s3Bucket\"";
        for head in [format!("Dòng đầu phải là `{begin}`.\n"), format!("Dòng đầu là:\n{begin}\n\n"), format!("The file begins with {begin}.\n"), format!("const HEADER = \"{begin}\";\n"), format!("MARKS = [\"{begin}\"]\n"), format!("expect(pem).toContain(\"{begin}\");\n")] {
            for below in [
                "{\n  \"userId\": 12,\n  \"orderId\": \"DH26X0412\",\n  \"createdAt\": \"2026-12-31\",\n  \"paidAt\": null,\n  \"ref\": \"Zx81Qw92Er73\",\n  \"sessionId\": \"s8Kd93LmQ1\",\n  \"keyId\": \"K1dAb23C\"\n}".to_string(),
                format!("[\n  {fields}\n]"),
                format!("const CODES = [{codes}];"),
                format!("INSERT INTO sp VALUES ({codes});"),
                "expect(id).toBe(\"a8Kd93Lm\");\nexpect(orderId).toBe(\"DH26X0412x\");\nexpect(salt).toBe(\"Zx81Qw92Er73\");\nexpect(ref).toBe(\"KH2026A15bC\");".to_string(),
                "Mã hàng:\n- SP01A\n- SP02B\n- ao3XL\n- Quan7M\n- Giay9T\n- SP10Cx\n- Mu2Den\n- Vay4Hong".to_string(),
                "\"550e8400-e29b-41d4-a716-446655440000\",\n\"6ba7b810-9dad-11d1-80b4-00c04fd430c8\"".to_string(),
            ] {
                for t in [format!("{head}{below}"), format!("{head}{below}\nDòng cuối là `{end}`.")] {
                    assert_eq!(redact(&t), t);
                }
            }
        }
    }

    #[test]
    fn secrets_told_by_their_name() {
        for (text, want) in [
            ("DB_PASSWORD=hunter2-prod", "DB_PASSWORD=[removed: password]"),
            ("password: \"S3cr3t!pass\"", "password: \"[removed: password]\""),
            ("$password = 'Abc@1234'", "$password = '[removed: password]'"),
            ("dbPassword: Xuan2024", "dbPassword: [removed: password]"),
            ("\"clientSecret\": \"a8f5f167f44f4964e6c998dee827110c\"", "\"clientSecret\": \"[removed: key or token]\""),
            ("const API_KEY: &str = \"k3y9z8x7w6v5u4\";", "const API_KEY: &str = \"[removed: key or token]\";"),
            ("$env:OPENAI_API_KEY = \"k3y9z8x7w6v5u4\"", "$env:OPENAI_API_KEY = \"[removed: key or token]\""),
            ("x-api-key: k3y9z8x7w6v5u4", "x-api-key: [removed: key or token]"),
            ("tool --password hunter22 --user me", "tool --password [removed: password] --user me"),
            ("<password>Quynh1990</password>", "<password>[removed: password]</password>"),
            ("machine git.x login me password t0psecret9", "machine git.x login me password [removed: password]"),
            ("mật khẩu wifi nhà mình là quynh1990, nhớ nhé", "mật khẩu wifi nhà mình là [removed: password], nhớ nhé"),
            ("Mật khẩu: 12345678.", "Mật khẩu: [removed: password]."),
            ("pass wifi: hoilamgi123", "pass wifi: [removed: password]"),
            ("The password for the router is admin@123.", "The password for the router is [removed: password]."),
            ("mk: quynh@1990", "mk: [removed: password]"),
            // As models lay it out.
            ("**Mật khẩu**: hoamai2020", "**Mật khẩu**: [removed: password]"),
            ("- **Mật khẩu:** `hoamai2020`", "- **Mật khẩu:** `[removed: password]`"),
            ("Mật khẩu: **hoamai2020**", "Mật khẩu: **[removed: password]**"),
            ("- **Password**: `hoamai2020`", "- **Password**: `[removed: password]`"),
            ("1. **Tài khoản:** admin\n2. **Mật khẩu:** Hoa$en2026!", "1. **Tài khoản:** admin\n2. **Mật khẩu:** [removed: password]"),
            ("| Tài khoản | Mật khẩu |\n|---|---|\n| admin | hoamai2020 |\n| lan | `Lan@2026` |", "| Tài khoản | Mật khẩu |\n|---|---|\n| admin | [removed: password] |\n| lan | `[removed: password]` |"),
            ("| **Mật khẩu** | hoamai2020 |", "| **Mật khẩu** | [removed: password] |"),
            ("Tài khoản admin, mật khẩu admin@123", "Tài khoản admin, mật khẩu [removed: password]"),
            ("Mã OTP: 482913", "Mã OTP: [removed: one-time code or PIN]"),
            ("Dạ mã PIN của thẻ là 4821 ạ", "Dạ mã PIN của thẻ là [removed: one-time code or PIN] ạ"),
            ("**Mã OTP:** `482913`", "**Mã OTP:** `[removed: one-time code or PIN]`"),
            ("`Mật khẩu: hoamai2020`", "`Mật khẩu: [removed: password]`"),
            ("mật khẩu \"hoamai2020\" nhé", "mật khẩu \"[removed: password]\" nhé"),
            ("mật khẩu wifi của quán là **quan2026**.", "mật khẩu wifi của quán là **[removed: password]**."),
            ("**API key:** `7f3a9c21b8d44e0fa1c2`", "**API key:** `[removed: key or token]`"),
            ("Khoá API: 7f3a9c21b8d44e0fa1c2", "Khoá API: [removed: key or token]"),
            ("mã truy cập: 7f3a9c21b8d44e0fa1c2", "mã truy cập: [removed: key or token]"),
            ("Mật khẩu (wifi): hoamai2020", "Mật khẩu (wifi): [removed: password]"),
            ("Mật khẩu:\n```\nhoamai2020\n```", "Mật khẩu:\n```\n[removed: password]\n```"),
            ("Đây là khoá API của bạn:\n\n```text\n7f3a9c21b8d44e0fa1c2\n```", "Đây là khoá API của bạn:\n\n```text\n[removed: key or token]\n```"),
        ] {
            assert_eq!(redact(text), want);
        }
    }

    #[test]
    fn what_only_looks_like_a_secret_stays() {
        let picture = format!("data:image/png;base64,iVBORw0KGgo/{}Q7ZT2KFW9XLMB4VN/{}==", "AKIA", fake("", 400));
        for text in [
            "CREATE TABLE users (\n  id INT PRIMARY KEY,\n  password VARCHAR(255) NOT NULL\n);",
            "ALTER TABLE users ADD COLUMN password NVARCHAR(64);",
            "class User(models.Model):\n    password = models.CharField(max_length=128)",
            "password: Mapped[str] = mapped_column(String(60))",
            "return ['email' => 'required|email', 'password' => 'required|string|min:8|confirmed'];",
            "const rules = { password: 'min:8' };",
            "Đổi mật khẩu:\n```\nnpm run doi-mat-khau\n```",
            "commit 3f2a9c1e5b7d8f0a1b2c3d4e5f60718293a4b5c6",
            "sha256:9f86d081884c7d659a2feaa0c55ad015a3bf4f1b2b0b822cd15d6c15b0f00a08",
            "id 550e8400-e29b-41d4-a716-446655440000",
            "\"integrity\": \"sha512-9f86d081884c7d659a2feaa0c55ad015a3bf4f1b2b0b8==\"",
            picture.as_str(),
            "Set OPENAI_API_KEY=sk-... first",
            "api_key = \"YOUR_API_KEY\"",
            "sk-xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx",
            "sk-1234567890abcdef1234567890abcdef",
            "AKIAIOSFODNN7EXAMPLE",
            "ghp_your_token_goes_here_please_now",
            "token = tokenizer.next()",
            "let token = tokens2[i];",
            "const token = getToken2(user)",
            "token: String,",
            "password: required",
            "password=os.environ[\"DB_PASS\"]",
            "password = config.password",
            "api_key=settings.OPENAI_KEY",
            "PASSWORD=$DB_PASSWORD",
            "password: ${{ secrets.DB_PASSWORD }}",
            "secret: MY_APP_SECRET_2",
            "--token <token>",
            "max_tokens=4096, token_count = 128000",
            "tokenizer: cl100k_base",
            "password_hash = \"abc\"",
            "\"password\": \"Enter your password\"",
            "pwd: C:/Users/PC/Downloads/agent1",
            "PWD=/home/user1/project",
            "password policy: at least 8 characters",
            "mật khẩu là thứ không nên chia sẻ",
            "mật khẩu đã đổi hôm 16/12/2026",
            "đổi mật khẩu là 16/12/2026",
            "the password is stored in 1Password",
            "| Trường | Yêu cầu |\n|---|---|\n| Mật khẩu | tối thiểu 8 ký tự |\n| Email | có @ |",
            "| Tên | Mật khẩu |\n|---|---|\n| admin | đã đổi |\n\nMã đơn DH20261224 đã giao.",
            "mật khẩu Windows11 có thể đặt lại trong Settings",
            "password sha256, not md5",
            "Mật khẩu cần đổi 90 ngày một lần, mật khẩu cấp2 thì 30 ngày",
            "**Mật khẩu**: tối thiểu 8 ký tự",
            "API key: lưu trong 1Password",
            "pin laptop là 5000mAh",
            "Pin: 5000 mAh, sạc 67 W",
            "Mã đơn: 482913, mã PIN gồm 4 số",
            "OTP có 6 chữ số, hết hạn sau 1200 giây",
            "Mã OTP: 123456",
            "Quên mật khẩu lan@shop.vn thì báo em",
            "bypass: abc123def456",
            "postgres://postgres:postgres@localhost:5432/dev",
            "https://user:password@example.com",
            "the file starts with -----BEGIN PRIVATE KEY-----",
            "-----BEGIN PRIVATE KEY-----\n...\n-----END PRIVATE KEY-----",
            "<div class=\"sk-estimator-doc-link-collapsed sk-toggleable\">",
            "risk-9f86d081884c7d659a2feaa0c55ad015",
            "Dự án PUNI ở C:\\Users\\PC\\Downloads\\agent, build bằng cargo build --release",
        ] {
            assert_eq!(redact(text), text);
        }
    }

    #[test]
    fn offsets_are_whole_characters_and_redacting_twice_changes_nothing() {
        let text = format!("khoá “{}” và mật khẩu: Đồng@2024… hết", fake("ghp_", 36));
        for (a, b, _) in secrets(&text) {
            assert!(text.is_char_boundary(a) && text.is_char_boundary(b) && a < b);
        }
        let once = redact(&text);
        assert_eq!(once, "khoá “[removed: GitHub token]” và mật khẩu: [removed: password]… hết");
        assert_eq!(redact(&once), once);
        assert_eq!(redact(""), "");
        // Long text without any secret does not take long.
        let long = "token of the day: the quick brown fox = jumps, password is none. ".repeat(4_000);
        let t = std::time::Instant::now();
        assert!(secrets(&long).is_empty());
        assert!(t.elapsed().as_secs() < 20, "{:?}", t.elapsed());
    }
}
