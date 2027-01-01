//! SPF/DKIM verdicts from the receiving server's `Authentication-Results`
//! header (RFC 8601), ported from nanobot: only one header from a trusted
//! authserv-id counts, comments never carry verdicts, and the authenticated
//! domain must align with the `From` domain.

use std::collections::HashSet;
use std::sync::OnceLock;

use regex::Regex;

use super::mime::is_single_mailbox;

#[derive(Debug, Clone, PartialEq)]
pub struct AuthResult {
    pub method: String,
    pub result: String,
    pub properties: Vec<(String, String)>,
}

fn re(pat: &'static str, cell: &'static OnceLock<Regex>) -> &'static Regex {
    cell.get_or_init(|| Regex::new(pat).unwrap())
}

macro_rules! regex {
    ($pat:expr) => {{
        static CELL: OnceLock<Regex> = OnceLock::new();
        re($pat, &CELL)
    }};
}

/// Normalise a configured authserv-id; `None` when invalid.
pub fn normalize_authserv_id(value: &str) -> Option<String> {
    let id = value.trim().to_lowercase();
    let id = id.trim_end_matches('.');
    regex!(r"^[a-z0-9][a-z0-9._:-]*$").is_match(id).then(|| id.to_string())
}

/// Split on top-level semicolons, dropping comments.
pub fn split_results(value: &str) -> Vec<String> {
    let mut parts = Vec::new();
    let mut cur = String::new();
    let (mut in_quote, mut depth, mut escaped) = (false, 0u32, false);
    for c in value.chars() {
        if escaped {
            if depth == 0 {
                cur.push(c);
            }
            escaped = false;
            continue;
        }
        if c == '\\' && (in_quote || depth > 0) {
            if depth == 0 {
                cur.push(c);
            }
            escaped = true;
            continue;
        }
        if depth > 0 {
            if c == '(' {
                depth += 1;
            } else if c == ')' {
                depth -= 1;
            }
            continue;
        }
        if in_quote {
            cur.push(c);
            if c == '"' {
                in_quote = false;
            }
            continue;
        }
        match c {
            '"' => {
                in_quote = true;
                cur.push(c);
            }
            '(' => {
                depth = 1;
                cur.push(' ');
            }
            ';' => parts.push(std::mem::take(&mut cur).trim().to_string()),
            _ => cur.push(c),
        }
    }
    if escaped || in_quote || depth > 0 {
        parts.push(String::new());
        return parts;
    }
    parts.push(cur.trim().to_string());
    parts
}

/// `key=value` pairs of one result; `None` when malformed.
pub fn parse_assignments(value: &str) -> Option<Vec<(String, String)>> {
    let chars: Vec<char> = value.chars().collect();
    // Where each of them stands in `value`: the rest is looked at once for every
    // pair, and must not be copied each time.
    let at: Vec<usize> = value.char_indices().map(|(at, _)| at).collect();
    let len = chars.len();
    let key_re = regex!(r"^([a-zA-Z][a-zA-Z0-9_-]*(?:\s*(?:\.\s*[a-zA-Z][a-zA-Z0-9_-]*|/\s*[0-9]+))?)\s*=");
    let mut out = Vec::new();
    let mut i = 0;
    while i < len {
        while i < len && chars[i].is_whitespace() {
            i += 1;
        }
        if i >= len {
            break;
        }
        let m = key_re.captures(&value[at[i]..])?;
        let key: String = m[1].chars().filter(|c| !c.is_whitespace()).collect();
        i += m[0].chars().count();
        while i < len && chars[i].is_whitespace() {
            i += 1;
        }
        if i >= len {
            return None;
        }
        let item = if chars[i] == '"' {
            i += 1;
            let mut v = String::new();
            let (mut escaped, mut closed) = (false, false);
            while i < len {
                let c = chars[i];
                i += 1;
                if escaped {
                    v.push(c);
                    escaped = false;
                } else if c == '\\' {
                    escaped = true;
                } else if c == '"' {
                    closed = true;
                    break;
                } else {
                    v.push(c);
                }
            }
            if !closed || escaped {
                return None;
            }
            let lk = key.to_lowercase();
            if i < len && chars[i] == '@' && (lk == "smtp.mailfrom" || lk == "header.i") {
                let start = i;
                while i < len && !chars[i].is_whitespace() {
                    i += 1;
                }
                let suffix: String = chars[start..i].iter().collect();
                if !regex!(r"^@[a-zA-Z0-9][a-zA-Z0-9.-]*$").is_match(&suffix) {
                    return None;
                }
                v.push_str(&suffix);
            }
            if i < len && !chars[i].is_whitespace() {
                return None;
            }
            v
        } else {
            let start = i;
            while i < len && !chars[i].is_whitespace() {
                i += 1;
            }
            chars[start..i].iter().collect()
        };
        if item.is_empty() && !key.eq_ignore_ascii_case("reason") {
            return None;
        }
        out.push((key, item));
    }
    (!out.is_empty()).then_some(out)
}

