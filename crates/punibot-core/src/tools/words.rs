//! Words for finding and ranking text: lower case, accents off (so that
//! "hop dong" finds "Hợp đồng"), identifiers cut into their parts and English
//! plurals taken back.

/// A letter in lower case without its accents.
fn bare(c: char) -> char {
    if c.is_ascii() {
        return c.to_ascii_lowercase();
    }
    match c.to_lowercase().next().unwrap_or(c) {
        'à'..='å' | 'ā' | 'ă' | 'ą' | 'ạ'..='ặ' => 'a',
        'ç' | 'ć' | 'ĉ' | 'ċ' | 'č' => 'c',
        'ď' | 'đ' | 'ð' => 'd',
        'è'..='ë' | 'ē' | 'ĕ' | 'ė' | 'ę' | 'ě' | 'ẹ'..='ệ' => 'e',
        'ĝ' | 'ğ' | 'ġ' | 'ģ' => 'g',
        'ì'..='ï' | 'ĩ' | 'ī' | 'ĭ' | 'į' | 'ı' | 'ỉ'..='ị' => 'i',
        'ĺ' | 'ļ' | 'ľ' | 'ł' => 'l',
        'ñ' | 'ń' | 'ņ' | 'ň' => 'n',
        'ò'..='ö' | 'ø' | 'ō' | 'ŏ' | 'ő' | 'ơ' | 'ọ'..='ợ' => 'o',
        'ŕ' | 'ř' => 'r',
        'ś' | 'ŝ' | 'ş' | 'š' | 'ș' => 's',
        'ţ' | 'ť' | 'ț' => 't',
        'ù'..='ü' | 'ũ' | 'ū' | 'ŭ' | 'ů' | 'ű' | 'ų' | 'ư' | 'ụ'..='ự' => 'u',
        'ý' | 'ÿ' | 'ỳ'..='ỹ' => 'y',
        'ź' | 'ż' | 'ž' => 'z',
        low => low,
    }
}

/// `text` in lower case and without accents, also those written as marks of
/// their own.
pub fn fold(text: &str) -> String {
    text.chars().filter(|c| !('\u{300}'..='\u{36f}').contains(c)).map(bare).collect()
}

/// "issues" → "issue", "entries" → "entry", "boxes" → "box".
fn singular(w: &str) -> &str {
    if !w.is_ascii() || w.len() < 4 || !w.ends_with('s') || ["ss", "us", "is"].iter().any(|e| w.ends_with(e)) {
        return w;
    }
    let cut = ["sses", "xes", "ches", "shes"].iter().any(|e| w.ends_with(e));
    &w[..w.len() - if cut { 2 } else { 1 }]
}

/// The words of `text` in their order, folded. An identifier gives its parts:
/// `getUserById`, `list_files`, `parse-HTTPHeader`.
pub fn words(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    for run in text.split(|c: char| !c.is_alphanumeric() && !('\u{300}'..='\u{36f}').contains(&c)).filter(|r| !r.is_empty()) {
        let chars: Vec<char> = run.chars().collect();
        let mut from = 0;
        for i in 1..=chars.len() {
            let ends = i == chars.len()
                || chars[i].is_uppercase() && (!chars[i - 1].is_uppercase() || chars.get(i + 1).is_some_and(|n| n.is_lowercase()));
            if ends {
                let w = fold(&chars[from..i].iter().collect::<String>());
                let w = match w.strip_suffix("ies") {
                    Some(stem) if stem.len() > 2 => format!("{stem}y"),
                    _ => singular(&w).to_string(),
                };
                if !w.is_empty() {
                    out.push(w);
                }
                from = i;
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accents_and_case_do_not_matter() {
        assert_eq!(fold("Hợp đồng Đặng Thị Yến, ỹ Ữ Ặ"), "hop dong dang thi yen, y u a");
        // The same word with its marks written apart.
        assert_eq!(fold("Vie\u{302}\u{323}t"), "viet");
        assert_eq!(fold("Straße Šimůnek Łódź"), "straße simunek lodz");
    }

    #[test]
    fn identifiers_give_their_parts() {
        assert_eq!(words("mcp_github_createIssue"), ["mcp", "github", "create", "issue"]);
        assert_eq!(words("getUserById parse-HTTPHeader x2"), ["get", "user", "by", "id", "parse", "http", "header", "x2"]);
        assert_eq!(words("issues entries boxes status class files"), ["issue", "entry", "box", "status", "class", "file"]);
        assert_eq!(words("Tạo lịch họp!"), ["tao", "lich", "hop"]);
        assert!(words("  --- ").is_empty());
    }
}