/// Longer than any header a mail server writes about one mail.
const MAX_HEADER: usize = 64 * 1024;

/// What one of the `trusted` servers has found; `None` for the header of
/// anybody else, which may say and be as long as its writer likes. A trusted
/// one that is malformed or too long has no results, but it is there: it
/// counts against duplicates.
pub fn parse_header(value: &str, trusted: &[String]) -> Option<Vec<AuthResult>> {
    let parts = split_results(&value[..value.floor_char_boundary(MAX_HEADER)]);
    let first = parts.first()?;
    let token = first.split_whitespace().next()?;
    let id = token.trim_matches('"').to_lowercase();
    let id = id.trim_end_matches('.').to_string();
    if !trusted.contains(&id) {
        return None;
    }
    let none = Some(Vec::new());
    if value.len() > MAX_HEADER || parts.len() < 2 || !regex!(r#"^(?:"[a-zA-Z0-9][a-zA-Z0-9._:-]*"|[a-zA-Z0-9][a-zA-Z0-9._:-]*)(?:\s+1)?$"#).is_match(first) {
        return none;
    }
    let mut results = Vec::new();
    for part in &parts[1..] {
        let Some(a) = parse_assignments(part) else { return none };
        let (method_key, result) = &a[0];
        let method = method_key.to_lowercase().split('/').next().unwrap_or("").to_string();
        if method.is_empty() || method.contains('.') || !regex!(r"^[a-zA-Z][a-zA-Z0-9_-]*$").is_match(result) {
            return none;
        }
        let keys: Vec<String> = a[1..].iter().map(|(k, _)| k.to_lowercase()).collect();
        let unique: HashSet<&String> = keys.iter().collect();
        if unique.len() != keys.len() || keys.iter().any(|k| !k.contains('.') && k != "reason") {
            return none;
        }
        let properties = a[1..].iter().filter(|(k, _)| k.contains('.')).map(|(k, v)| (k.to_lowercase(), v.clone())).collect();
        results.push(AuthResult { method, result: result.to_lowercase(), properties });
    }
    Some(results)
}

fn punycode(input: &[char]) -> Option<String> {
    const BASE: u32 = 36;
    const TMIN: u32 = 1;
    const TMAX: u32 = 26;
    let adapt = |delta: u32, points: u32, first: bool| {
        let mut d = if first { delta / 700 } else { delta / 2 };
        d += d / points;
        let mut k = 0;
        while d > ((BASE - TMIN) * TMAX) / 2 {
            d /= BASE - TMIN;
            k += BASE;
        }
        k + (BASE - TMIN + 1) * d / (d + 38)
    };
    let digit = |d: u32| if d < 26 { (b'a' + d as u8) as char } else { (b'0' + (d - 26) as u8) as char };
    let mut out: String = input.iter().filter(|c| c.is_ascii()).collect();
    let b = out.len() as u32;
    let mut h = b;
    if b > 0 {
        out.push('-');
    }
    let (mut n, mut delta, mut bias) = (128u32, 0u32, 72u32);
    while (h as usize) < input.len() {
        let m = input.iter().map(|&c| c as u32).filter(|&c| c >= n).min()?;
        delta = delta.checked_add((m - n).checked_mul(h + 1)?)?;
        n = m;
        for &c in input {
            let c = c as u32;
            if c < n {
                delta = delta.checked_add(1)?;
            }
            if c == n {
                let mut q = delta;
                let mut k = BASE;
                loop {
                    let t = if k <= bias { TMIN } else if k >= bias + TMAX { TMAX } else { k - bias };
                    if q < t {
                        break;
                    }
                    out.push(digit(t + (q - t) % (BASE - t)));
                    q = (q - t) / (BASE - t);
                    k += BASE;
                }
                out.push(digit(q));
                bias = adapt(delta, h + 1, h == b);
                delta = 0;
                h += 1;
            }
        }
        delta += 1;
        n += 1;
    }
    Some(out)
}

/// The ASCII domain of an address or domain; "" when invalid. Non-ASCII
/// labels become `xn--` labels; characters IDNA would remap (ß, ς, joiners,
/// combining marks, upper case) are refused rather than merged.
pub fn address_domain(value: &str) -> String {
    let c = value.trim().trim_matches(['<', '>']).trim_end_matches('.');
    let c = c.rsplit_once('@').map(|(_, d)| d).unwrap_or(c);
    let c = c.to_lowercase();
    let c = c.trim_end_matches('.');
    if c.is_empty() || c.chars().any(char::is_whitespace) {
        return String::new();
    }
    let mut labels = Vec::new();
    for label in c.split('.') {
        if label.is_ascii() {
            labels.push(label.to_string());
            continue;
        }
        let chars: Vec<char> = label.chars().collect();
        // (Punycode has at least one character for each, and a label 63 at most.)
        if chars.len() > 63 {
            return String::new();
        }
        let ok = chars.iter().all(|&ch| (ch.is_alphanumeric() && ch.to_lowercase().eq([ch]) || ch == '-') && !"ßς".contains(ch));
        match punycode(&chars).filter(|_| ok) {
            Some(p) => labels.push(format!("xn--{p}")),
            None => return String::new(),
        }
    }
    let d = labels.join(".");
    let label_re = regex!(r"^[a-z0-9](?:[a-z0-9-]{0,61}[a-z0-9])?$");
    if d.len() > 253 || !labels.iter().all(|l| label_re.is_match(l)) {
        return String::new();
    }
    d
}

pub fn domains_align(auth: &str, sender: &str) -> bool {
    !auth.is_empty() && !sender.is_empty() && (auth == sender || auth.ends_with(&format!(".{sender}")) || sender.ends_with(&format!(".{auth}")))
}

fn has_aligned(results: &[AuthResult], method: &str, property: &str, sender_domain: &str) -> bool {
    results.iter().filter(|r| r.method == method && r.result == "pass").any(|r| {
        let get = |k: &str| r.properties.iter().rev().find(|(key, _)| key == k).map(|(_, v)| v.clone());
        let mut value = get(property).unwrap_or_default();
        if method == "dkim" {
            match get(property) {
                None => {
                    value = get("header.i").unwrap_or_default();
                    if !value.contains('@') {
                        return false;
                    }
                }
                Some(v) if v.contains(['@', '<', '>']) => return false,
                Some(_) => {}
            }
        }
        domains_align(&address_domain(&value), sender_domain)
    })
}

/// (spf pass, dkim pass) for `sender`, from raw header values.
pub fn check(from_headers: &[&str], ar_headers: &[&str], sender: &str, trusted: &[String]) -> (bool, bool) {
    if from_headers.len() != 1 || !is_single_mailbox(from_headers[0]) {
        return (false, false);
    }
    let sender_domain = address_domain(sender);
    if sender_domain.is_empty() || trusted.is_empty() {
        return (false, false);
    }
    let mine: Vec<Vec<AuthResult>> = ar_headers.iter().filter_map(|h| parse_header(h, trusted)).collect();
    if mine.len() != 1 {
        return (false, false);
    }
    (has_aligned(&mine[0], "spf", "smtp.mailfrom", &sender_domain), has_aligned(&mine[0], "dkim", "header.d", &sender_domain))
}

#[cfg(test)]
mod tests {
    use super::*;

    const PASS: &str = "mx.receiver.example; spf=pass smtp.mailfrom=alice@example.com; dkim=pass header.d=example.com";

    fn both(headers: &[&str]) -> bool {
        check(&["alice@example.com"], headers, "alice@example.com", &["mx.receiver.example".to_string()]) == (true, true)
    }

    #[test]
    fn untrusted_or_ambiguous_results_are_rejected() {
        let b64 = format!("=?utf-8?b?{}?=", base64::Engine::encode(&base64::engine::general_purpose::STANDARD, PASS));
        let cases: Vec<Vec<String>> = vec![
            vec![PASS.replace("mx.receiver.example", "mx.attacker.example")],
            vec!["mx.receiver.example; none".into(), PASS.into()],
            vec![PASS.into(), "mx.receiver.example; none".into()],
            vec![PASS.into(), "mx.receiver.example; spf=fail (unterminated".into()],
            vec!["mx.receiver.example; dkim=fail reason=\"unterminated".into(), PASS.into()],
            vec!["mx.receiver.example; malformed".into(), PASS.into()],
            vec!["mx.receiver.example".into(), PASS.into()],
            vec![PASS.replace("smtp.mailfrom=alice@example.com", "smtp.mailfrom=attacker.example smtp.mailfrom=example.com")],
            vec![format!("{PASS} header.d=attacker.example")],
            vec![b64],
            vec![PASS.replace("mx.receiver.example", "=?utf-8?q?mx.receiver.example?=")],
            vec!["mx.receiver.example; spf=fail (spf=pass); dkim=fail reason=\"dkim=pass\"".into()],
            vec![PASS.replace("spf=pass", "spf=pass reason=\"comment\"smtp.mailfrom=attacker.example")],
            vec![PASS.replace("header.d=example.com", "header.d=attacker.example header.i=@example.com")],
            vec![PASS.replace("header.d=example.com", "header.d=attacker@example.com")],
            vec!["mx.receiver.example; spf=pass smtp.mailfrom=attacker.example; dkim=pass header.d=attacker.example; dmarc=fail header.from=example.com".into()],
            vec![],
        ];
        for c in cases {
            let refs: Vec<&str> = c.iter().map(String::as_str).collect();
            assert!(!both(&refs), "accepted: {c:?}");
        }
        // Repeated or ambiguous From headers.
        let t = ["mx.receiver.example".to_string()];
        assert_eq!(check(&["alice@example.com", "alice@example.com"], &[PASS], "alice@example.com", &t), (false, false));
        assert_eq!(check(&["alice@example.com, mallory@attacker.example"], &[PASS], "alice@example.com", &t), (false, false));
        assert_eq!(check(&["alice@example.com <mallory@attacker.example>"], &[PASS], "mallory@attacker.example", &t), (false, false));
        assert_eq!(check(&["alice@example.com"], &[PASS], "alice@example.com", &[]), (false, false));
    }

    #[test]
    fn legitimate_results_are_accepted() {
        let cases = [
            PASS.to_string(),
            PASS.replace("header.d=example.com", "header.i=@example.com header.s=selector header.b=abc"),
            PASS.replace("mx.receiver.example", "\"MX.Receiver.Example.\" 1"),
            PASS.replace("; ", ";\r\n\t"),
            PASS.replace("spf=pass", "spf/1 = PASS reason=\"\" (nested (comment))"),
            PASS.replace("header.d=example.com", "header (comment) . d = \"EXAMPLE.COM.\""),
            format!("{PASS}; dkim=fail header.d=attacker.example"),
            PASS.replace("smtp.mailfrom=alice@example.com", "smtp.mailfrom=\"bounce token\"@example.com"),
            PASS.replace("header.d=example.com", "header.i=\"alice smith\"@example.com"),
            "mx.receiver.example; spf=pass smtp.mailfrom=bounce.mail.example.com; dkim=pass header.d=mail.example.com".into(),
        ];
        for c in cases {
            assert!(both(&[&c]), "rejected: {c}");
        }
        let t = ["mx.google.com".to_string()];
        let one = |h: &str| check(&["alice@example.com"], &[h], "alice@example.com", &t);
        assert_eq!(one("mx.google.com; spf=pass smtp.mailfrom=example.com; dkim=fail"), (true, false));
        assert_eq!(one("mx.google.com; spf=fail smtp.mailfrom=example.com; dkim=pass header.d=example.com"), (false, true));
        assert_eq!(check(&["=?utf-8?b?5byg5LiJ?= <alice@example.com>"], &[PASS], "alice@example.com", &["mx.receiver.example".into()]), (true, true));
    }

    /// Whoever sends a mail writes its headers. Reading a long one takes as much
    /// longer as it is longer, not the square of that: it holds one of the two
    /// threads PUNI has.
    #[test]
    fn long_headers_do_not_hold_a_thread() {
        fn soon<T>(what: &str, work: impl FnOnce() -> T) -> T {
            let begun = std::time::Instant::now();
            let done = work();
            assert!(begun.elapsed().as_secs() < 4, "{what}: {:?}", begun.elapsed());
            done
        }
        let stranger = format!("x; {}", "a=b ".repeat(25_000));
        assert!(soon("a header of nobody we know", || both(&[&stranger, PASS])));
        let pairs = format!("{}z={}", "a=b ".repeat(3_000), "é".repeat(400_000));
        let read = soon("many pairs", || parse_assignments(&pairs)).unwrap();
        assert_eq!((read.len(), read[3_000].1.chars().count()), (3_001, 400_000));
        let label: String = ('\u{4e00}'..'\u{9000}').collect();
        assert_eq!(soon("a long name", || address_domain(&format!("a@{label}.example"))), "");

        // (Cut in the middle of a letter.)
        assert!(both(&[&format!("x; {}", "é".repeat(50_000)), PASS]));
        // A mail with many signatures is judged as before.
        assert!(both(&[&format!("{PASS}{}", "; dkim=fail header.d=other.example".repeat(300))]));
        // A trusted server's header that is too long proves nothing, and is no
        // reason to believe another one that bears its name.
        let long = format!("{PASS}; dkim=fail header.d={}", "x".repeat(MAX_HEADER));
        assert!(!both(&[&long]));
        assert!(!both(&[&long, PASS]));
    }

    #[test]
    fn idn_domains_are_not_merged() {
        assert_eq!(address_domain("alice@faß.de"), "");
        assert_eq!(address_domain("alice@xn--fa-hia.de"), "xn--fa-hia.de");
        assert_eq!(address_domain("alice@bücher.example"), "xn--bcher-kva.example");
        assert_eq!(address_domain("<Alice@Example.COM.>"), "example.com");
        assert_eq!(address_domain("a@b..c"), "");
        assert_eq!(normalize_authserv_id(" MX.Example.COM. ").as_deref(), Some("mx.example.com"));
        assert_eq!(normalize_authserv_id("*.example.com"), None);
    }
}
