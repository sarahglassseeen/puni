//! Web pages as Markdown: what a reader of the page would read, and nothing
//! else. The HTML is read into a tree the way browsers do (also when it is
//! badly written), what is hidden, navigation, banners and share buttons is
//! taken out, the part with the content is found, and headings, lists, tables,
//! code and links are written down.
//!
//! When in doubt something stays: a line too much costs a few tokens, a missing
//! one gives a wrong answer.

use regex::Regex;
use reqwest::Url;
use serde_json::Value;
use std::borrow::Cow;
use std::cell::Cell;
use std::collections::HashMap;
use std::sync::LazyLock;

use super::words::words;

/// Elements nested deeper than this are read as if they stood in this depth.
const MAX_DEPTH: usize = 120;

// -------------------------------------------------------------- entities

/// Names of U+00A0 to U+00FF in their order.
const LATIN: &str = "nbsp iexcl cent pound curren yen brvbar sect uml copy ordf laquo not shy reg macr deg plusmn sup2 sup3 acute micro para middot cedil sup1 ordm raquo frac14 frac12 frac34 iquest \
    Agrave Aacute Acirc Atilde Auml Aring AElig Ccedil Egrave Eacute Ecirc Euml Igrave Iacute Icirc Iuml ETH Ntilde Ograve Oacute Ocirc Otilde Ouml times Oslash Ugrave Uacute Ucirc Uuml Yacute THORN szlig \
    agrave aacute acirc atilde auml aring aelig ccedil egrave eacute ecirc euml igrave iacute icirc iuml eth ntilde ograve oacute ocirc otilde ouml divide oslash ugrave uacute ucirc uuml yacute thorn yuml";
/// Names of U+0391 to U+03C9 (`-`: none).
const GREEK: &str = "Alpha Beta Gamma Delta Epsilon Zeta Eta Theta Iota Kappa Lambda Mu Nu Xi Omicron Pi Rho - Sigma Tau Upsilon Phi Chi Psi Omega - - - - - - - \
    alpha beta gamma delta epsilon zeta eta theta iota kappa lambda mu nu xi omicron pi rho sigmaf sigma tau upsilon phi chi psi omega";
const SIGNS: &[(&str, char)] = &[
    ("amp", '&'), ("lt", '<'), ("gt", '>'), ("quot", '"'), ("apos", '\''), ("ndash", '–'), ("mdash", '—'), ("lsquo", '‘'), ("rsquo", '’'), ("sbquo", '‚'), ("ldquo", '“'), ("rdquo", '”'), ("bdquo", '„'),
    ("dagger", '†'), ("Dagger", '‡'), ("bull", '•'), ("hellip", '…'), ("permil", '‰'), ("prime", '′'), ("Prime", '″'), ("lsaquo", '‹'), ("rsaquo", '›'), ("euro", '€'), ("trade", '™'), ("larr", '←'),
    ("uarr", '↑'), ("rarr", '→'), ("darr", '↓'), ("harr", '↔'), ("lArr", '⇐'), ("rArr", '⇒'), ("hArr", '⇔'), ("forall", '∀'), ("part", '∂'), ("exist", '∃'), ("empty", '∅'), ("nabla", '∇'), ("isin", '∈'),
    ("notin", '∉'), ("ni", '∋'), ("prod", '∏'), ("sum", '∑'), ("minus", '−'), ("lowast", '∗'), ("radic", '√'), ("prop", '∝'), ("infin", '∞'), ("ang", '∠'), ("and", '∧'), ("or", '∨'), ("cap", '∩'), ("cup", '∪'),
    ("int", '∫'), ("there4", '∴'), ("sim", '∼'), ("cong", '≅'), ("asymp", '≈'), ("ne", '≠'), ("equiv", '≡'), ("le", '≤'), ("ge", '≥'), ("sub", '⊂'), ("sup", '⊃'), ("sube", '⊆'), ("supe", '⊇'), ("oplus", '⊕'),
    ("otimes", '⊗'), ("perp", '⊥'), ("sdot", '⋅'), ("lceil", '⌈'), ("rceil", '⌉'), ("lfloor", '⌊'), ("rfloor", '⌋'), ("loz", '◊'), ("spades", '♠'), ("clubs", '♣'), ("hearts", '♥'), ("diams", '♦'),
    ("OElig", 'Œ'), ("oelig", 'œ'), ("Scaron", 'Š'), ("scaron", 'š'), ("Yuml", 'Ÿ'), ("fnof", 'ƒ'), ("circ", 'ˆ'), ("tilde", '˜'), ("ensp", ' '), ("emsp", ' '), ("thinsp", ' '), ("zwnj", '\u{200c}'),
    ("zwj", '\u{200d}'), ("lrm", '\u{200e}'), ("rlm", '\u{200f}'), ("ZeroWidthSpace", '\u{200b}'), ("check", '✓'), ("star", '☆'), ("starf", '★'), ("lsqb", '['), ("lbrack", '['), ("rsqb", ']'), ("rbrack", ']'),
    ("lcub", '{'), ("lbrace", '{'), ("rcub", '}'), ("rbrace", '}'), ("lpar", '('), ("rpar", ')'), ("num", '#'), ("percnt", '%'), ("comma", ','), ("period", '.'), ("colon", ':'), ("semi", ';'), ("sol", '/'),
    ("bsol", '\\'), ("lowbar", '_'), ("grave", '`'), ("verbar", '|'), ("vert", '|'), ("equals", '='), ("plus", '+'), ("ast", '*'), ("excl", '!'), ("quest", '?'), ("commat", '@'), ("dollar", '$'), ("Tab", '\t'),
    ("NewLine", '\n'), ("Abreve", 'Ă'), ("abreve", 'ă'), ("Dstrok", 'Đ'), ("dstrok", 'đ'), ("Itilde", 'Ĩ'), ("itilde", 'ĩ'), ("Utilde", 'Ũ'), ("utilde", 'ũ'),
];
/// What Windows-1252 has at 0x80 to 0x9F; pages write `&#146;` for an apostrophe.
const WINDOWS: &str = "€\u{81}‚ƒ„…†‡ˆ‰Š‹Œ\u{8d}Ž\u{8f}\u{90}‘’“”•–—˜™š›œ\u{9d}žŸ";

fn named(name: &str) -> Option<char> {
    if name == "nbsp" {
        return Some(' ');
    }
    let at = |list: &str, first: u32| list.split_ascii_whitespace().position(|n| n == name).and_then(|i| char::from_u32(first + i as u32));
    SIGNS.iter().find(|(n, _)| *n == name).map(|(_, c)| *c).or_else(|| at(LATIN, 0xa0)).or_else(|| at(GREEK, 0x391))
}

fn numbered(digits: &str) -> Option<char> {
    let n = match digits.strip_prefix(['x', 'X']) {
        Some(hex) => u32::from_str_radix(hex, 16).ok()?,
        None => digits.parse().ok()?,
    };
    Some(match n {
        0xa0 => ' ',
        0x80..=0x9f => WINDOWS.chars().nth(n as usize - 0x80)?,
        _ => char::from_u32(n).filter(|c| *c != '\0').unwrap_or('\u{fffd}'),
    })
}

fn entities(s: &str) -> Cow<'_, str> {
    if !s.contains('&') {
        return Cow::Borrowed(s);
    }
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(i) = rest.find('&') {
        out.push_str(&rest[..i]);
        let body = &rest[i + 1..];
        let len = body.bytes().take(32).take_while(|b| b.is_ascii_alphanumeric() || *b == b'#').count();
        let (name, behind) = body.split_at(len);
        let closed = behind.starts_with(';');
        let hit = match name.strip_prefix('#') {
            Some(digits) => numbered(digits),
            None if closed => named(name),
            // Old pages forget the semicolon; `?a=1&copy=2` is something else.
            None if matches!(name, "nbsp" | "amp" | "lt" | "gt" | "quot" | "copy" | "reg") && !behind.starts_with('=') => named(name),
            None => None,
        };
        match hit {
            Some(c) => {
                out.push(c);
                rest = &behind[closed as usize..];
            }
            None => {
                out.push('&');
                rest = body;
            }
        }
    }
    out.push_str(rest);
    Cow::Owned(out)
}

/// `&amp;`, `&#8211;`, `&eacute;` as characters.
pub fn decode_entities(s: &str) -> String {
    entities(s).into_owned()
}

// ------------------------------------------------------------------ tree

/// Length of the tag `s` begins with. A `>` inside a quoted value does not end it.
fn tag_len(s: &str) -> usize {
    let b = s.as_bytes();
    let space = |i: usize| b.get(i).is_some_and(u8::is_ascii_whitespace);
    let mut i = 1;
    while i < b.len() && b[i] != b'>' && b[i] != b'/' && !space(i) || i == 1 && b.get(1) == Some(&b'/') {
        i += 1;
    }
    loop {
        while space(i) || b.get(i) == Some(&b'/') {
            i += 1;
        }
        match b.get(i) {
            None => return b.len(),
            Some(b'>') => return i + 1,
            Some(_) => i += 1,
        }
        while i < b.len() && !matches!(b[i], b'=' | b'>' | b'/') && !space(i) {
            i += 1;
        }
        let mut j = i;
        while space(j) {
            j += 1;
        }
        if b.get(j) != Some(&b'=') {
            continue;
        }
        j += 1;
        while space(j) {
            j += 1;
        }
        match b.get(j) {
            Some(q @ (b'"' | b'\'')) => match b[j + 1..].iter().position(|c| c == q) {
                Some(n) => i = j + n + 2,
                // The quote never closes: the tag ends where it can.
                None => return b[j..].iter().position(|c| *c == b'>').map_or(b.len(), |n| j + n + 1),
            },
            _ => {
                i = j;
                while i < b.len() && b[i] != b'>' && !space(i) {
                    i += 1;
                }
            }
        }
    }
}

/// The value of an attribute (`attrs`: a tag behind its name).
fn attribute<'a>(attrs: &'a str, name: &str) -> Option<Cow<'a, str>> {
    let mut rest = attrs;
    loop {
        rest = rest.trim_start_matches(|c: char| c.is_ascii_whitespace() || c == '/');
        let first = rest.chars().next()?;
        let len = first.len_utf8() + rest[first.len_utf8()..].find(|c: char| c.is_ascii_whitespace() || matches!(c, '=' | '/' | '>')).unwrap_or(rest.len() - first.len_utf8());
        let key = &rest[..len];
        rest = rest[len..].trim_start();
        let mut value = "";
        if let Some(v) = rest.strip_prefix('=') {
            let v = v.trim_start();
            let quote = v.chars().next().filter(|c| matches!(c, '"' | '\''));
            let v = if quote.is_some() { &v[1..] } else { v };
            let end = match quote {
                Some(q) => v.find(q),
                None => v.find(|c: char| c.is_ascii_whitespace()),
            }
            .unwrap_or(v.len());
            value = &v[..end];
            rest = &v[(end + quote.is_some() as usize).min(v.len())..];
        }
        if key.eq_ignore_ascii_case(name) {
            return Some(entities(value));
        }
    }
}

enum What<'a> {
    Text(&'a str),
    /// The inside of `<script>`, `<style>`, `<math>` …: not read as HTML.
    Raw(&'a str),
    Tag { name: Cow<'a, str>, attrs: &'a str },
}

struct Node<'a> {
    what: What<'a>,
    parent: usize,
    first: usize,
    last: usize,
    next: usize,
}

/// No node.
const NONE: usize = usize::MAX;

struct Tree<'a> {
    nodes: Vec<Node<'a>>,
}

fn is_void(name: &str) -> bool {
    matches!(name, "area" | "base" | "br" | "col" | "embed" | "hr" | "img" | "input" | "link" | "meta" | "param" | "source" | "track" | "wbr" | "keygen")
}

fn is_heading(name: &str) -> bool {
    matches!(name, "h1" | "h2" | "h3" | "h4" | "h5" | "h6")
}

fn is_block(name: &str) -> bool {
    is_heading(name)
        || matches!(
            name,
            "address" | "article" | "aside" | "blockquote" | "body" | "caption" | "center" | "dd" | "details" | "dialog" | "dir" | "div" | "dl" | "dt" | "fieldset" | "figcaption" | "figure" | "footer" | "form"
                | "header" | "hgroup" | "hr" | "html" | "legend" | "li" | "listing" | "main" | "menu" | "nav" | "ol" | "p" | "pre" | "search" | "section" | "summary" | "table" | "tbody" | "td" | "tfoot" | "th"
                | "thead" | "tr" | "ul" | "xmp"
        )
}

/// Where the end tag of a raw element stands whose inside begins at `from`. When it
/// has none: which tags of its kind further on have one (an `<svg>` may hold others),
/// by where they begin, and where that stands.
fn raw_end(html: &str, mut from: usize, name: &str) -> Result<usize, HashMap<usize, usize>> {
    let (mut open, mut ended) = (Vec::new(), HashMap::new());
    while let Some(i) = html[from..].find('<').map(|i| from + i) {
        let b = &html.as_bytes()[i + 1..];
        let (close, word) = match b.strip_prefix(b"/") {
            Some(w) => (true, w),
            None => (false, b),
        };
        let hit = word.len() >= name.len() && word[..name.len()].eq_ignore_ascii_case(name.as_bytes()) && word.get(name.len()).is_none_or(|c| matches!(c, b'>' | b'/') || c.is_ascii_whitespace());
        if hit && close {
            match open.pop() {
                Some(at) => ended.insert(at, i),
                None => return Ok(i),
            };
        } else if hit && matches!(name, "svg" | "math") {
            open.push(i);
        }
        from = i + 1;
    }
    Err(ended)
}

impl<'a> Tree<'a> {
    fn add(&mut self, parent: usize, what: What<'a>) -> usize {
        let at = self.nodes.len();
        self.nodes.push(Node { what, parent, first: NONE, last: NONE, next: NONE });
        match self.nodes[parent].last {
            NONE => self.nodes[parent].first = at,
            last => self.nodes[last].next = at,
        }
        self.nodes[parent].last = at;
        at
    }

    /// The tag's name, "" for text.
    fn name(&self, at: usize) -> &str {
        match &self.nodes[at].what {
            What::Tag { name, .. } => name,
            _ => "",
        }
    }

    fn attr(&self, at: usize, key: &str) -> Option<Cow<'a, str>> {
        match self.nodes[at].what {
            What::Tag { attrs, .. } if !attrs.is_empty() => attribute(attrs, key),
            _ => None,
        }
    }

    fn kids(&self, at: usize) -> impl Iterator<Item = usize> + '_ {
        let mut k = self.nodes[at].first;
        std::iter::from_fn(move || {
            let now = k;
            (now != NONE).then(|| {
                k = self.nodes[now].next;
                now
            })
        })
    }

    /// `at` and what it stands in, from the inside out.
    fn up(&self, at: usize) -> impl Iterator<Item = usize> + '_ {
        let mut n = at;
        std::iter::from_fn(move || {
            let now = n;
            (now != NONE).then(|| {
                n = self.nodes[now].parent;
                now
            })
        })
    }

    fn parse(html: &'a str) -> Tree<'a> {
        let mut t = Tree { nodes: vec![Node { what: What::Tag { name: "".into(), attrs: "" }, parent: NONE, first: NONE, last: NONE, next: NONE }] };
        let mut open = vec![0usize];
        // Elements that are not opened because they stand too deep.
        let mut over = 0usize;
        // What `raw_end` has found for a name once one had no end. The page is not
        // searched for that name again: a million of them would take hours.
        let mut searched: HashMap<String, HashMap<usize, usize>> = HashMap::new();
        let mut at = 0;
        while at < html.len() {
            let rest = &html[at..];
            let top = open[open.len() - 1];
            let lt = rest.find('<').unwrap_or(rest.len());
            if lt > 0 {
                let text = &rest[..lt];
                let to = if text.trim().is_empty() { top } else { t.cell_for(&mut open) };
                t.add(to, What::Text(text));
                at += lt;
                continue;
            }
            let b = rest.as_bytes();
            match b.get(1) {
                Some(b'!') if rest.starts_with("<!--") => {
                    let r = &rest[4..];
                    at += if r.starts_with('>') { 5 } else if r.starts_with("->") { 6 } else { r.find("-->").map_or(rest.len(), |e| e + 7) };
                }
                Some(b'!') if rest.starts_with("<![CDATA[") => {
                    let end = rest.find("]]>").unwrap_or(rest.len());
                    t.add(top, What::Text(&rest[9..end.max(9)]));
                    at += (end + 3).min(rest.len());
                }
                Some(b'/') if b.get(2).is_some_and(u8::is_ascii_alphabetic) => {
                    let len = tag_len(rest);
                    let name = rest[2..].split(|c: char| c == '>' || c == '/' || c.is_ascii_whitespace()).next().unwrap_or("").to_ascii_lowercase();
                    at += len;
                    if name == "br" {
                        t.add(top, What::Tag { name: "br".into(), attrs: "" });
                    } else if over > 0 {
                        over -= 1;
                    } else {
                        t.close(&mut open, &name);
                    }
                }
                Some(b'!' | b'?' | b'/') => at += rest.find('>').map_or(rest.len(), |e| e + 1),
                Some(c) if c.is_ascii_alphabetic() => {
                    let len = tag_len(rest);
                    let inside = rest[1..len].trim_end_matches('>');
                    let n = inside.find(|c: char| c == '/' || c == '>' || c.is_ascii_whitespace()).unwrap_or(inside.len());
                    let name = if inside[..n].bytes().any(|b| b.is_ascii_uppercase()) { Cow::Owned(inside[..n].to_ascii_lowercase()) } else { Cow::Borrowed(&inside[..n]) };
                    let attrs = &inside[n..];
                    at += len;
                    let before = open.len();
                    t.make_room(&mut open, &name);
                    if open.len() < before {
                        over = 0;
                    }
                    let in_table = matches!(t.name(open[open.len() - 1]), "table" | "thead" | "tbody" | "tfoot" | "tr");
                    let top = match name.as_ref() {
                        // Forms around table rows count for nothing.
                        "form" if in_table => continue,
                        "td" | "th" if in_table => t.row_for(&mut open),
                        "caption" | "colgroup" | "col" | "thead" | "tbody" | "tfoot" | "tr" | "script" | "style" | "template" | "noscript" | "input" => open[open.len() - 1],
                        _ => t.cell_for(&mut open),
                    };
                    let raw = matches!(name.as_ref(), "script" | "style" | "title" | "textarea" | "iframe" | "noembed" | "noframes" | "xmp" | "svg" | "math");
                    let node = t.add(top, What::Tag { name: name.clone(), attrs });
                    if raw {
                        let inside = &html[at..];
                        let end = match searched.get(&*name) {
                            Some(ends) => ends.get(&(at - len)).copied(),
                            None => raw_end(html, at, &name).map_err(|ends| searched.insert(name.to_string(), ends)).ok(),
                        };
                        // (In front of `at`: it stands in a value of the tag itself.)
                        let (end, next) = match end.and_then(|e| e.checked_sub(at)) {
                            Some(e) => (e, e + tag_len(&inside[e..])),
                            // A script that never ends takes the rest with it, as in a browser; nothing else does.
                            None if name == "script" || name == "style" => (inside.len(), inside.len()),
                            None => (0, 0),
                        };
                        let text = &inside[..end];
                        t.add(node, if matches!(name.as_ref(), "title" | "xmp") { What::Text(text) } else { What::Raw(text) });
                        at += next;
                    } else if !is_void(&name) {
                        if open.len() < MAX_DEPTH {
                            open.push(node);
                        } else {
                            over += 1;
                        }
                    }
                }
                _ => {
                    t.add(top, What::Text("<"));
                    at += 1;
                }
            }
        }
        t
    }

    /// The row a cell goes into, made up when the page has left it out.
    fn row_for(&mut self, open: &mut Vec<usize>) -> usize {
        let top = open[open.len() - 1];
        if self.name(top) == "tr" {
            return top;
        }
        let row = self.add(top, What::Tag { name: "tr".into(), attrs: "" });
        if open.len() < MAX_DEPTH {
            open.push(row);
        }
        row
    }

    /// Where text and other content go: a table takes it only in a cell.
    fn cell_for(&mut self, open: &mut Vec<usize>) -> usize {
        let top = open[open.len() - 1];
        if !matches!(self.name(top), "table" | "thead" | "tbody" | "tfoot" | "tr") {
            return top;
        }
        let row = self.row_for(open);
        let cell = self.add(row, What::Tag { name: "td".into(), attrs: "" });
        if open.len() < MAX_DEPTH {
            open.push(cell);
        }
        cell
    }

    /// Closes the nearest open element with one of these names, unless one of `stop` stands before it.
    fn close_one(&self, open: &mut Vec<usize>, names: &[&str], stop: &[&str]) {
        for i in (1..open.len()).rev() {
            let n = self.name(open[i]);
            if names.contains(&n) {
                open.truncate(i);
                return;
            }
            if stop.contains(&n) {
                return;
            }
        }
    }

    /// End tags that pages leave out: a new `<li>` ends the one before.
    fn make_room(&self, open: &mut Vec<usize>, name: &str) {
        const CELL: [&str; 4] = ["table", "td", "th", "button"];
        if self.name(open[open.len() - 1]) == "head" && !matches!(name, "title" | "meta" | "link" | "script" | "style" | "base" | "noscript" | "template") {
            open.pop();
        }
        match name {
            "li" => self.close_one(open, &["li"], &["ul", "ol", "menu", "dir", "table", "td", "th", "dl", "blockquote", "section", "article"]),
            "dt" | "dd" => self.close_one(open, &["dt", "dd"], &["dl", "ul", "ol", "table", "td", "th", "blockquote", "section", "article"]),
            "tr" => self.close_one(open, &["tr"], &["table"]),
            "td" | "th" => self.close_one(open, &["td", "th"], &["tr", "table"]),
            "thead" | "tbody" | "tfoot" => self.close_one(open, &["thead", "tbody", "tfoot"], &["table"]),
            "option" => self.close_one(open, &["option"], &["select"]),
            "a" => self.close_one(open, &["a"], &["table", "td", "th", "li", "div", "p", "section", "article"]),
            "body" => {
                if let Some(i) = open.iter().position(|n| self.name(*n) == "head") {
                    open.truncate(i);
                }
            }
            _ if is_heading(name) && is_heading(self.name(open[open.len() - 1])) => {
                open.pop();
            }
            _ => {}
        }
        if is_block(name) {
            self.close_one(open, &["p"], &CELL);
        }
    }

    fn close(&self, open: &mut Vec<usize>, name: &str) {
        // What follows still belongs to the page.
        if matches!(name, "body" | "html") {
            return;
        }
        let of_table = matches!(name, "table" | "thead" | "tbody" | "tfoot" | "tr" | "td" | "th");
        for i in (1..open.len()).rev() {
            let n = self.name(open[i]);
            if n == name {
                open.truncate(i);
                return;
            }
            // `</b>` without its `<b>` ends nothing, and a stray `</div>` in a cell not the table.
            let wall = n == "table" && name != "table" || !of_table && matches!(n, "td" | "th") || !is_block(name) && is_block(n) && name != "a" || n == "body";
            if wall {
                return;
            }
        }
    }

    /// The text below `at` as it is in the source.
    fn raw_text(&self, at: usize) -> String {
        let mut out = String::new();
        let mut todo = vec![at];
        while let Some(n) = todo.pop() {
            match &self.nodes[n].what {
                What::Text(s) => out.push_str(&entities(s)),
                What::Raw(s) => out.push_str(s),
                What::Tag { .. } => {
                    let kids: Vec<usize> = self.kids(n).collect();
                    todo.extend(kids.into_iter().rev());
                }
            }
        }
        out
    }
}

// ------------------------------------------------------------ what counts

/// Class and id words of things around the content.
const AROUND: &[&str] = &[
    "ad", "ads", "advert", "advertisement", "advertising", "adsbygoogle", "sponsor", "sponsored", "newsletter", "subscribe", "signup", "share", "sharing", "sharedaddy", "addtoany",
    "social", "breadcrumb", "pagination", "pager", "sidebar", "navbar", "navigation", "nav", "navbox", "masthead", "popup", "modal", "overlay", "tooltip", "toast", "skip", "editsection", "catlink", "printfooter",
    "backlink", "noprint",
];
/// Words of things that are around the content only when they are full of links.
const PERHAPS: &[&str] = &[
    "related", "recommended", "recommendation", "recommend", "popular", "trending", "latest", "menu", "toc", "tag", "category", "widget", "banner", "footer", "header", "topbar", "toolbar", "language", "locale", "search",
    "dropdown", "promo", "promotion", "subscription",
];
/// Words of boxes that want something of the reader: a price in them is bait.
const ASKING: &[&str] = &["newsletter", "subscribe", "signup"];
const CONSENT: &[&str] = &["cookie", "consent", "gdpr", "ccpa", "onetrust", "didomi", "cookiebot", "usercentrics", "iubenda", "osano"];
/// Classes of text that is only for screen readers or never shown.
const HIDING: &[&str] = &["sr-only", "visually-hidden", "visuallyhidden", "screen-reader-text", "screen-reader-only", "offscreen", "hidden", "d-none", "is-hidden", "u-hidden", "no-print", "print-only"];
/// Line numbers beside code.
const NUMBERS: &[&str] = &["linenos", "lineno", "linenumber", "linenumbers", "line-number", "line-numbers", "lnt", "ln", "gutter", "blob-num", "hljs-ln-numbers", "rouge-gutter", "react-line-number"];
/// Addresses of share buttons.
const SHARING: &[&str] = &[
    "facebook.com/sharer", "facebook.com/dialog/share", "twitter.com/intent/", "twitter.com/share", "x.com/intent/", "linkedin.com/sharearticle", "linkedin.com/sharing/", "pinterest.com/pin/create", "reddit.com/submit",
    "t.me/share", "api.whatsapp.com/send", "wa.me/?text", "tumblr.com/share", "news.ycombinator.com/submitlink", "vk.com/share", "line.me/r/msg", "bsky.app/intent/",
];

/// What is known about a node, by its place in the tree.
#[derive(Clone, Copy, Default)]
struct Mark {
    dead: bool,
    in_link: bool,
    in_heading: bool,
    in_code: bool,
    /// Characters that can be read below it, and those of them in links.
    len: u32,
    linked: u32,
    links: u32,
    buttons: u32,
    inputs: u32,
    h1: bool,
    heading: bool,
    block: bool,
}

impl Mark {
    fn density(&self) -> f32 {
        if self.len == 0 { 0.0 } else { self.linked as f32 / self.len as f32 }
    }

    fn prose(&self) -> u32 {
        self.len - self.linked.min(self.len)
    }
}

struct Page<'a> {
    tree: Tree<'a>,
    marks: Vec<Mark>,
    /// The first words of what [`Self::clear`] took out only for its name.
    left_out: Vec<String>,
}

/// An amount of money, or a percentage.
fn costs(text: &str) -> bool {
    static MONEY: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)\d\s?(?:đ|vnđ|vnd|đồng|triệu|nghìn|ngàn|tỷ|usd|eur)\b|\d\s?[₫$€£¥%]|[₫$€£¥]\s?\d").expect("pattern"));
    MONEY.is_match(text)
}

fn visible_len(text: &str) -> u32 {
    entities(text).chars().filter(|c| !c.is_whitespace() && *c != '\u{200b}').count() as u32
}

impl<'a> Page<'a> {
    fn classes(&self, at: usize) -> String {
        self.tree.attr(at, "class").unwrap_or_default().into_owned()
    }

    /// The words of every class name and of the id, without names that only
    /// describe a state or a post's subject (`category-social-media`).
    fn class_words(&self, at: usize) -> Vec<Vec<String>> {
        let mut out = Vec::new();
        for value in [self.tree.attr(at, "class"), self.tree.attr(at, "id")].into_iter().flatten() {
            for c in value.split_ascii_whitespace().take(40) {
                let low = c.to_ascii_lowercase();
                if !["category-", "tag-", "type-", "status-", "format-", "has-", "is-", "no-", "not-", "with-", "without-"].iter().any(|p| low.starts_with(p)) {
                    out.push(words(c));
                }
            }
        }
        out
    }

    fn has_word(&self, at: usize, list: &[&str]) -> bool {
        self.class_words(at).iter().flatten().any(|w| list.contains(&w.as_str()))
    }

    /// Never shown, whatever the page is about.
    fn unseen(&self, at: usize, in_heading: bool, in_code: bool) -> bool {
        let t = &self.tree;
        match t.name(at) {
            "head" | "script" | "style" | "noscript" | "svg" | "iframe" | "canvas" | "object" | "embed" | "audio" | "video" | "map" | "select" | "textarea" | "datalist" | "noembed" | "noframes" | "dialog" => return true,
            "template" if t.attr(at, "shadowrootmode").is_none() => return true,
            "button" if !in_heading => return true,
            "a" => {
                let href = t.attr(at, "href").unwrap_or_default().to_ascii_lowercase();
                if SHARING.iter().any(|s| href.contains(s)) {
                    return true;
                }
            }
            _ => {}
        }
        // The panels of tabs are one click away.
        let closed = t.attr(at, "hidden").is_some_and(|v| v != "until-found") && t.attr(at, "role").as_deref() != Some("tabpanel");
        if closed || t.attr(at, "aria-hidden").as_deref() == Some("true") {
            return true;
        }
        let style: String = t.attr(at, "style").unwrap_or_default().chars().filter(|c| !c.is_whitespace()).flat_map(char::to_lowercase).collect();
        if style.contains("display:none") || style.contains("visibility:hidden") {
            return true;
        }
        let classes = self.classes(at);
        let classes: Vec<&str> = classes.split_ascii_whitespace().collect();
        if (in_code || t.name(at) == "td") && classes.iter().any(|c| NUMBERS.contains(c)) {
            return true;
        }
        // `lg:hidden`: only for small screens, so it is there a second time.
        if classes.iter().any(|c| matches!(*c, "sm:hidden" | "md:hidden" | "lg:hidden" | "xl:hidden")) {
            return true;
        }
        // `hidden md:block`, `d-none d-lg-flex`: shown on a screen of normal size.
        let shown = || classes.iter().any(|c| (c.contains(':') || c.starts_with("d-")) && ["block", "flex", "grid", "inline", "table", "contents"].iter().any(|s| c.contains(s)));
        classes.iter().any(|c| HIDING.contains(c)) && !shown()
    }

    /// Adds up lengths and links from the leaves to the root.
    fn measure(&mut self) {
        for m in &mut self.marks {
            *m = Mark { dead: m.dead, in_link: m.in_link, in_heading: m.in_heading, in_code: m.in_code, ..Mark::default() };
        }
        // Children stand behind their parents.
        for i in (1..self.tree.nodes.len()).rev() {
            if self.marks[i].dead {
                continue;
            }
            let mut m = self.marks[i];
            match &self.tree.nodes[i].what {
                What::Text(s) => {
                    m.len = visible_len(s);
                    m.linked = if m.in_link { m.len } else { 0 };
                }
                What::Raw(_) => {}
                What::Tag { name, .. } => match name.as_ref() {
                    "a" => m.links += (m.len > 0) as u32,
                    "input" => m.inputs += 1,
                    "h1" => (m.h1, m.heading) = (m.len > 0, m.len > 0),
                    n if is_heading(n) => m.heading |= m.len > 0,
                    _ => {}
                },
            }
            self.marks[i] = m;
            let is_button = self.tree.name(i) == "button";
            let is_block = is_block(self.tree.name(i));
            let p = &mut self.marks[self.tree.nodes[i].parent];
            p.len += m.len;
            p.linked += m.linked;
            p.links += m.links;
            p.buttons += m.buttons + is_button as u32;
            p.inputs += m.inputs;
            p.h1 |= m.h1;
            p.heading |= m.heading;
            p.block |= m.block || is_block;
        }
        // Dead buttons still tell a banner from a paragraph.
        for i in (1..self.tree.nodes.len()).rev() {
            if self.marks[i].dead && self.tree.name(i) == "button" {
                let up: Vec<usize> = self.tree.up(self.tree.nodes[i].parent).collect();
                for u in up {
                    self.marks[u].buttons += 1;
                }
            }
        }
    }

    fn new(html: &'a str, gentle: bool) -> Page<'a> {
        let tree = Tree::parse(html);
        let mut p = Page { marks: vec![Mark::default(); tree.nodes.len()], tree, left_out: Vec::new() };
        for i in 1..p.tree.nodes.len() {
            let up = p.marks[p.tree.nodes[i].parent];
            let name = p.tree.name(i);
            let in_heading = up.in_heading || is_heading(name) || matches!(name, "dt" | "summary");
            let in_code = up.in_code || matches!(name, "pre" | "code");
            let in_link = up.in_link || name == "a" && p.tree.attr(i, "href").is_some();
            let dead = up.dead || !name.is_empty() && p.unseen(i, in_heading, in_code);
            p.marks[i] = Mark { dead, in_link, in_heading, in_code, ..Mark::default() };
        }
        p.measure();
        if !gentle {
            p.clear();
            p.measure();
        }
        p
    }

    /// The text below `at` that can be seen, in one line.
    fn seen_text(&self, at: usize) -> String {
        let mut out = String::new();
        let mut todo = vec![at];
        while let Some(n) = todo.pop().filter(|_| out.len() < 20_000) {
            if self.marks[n].dead {
                continue;
            }
            if let What::Text(s) = &self.tree.nodes[n].what {
                out.push_str(&entities(s));
                out.push(' ');
            }
            let kids: Vec<usize> = self.tree.kids(n).collect();
            todo.extend(kids.into_iter().rev());
        }
        one_line(&out)
    }

    /// Takes out what stands around the content: navigation, banners, share buttons.
    fn clear(&mut self) {
        let total = self.marks[0].len.max(1);
        for i in 1..self.tree.nodes.len() {
            if self.marks[self.tree.nodes[i].parent].dead {
                self.marks[i].dead = true;
            }
            let m = self.marks[i];
            let name = self.tree.name(i);
            if m.dead || name.is_empty() || matches!(name, "html" | "body" | "main" | "article") {
                continue;
            }
            if !self.is_around(i, &m, total) {
                continue;
            }
            // (Nobody misses what stands in the usual places, or asks about cookies.)
            let by_name = m.prose() >= 60 && !matches!(name, "nav" | "footer" | "header" | "aside" | "form") && self.tree.attr(i, "role").is_none() && !self.has_word(i, CONSENT);
            let text = if by_name { self.seen_text(i) } else { String::new() };
            if !text.is_empty() && !text.to_lowercase().contains("cookie") {
                self.left_out.push(text.chars().take(60).collect::<String>().trim_end().to_string());
            }
            self.marks[i].dead = true;
            // "Similar threads" says nothing without its list.
            let p = self.tree.nodes[i].parent;
            let up = self.marks[p];
            if up.heading && !up.h1 && up.len - m.len <= 60 && m.links >= 3 && self.has_word(i, &["related", "recommended", "recommendation", "popular", "trending", "latest"]) {
                self.marks[p].dead = true;
            }
        }
        for i in 1..self.tree.nodes.len() {
            self.marks[i].dead |= self.marks[self.tree.nodes[i].parent].dead;
        }
    }

    fn is_around(&self, i: usize, m: &Mark, total: u32) -> bool {
        let t = &self.tree;
        let name = t.name(i);
        let half = m.len * 2 > total;
        let crowded = m.links >= 4 && m.density() >= 0.5;
        let role = t.attr(i, "role").unwrap_or_default();
        match (name, role.as_ref()) {
            ("nav", _) | (_, "navigation" | "search" | "dialog" | "alertdialog" | "menu" | "menubar" | "toolbar" | "tablist" | "tooltip") => return !half,
            ("footer", _) => return !half && !t.up(i).skip(1).take(2).any(|u| matches!(t.name(u), "blockquote" | "figure")),
            (_, "contentinfo") => return !half,
            ("header", _) | (_, "banner") => {
                let inside = t.up(i).skip(1).any(|u| matches!(t.name(u), "article" | "main" | "section"));
                return !half && !m.h1 && (crowded || !inside && !m.heading);
            }
            ("aside", _) | (_, "complementary") => {
                // Notes and warnings in documentation are asides, too.
                if m.density() > 0.3 || m.links >= 4 || m.prose() < 30 {
                    return !half;
                }
            }
            // The whole page stands in a form on some sites.
            ("form", _) if m.inputs > 0 && m.len < 200 && !m.h1 => return true,
            _ => {}
        }
        if half || m.h1 {
            return false;
        }
        // A banner without a telling name: some words about cookies, and buttons.
        if m.buttons > 0 && m.len < 900 && is_block(name) && self.marks[t.nodes[i].parent].len >= 900 && t.raw_text(i).to_lowercase().contains("cookie") {
            return true;
        }
        let names = self.class_words(i);
        // `share-bar`, `post-share`; not `market-share-table`
        let edge = |list: &[&str]| names.iter().any(|n| [n.first(), n.last()].into_iter().flatten().any(|w| list.contains(&w.as_str())));
        let any = |list: &[&str]| names.iter().flatten().any(|w| list.contains(&w.as_str()));
        if any(CONSENT) && m.len < 4_000 {
            return true;
        }
        let block = is_block(name) || name.contains('-');
        let named = (block || m.len < 40) && edge(AROUND) && (m.prose() < 600 || m.density() > 0.5) && !(m.heading && m.prose() > 250);
        // What something costs is what the page was opened for, also in a
        // `product-sidebar` or a `share-price`.
        let price = named && !crowded && m.inputs == 0 && !any(ASKING) && costs(&self.seen_text(i));
        named && !price || block && crowded && any(PERHAPS)
    }

    fn ancestor(&self, a: usize, b: usize) -> usize {
        let of_a: Vec<usize> = self.tree.up(a).collect();
        self.tree.up(b).find(|n| of_a.contains(n)).unwrap_or(0)
    }

    /// The element that holds the content.
    fn root(&self) -> usize {
        let t = &self.tree;
        let alive = |i: &usize| !self.marks[*i].dead;
        let len = |i: usize| self.marks[i].len;
        let body = (1..t.nodes.len()).find(|i| t.name(*i) == "body").filter(alive).unwrap_or(0);
        let main = (1..t.nodes.len()).filter(alive).filter(|i| t.name(*i) == "main" || t.attr(*i, "role").as_deref() == Some("main")).max_by_key(|i| len(*i));
        let scope = main.filter(|m| len(*m) >= 150.max(len(body) / 4)).unwrap_or(body);
        let in_scope = |i: usize| t.up(i).any(|u| u == scope);
        let mut texts: Vec<usize> = (1..t.nodes.len()).filter(alive).filter(|i| t.name(*i) == "article").filter(|i| in_scope(*i)).collect();
        if texts.is_empty() {
            const BODIES: [&str; 12] =
                ["markdown-body", "entry-content", "post-content", "article-content", "article-body", "article__body", "post-body", "post__content", "story-body", "mw-parser-output", "page-content", "main-content"];
            texts = (1..t.nodes.len()).filter(alive).filter(|i| is_block(t.name(*i)) && (t.attr(*i, "itemprop").as_deref() == Some("articleBody") || self.classes(*i).split_ascii_whitespace().any(|c| BODIES.contains(&c)))).filter(|i| in_scope(*i)).collect();
        }
        // Only the outermost ones.
        let mut is_text = vec![false; t.nodes.len()];
        texts.iter().for_each(|i| is_text[*i] = true);
        texts.retain(|i| len(*i) > 0 && !t.up(*i).skip(1).any(|u| is_text[u]));
        let Some(biggest) = texts.iter().copied().max_by_key(|i| len(*i)) else { return scope };
        let sum: u32 = texts.iter().map(|i| len(*i)).sum();
        if sum * 2 < len(scope) {
            return scope;
        }
        // The posts of a thread belong together; one long text among short teasers stands alone.
        let found = if len(biggest) * 10 >= sum * 7 { biggest } else { texts.iter().copied().reduce(|a, b| self.ancestor(a, b)).unwrap_or(scope) };
        // The headline, and the lead below it, often stand in front of the text.
        match (1..t.nodes.len()).filter(alive).find(|i| t.name(*i) == "h1" && len(*i) > 0 && in_scope(*i)) {
            Some(h1) if h1 < found => {
                let both = self.ancestor(h1, found);
                if len(both) * 10 <= len(found) * 16 + 8_000 { both } else { found }
            }
            _ => found,
        }
    }

    /// Without `<main>` or `<article>` menus are known by their links alone.
    fn drop_menus(&mut self, root: usize) {
        let t = &self.tree;
        if self.marks[root].prose() < 600 || !matches!(t.name(root), "" | "html" | "body") {
            return;
        }
        for i in 1..t.nodes.len() {
            if self.marks[t.nodes[i].parent].dead {
                self.marks[i].dead = true;
            }
            let m = self.marks[i];
            if !m.dead && matches!(t.name(i), "ul" | "ol" | "div" | "td" | "table" | "p" | "section") && m.links >= 5 && m.density() > 0.8 && m.linked / m.links < 30 && !m.heading {
                self.marks[i].dead = true;
            }
        }
        self.measure();
    }
}

// --------------------------------------------------------------- writing

/// Query parts that only follow the reader around.
pub fn is_tracking(key: &str) -> bool {
    let k = key.to_ascii_lowercase();
    k.starts_with("utm_")
        || k.starts_with("mtm_")
        || matches!(
            k.as_str(),
            "fbclid" | "gclid" | "gclsrc" | "dclid" | "gbraid" | "wbraid" | "msclkid" | "yclid" | "twclid" | "ttclid" | "igshid" | "igsh" | "mc_cid" | "mc_eid" | "_hsenc" | "_hsmi" | "mkt_tok" | "vero_id" | "oly_enc_id"
                | "oly_anon_id" | "wickedid" | "srsltid" | "ref_src" | "ref_url" | "_ga" | "_gl" | "ncid" | "cmpid" | "spm" | "trk"
        )
}

/// The address without what only serves tracking.
pub fn clean_address(url: &Url) -> String {
    let mut u = url.clone();
    if u.query().is_some_and(|q| q.split('&').any(|p| is_tracking(p.split('=').next().unwrap_or("")))) {
        let kept: Vec<&str> = u.query().unwrap_or("").split('&').filter(|p| !is_tracking(p.split('=').next().unwrap_or(""))).collect();
        let kept = kept.join("&");
        u.set_query((!kept.is_empty()).then_some(kept.as_str()));
    }
    if u.fragment().is_some_and(|f| f.starts_with(":~:")) {
        u.set_fragment(None);
    }
    u.to_string()
}

/// Blocks of Markdown, an empty line between them.
#[derive(Default)]
struct Blocks(String);

impl Blocks {
    fn push(&mut self, text: &str, gap: &str) {
        let text = text.trim_matches('\n').trim_end();
        if text.trim().is_empty() {
            return;
        }
        if !self.0.is_empty() {
            self.0.push_str(gap);
        }
        self.0.push_str(text);
    }

    /// Ends the running line of text.
    fn paragraph(&mut self, line: &mut String) {
        let text = std::mem::take(line);
        let text: Vec<&str> = text.split('\n').map(str::trim).collect();
        let text = text.join("\n");
        // Two line breaks are a new paragraph.
        self.push(text.trim(), "\n\n");
    }
}

const LANGUAGES: &[&str] = &[
    "bash", "sh", "shell", "zsh", "console", "powershell", "ps1", "cmd", "bat", "batch", "python", "python3", "py", "javascript", "js", "jsx", "typescript", "ts", "tsx", "json", "jsonc", "yaml", "yml", "toml", "xml", "html",
    "css", "scss", "sql", "rust", "rs", "go", "java", "kotlin", "swift", "c", "cpp", "c++", "csharp", "cs", "c#", "php", "ruby", "rb", "perl", "lua", "r", "dart", "scala", "haskell", "elixir", "diff", "ini", "dockerfile", "docker",
    "makefile", "graphql", "proto", "http", "vue", "svelte", "zig", "julia", "matlab", "tex", "latex", "markdown", "md", "nginx", "vb", "fsharp", "objc", "groovy", "gradle", "cmake", "regex", "nim", "ocaml", "clojure", "erlang",
];

struct Writer<'p, 'a> {
    page: &'p Page<'a>,
    /// Relative links start here.
    base: Url,
    /// The address of the page itself, without its fragment.
    here: String,
    /// Text only: no marks, no addresses.
    plain: bool,
    in_title: Cell<bool>,
}

impl Writer<'_, '_> {
    fn name(&self, at: usize) -> &str {
        self.page.tree.name(at)
    }

    fn alive(&self, at: usize) -> impl Iterator<Item = usize> + '_ {
        self.page.tree.kids(at).filter(|k| !self.page.marks[*k].dead)
    }

    fn attr(&self, at: usize, key: &str) -> String {
        self.page.tree.attr(at, key).unwrap_or_default().trim().to_string()
    }

    /// A link's absolute address; nothing for places on the same page and for scripts.
    fn address(&self, href: &str) -> Option<String> {
        let href: String = href.chars().filter(|c| !matches!(c, '\n' | '\r' | '\t')).collect();
        let href = href.trim();
        if href.is_empty() || href.starts_with('#') {
            return None;
        }
        let u = self.base.join(href).ok()?;
        match u.scheme() {
            "http" | "https" => {}
            "mailto" | "tel" | "ftp" | "magnet" => return Some(u.to_string()),
            _ => return None,
        }
        if u.fragment().is_some() && u.as_str().split('#').next() == Some(self.here.as_str()) {
            return None;
        }
        let s = clean_address(&u);
        let mut open = 0i32;
        let balanced = s.chars().all(|c| {
            open += (c == '(') as i32 - (c == ')') as i32;
            open >= 0
        }) && open == 0;
        Some(if balanced { s } else { s.replace('(', "%28").replace(')', "%29") })
    }

    // ------------------------------------------------------------- lines

    fn text(&self, out: &mut String, s: &str) {
        for c in entities(s).chars() {
            if c.is_whitespace() {
                if !out.ends_with([' ', '\n']) {
                    out.push(' ');
                }
            } else if c != '\u{ad}' {
                out.push(c);
            }
        }
    }

    /// Puts `body` behind `out` and keeps the spaces around it outside of the marks.
    fn join(out: &mut String, body: &str, f: impl FnOnce(&mut String, &str)) {
        if body.starts_with([' ', '\n']) && !out.ends_with([' ', '\n']) {
            out.push(' ');
        }
        let t = body.trim();
        if !t.is_empty() {
            f(out, t);
            if body.ends_with([' ', '\n']) {
                out.push(' ');
            }
        }
    }

    fn kids_line(&self, at: usize) -> String {
        let mut s = String::new();
        for k in self.alive(at) {
            self.inline(k, &mut s);
        }
        s
    }

    fn marked(&self, at: usize, mark: &str, out: &mut String) {
        let body = self.kids_line(at);
        let bare = self.plain || self.in_title.get();
        Self::join(out, &body, |out, t| {
            if bare || t.contains('\n') || t.starts_with(mark) && t.ends_with(mark) || mark == "*" && (out.ends_with('*') || t.starts_with('*')) {
                out.push_str(t);
            } else if out.ends_with(mark) {
                // `<b>a</b><b>b</b>` is one bold text.
                out.truncate(out.len() - mark.len());
                out.push_str(t);
                out.push_str(mark);
            } else {
                out.push_str(mark);
                out.push_str(t);
                out.push_str(mark);
            }
        });
    }

    fn link(&self, at: usize, out: &mut String) {
        let body = self.kids_line(at);
        let href = self.attr(at, "href");
        // The sign behind a heading that links to itself.
        if href.starts_with('#') && !body.chars().any(char::is_alphanumeric) {
            return;
        }
        if (body.trim().chars().count() < 3 || matches!(body.trim(), "Link" | "Permalink" | "Copy link")) && self.page.has_word(at, &["headerlink", "anchor", "permalink", "hash", "anchorjs"]) {
            return;
        }
        let url = if self.plain { None } else { self.address(&href) };
        Self::join(out, &body, |out, t| {
            let t = t.replace('\n', " ");
            match url {
                Some(u) if u == t || u.trim_end_matches('/') == t.trim_end_matches('/') || u.split_once("://").is_some_and(|(_, r)| r.trim_end_matches('/') == t.trim_end_matches('/')) => out.push_str(&u),
                Some(u) if !t.contains("](") => {
                    // Two links side by side would run together.
                    if out.ends_with(')') {
                        out.push(' ');
                    }
                    out.push_str(&format!("[{t}]({u})"));
                }
                _ => out.push_str(&t),
            }
        });
    }

    fn image(&self, at: usize, out: &mut String) {
        let alt: String = self.attr(at, "alt").split_whitespace().collect::<Vec<_>>().join(" ").chars().take(300).collect();
        if self.page.has_word(at, &["math", "tex", "latex"]) {
            return Self::formula(&alt, false, out);
        }
        if alt.starts_with('@') || self.page.has_word(at, &["avatar"]) || self.attr(at, "src").contains("avatar") {
            return;
        }
        if self.page.marks[at].in_link || self.plain || self.page.has_word(at, &["emoji", "smiley"]) {
            if !alt.is_empty() {
                self.text(out, &alt);
            }
            return;
        }
        let small = ["width", "height"].iter().any(|k| self.attr(at, k).trim_end_matches("px").parse::<f32>().is_ok_and(|v| v <= 40.0));
        let in_figure = self.page.tree.up(at).skip(1).take(4).any(|u| self.name(u) == "figure");
        if small || alt.is_empty() && !in_figure {
            return;
        }
        let first = |v: String| v.split([',', ' ']).next().unwrap_or("").to_string();
        let src = ["src", "data-src", "data-original", "data-lazy-src"].iter().map(|k| self.attr(at, k)).chain(["srcset", "data-srcset"].iter().map(|k| first(self.attr(at, k)))).find_map(|s| self.address(&s));
        match src {
            Some(u) => out.push_str(&format!("![{alt}]({u})")),
            None => out.push_str(&alt),
        }
    }

    fn formula(tex: &str, block: bool, out: &mut String) {
        let tex = tex.trim();
        let tex = tex.strip_prefix("{\\displaystyle").and_then(|t| t.strip_suffix('}')).unwrap_or(tex).trim();
        if !tex.is_empty() {
            let mark = if block { "$$" } else { "$" };
            out.push_str(&format!("{mark}{tex}{mark}"));
        }
    }

    fn math(&self, at: usize, out: &mut String) {
        let source = self.page.tree.raw_text(at);
        let tex = source
            .find("<annotation")
            .map(|i| &source[i..])
            .filter(|s| s[..tag_len(s)].contains("tex"))
            .and_then(|s| s[tag_len(s)..].split("</annotation").next())
            .map(decode_entities)
            .or_else(|| Some(self.attr(at, "alttext")).filter(|a| !a.is_empty()))
            .unwrap_or_else(|| {
                let t = Tree::parse(&source);
                t.raw_text(0).split_whitespace().collect::<Vec<_>>().join(" ")
            });
        Self::formula(&tex, self.attr(at, "display") == "block", out);
    }

    fn inline(&self, at: usize, out: &mut String) {
        if self.page.marks[at].dead {
            return;
        }
        let name = match &self.page.tree.nodes[at].what {
            What::Text(s) => return self.text(out, s),
            What::Raw(_) => return,
            What::Tag { name, .. } => name.as_ref(),
        };
        match name {
            "br" => {
                out.truncate(out.trim_end_matches(' ').len());
                out.push('\n');
            }
            "img" => self.image(at, out),
            "a" => self.link(at, out),
            "b" | "strong" => self.marked(at, "**", out),
            "i" | "em" => self.marked(at, "*", out),
            "s" | "strike" | "del" => self.marked(at, "~~", out),
            "code" | "kbd" | "samp" | "tt" => {
                let mut raw = String::new();
                self.verbatim(at, &mut raw);
                let t = raw.replace('\u{1}', " ").split_whitespace().collect::<Vec<_>>().join(" ");
                if t.is_empty() {
                } else if self.plain || out.ends_with('`') {
                    out.push_str(&t);
                } else if t.contains('`') {
                    out.push_str(&format!("`` {t} ``"));
                } else {
                    out.push_str(&format!("`{t}`"));
                }
            }
            "sup" => {
                let t = self.kids_line(at).trim().to_string();
                let note = self.alive(at).any(|k| self.name(k) == "a" && self.attr(k, "href").starts_with('#'));
                if t.is_empty() {
                } else if note && !t.starts_with('[') {
                    out.push_str(&format!("[{t}]"));
                } else if t.starts_with('[') || t.chars().all(|c| c.is_alphabetic() || matches!(c, '®' | '*' | '†')) && t.chars().count() > 1 || matches!(t.as_str(), "®" | "*" | "†") {
                    // A reference, "1st", a trade mark.
                    out.push_str(&t);
                } else if t.chars().all(char::is_alphanumeric) {
                    out.push_str(&format!("^{t}"));
                } else {
                    out.push_str(&format!("^({t})"));
                }
            }
            "q" => {
                let t = self.kids_line(at);
                Self::join(out, &t, |out, t| out.push_str(&format!("“{t}”")));
            }
            "math" => self.math(at, out),
            "input" => {
                let in_item = self.page.tree.up(at).skip(1).take(4).any(|u| self.name(u) == "li");
                if self.attr(at, "type").eq_ignore_ascii_case("checkbox") && in_item {
                    out.push_str(if self.page.tree.attr(at, "checked").is_some() { "[x] " } else { "[ ] " });
                }
            }
            "time" | "relative-time" | "time-ago" | "local-time" if self.page.marks[at].len == 0 => out.push_str(&self.attr(at, "datetime")),
            "hr" => {}
            _ => {
                // A block where only a line fits: its parts do not run together.
                let block = is_block(name);
                if block && !out.is_empty() && !out.ends_with([' ', '\n']) {
                    out.push(' ');
                }
                for k in self.alive(at) {
                    self.inline(k, out);
                }
                if block && !out.ends_with([' ', '\n']) {
                    out.push(' ');
                }
            }
        }
    }

    // -------------------------------------------------------------- code

    /// Text as it stands in the source, for code. U+0001 is where a line ends by its element.
    fn verbatim(&self, at: usize, out: &mut String) {
        for k in self.alive(at) {
            match &self.page.tree.nodes[k].what {
                What::Text(s) => out.push_str(&entities(s).replace("\r\n", "\n").replace(['\r', '\u{2028}'], "\n").replace('\u{a0}', " ")),
                What::Raw(_) => {}
                What::Tag { name, .. } if name == "br" => out.push('\n'),
                What::Tag { name, .. } => {
                    let block = is_block(name);
                    if block && !out.is_empty() && !out.ends_with(['\n', '\u{1}']) {
                        out.push('\n');
                    }
                    self.verbatim(k, out);
                    if block && !out.ends_with(['\n', '\u{1}']) {
                        out.push('\n');
                    } else if !block && self.page.classes(k).split_ascii_whitespace().any(|c| matches!(c, "line" | "token-line" | "code-line")) && !out.ends_with('\n') {
                        out.push('\u{1}');
                    }
                }
            }
        }
    }

    fn language(&self, at: usize) -> String {
        let inner = self.alive(at).find(|k| self.name(*k) == "code");
        for (n, own) in [(Some(at), true), (inner, true)].into_iter().chain(self.page.tree.up(at).skip(1).take(3).map(|u| (Some(u), false))) {
            let Some(n) = n else { continue };
            let known = |l: &str| LANGUAGES.contains(&l.to_ascii_lowercase().as_str());
            for key in ["data-lang", "data-language", "data-code-language"] {
                let l = self.attr(n, key);
                if known(&l) {
                    return l.to_ascii_lowercase();
                }
            }
            let classes = self.page.classes(n);
            let own = own || classes.split_ascii_whitespace().any(|c| matches!(c, "highlight" | "codehilite" | "sourceCode"));
            for c in classes.split_ascii_whitespace() {
                let l = ["language-", "lang-", "highlight-source-", "highlight-", "brush:"].iter().find_map(|p| c.strip_prefix(p)).unwrap_or(if own { c } else { "" });
                let l = l.trim_end_matches(';');
                if known(l) {
                    return l.to_ascii_lowercase();
                }
            }
        }
        String::new()
    }

    fn fenced(&self, text: &str, language: &str) -> String {
        let broken = text.trim_matches(['\u{1}', '\n']).contains('\n');
        let text = if broken { text.replace('\u{1}', "") } else { text.replace('\u{1}', "\n") };
        let lines: Vec<&str> = text.split('\n').map(str::trim_end).collect();
        let (Some(a), Some(b)) = (lines.iter().position(|l| !l.is_empty()), lines.iter().rposition(|l| !l.is_empty())) else { return String::new() };
        let body = lines[a..=b].join("\n");
        if self.plain {
            return body;
        }
        let run = body.split(|c| c != '`').map(str::len).max().unwrap_or(0);
        let fence = "`".repeat(run.max(2) + 1);
        format!("{fence}{language}\n{body}\n{fence}")
    }

    // ------------------------------------------------------------ blocks

    fn blocks(&self, at: usize) -> String {
        let mut out = Blocks::default();
        self.fill(at, &mut out);
        out.0
    }

    /// Writes the content of `at` behind what is already there.
    fn fill(&self, at: usize, out: &mut Blocks) {
        let mut line = String::new();
        for k in self.alive(at) {
            let name = self.name(k);
            if is_block(name) || self.page.marks[k].block || name == "code" && self.holds(k, &["br"]) {
                out.paragraph(&mut line);
                self.block(k, out);
            } else {
                self.inline(k, &mut line);
            }
        }
        out.paragraph(&mut line);
    }

    fn block(&self, at: usize, out: &mut Blocks) {
        let name = self.name(at);
        match name {
            n if is_heading(n) => {
                self.in_title.set(true);
                let t = self.kids_line(at).split_whitespace().collect::<Vec<_>>().join(" ");
                self.in_title.set(false);
                let level = n[1..].parse().unwrap_or(2);
                if !t.is_empty() {
                    out.push(&if self.plain { t } else { format!("{} {t}", "#".repeat(level)) }, "\n\n");
                }
            }
            "ul" | "ol" | "menu" | "dir" => {
                let inner = matches!(self.name(self.page.tree.nodes[at].parent), "li" | "dd");
                out.push(&self.list(at), if inner { "\n" } else { "\n\n" });
            }
            "li" => out.push(&Self::item("- ", &self.blocks(at)), "\n"),
            "dl" => self.definitions(at, out),
            "pre" | "listing" | "xmp" | "code" => {
                let mut text = String::new();
                self.verbatim(at, &mut text);
                out.push(&self.fenced(&text, &self.language(at)), "\n\n");
            }
            "blockquote" => {
                let inner = self.blocks(at);
                let quoted: Vec<String> = inner.lines().map(|l| if l.is_empty() { ">".into() } else { format!("> {l}") }).collect();
                out.push(&if self.plain { inner } else { quoted.join("\n") }, "\n\n");
            }
            "table" => self.table(at, out),
            "hr" => out.push("---", "\n\n"),
            "summary" => {
                let mut line = String::new();
                self.marked(at, "**", &mut line);
                out.paragraph(&mut line);
            }
            "a" => self.card(at, out),
            _ => self.fill(at, out),
        }
    }

    /// A link around whole blocks: its first line carries the address.
    fn card(&self, at: usize, out: &mut Blocks) {
        let inner = self.blocks(at);
        let url = if self.plain { None } else { self.address(&self.attr(at, "href")) };
        let (first, rest) = inner.split_once('\n').unwrap_or((&inner, ""));
        let text = first.trim_start_matches(['#', '>', '-', ' ']);
        match url {
            Some(u) if !text.is_empty() && !text.contains("](") && !text.starts_with("```") && !text.starts_with('|') => out.push(&format!("{}[{text}]({u})\n{rest}", &first[..first.len() - text.len()]), "\n\n"),
            _ => out.push(&inner, "\n\n"),
        }
    }

    fn item(mark: &str, body: &str) -> String {
        let pad = " ".repeat(mark.len());
        let body: Vec<String> = body.trim().split('\n').enumerate().map(|(i, l)| if i == 0 || l.is_empty() { l.to_string() } else { format!("{pad}{l}") }).collect();
        format!("{mark}{}", body.join("\n"))
    }

    fn list(&self, at: usize) -> String {
        let ordered = self.name(at) == "ol";
        let mut n: i64 = self.attr(at, "start").parse().unwrap_or(1);
        let mut items: Vec<String> = Vec::new();
        for k in self.alive(at) {
            if self.name(k) == "li" {
                let body = self.blocks(k);
                if body.trim().is_empty() {
                    continue;
                }
                if let Ok(v) = self.attr(k, "value").parse() {
                    n = v;
                }
                let mark = if ordered { format!("{n}. ") } else { "- ".to_string() };
                n = n.saturating_add(1);
                items.push(Self::item(&mark, &body));
            } else {
                // A list straight inside a list belongs to the item before.
                let mut inner = Blocks::default();
                let mut line = String::new();
                if is_block(self.name(k)) || self.page.marks[k].block {
                    self.block(k, &mut inner);
                } else {
                    self.inline(k, &mut line);
                    inner.paragraph(&mut line);
                }
                if !inner.0.is_empty() {
                    items.push(inner.0.lines().map(|l| format!("  {l}")).collect::<Vec<_>>().join("\n"));
                }
            }
        }
        items.join("\n")
    }

    fn definitions(&self, at: usize, out: &mut Blocks) {
        let mut parts: Vec<usize> = Vec::new();
        for k in self.alive(at) {
            if self.name(k) == "div" {
                parts.extend(self.alive(k));
            } else {
                parts.push(k);
            }
        }
        let mut terms: Vec<String> = Vec::new();
        for k in parts {
            match self.name(k) {
                "dt" => {
                    self.in_title.set(true);
                    let t = self.kids_line(k).split_whitespace().collect::<Vec<_>>().join(" ");
                    self.in_title.set(false);
                    if !t.is_empty() {
                        terms.push(if self.plain || t.contains("**") || t.contains('`') { t } else { format!("**{t}**") });
                    }
                }
                "dd" => {
                    let body = self.blocks(k);
                    let head = std::mem::take(&mut terms).join(", ");
                    if body.contains('\n') || body.chars().count() > 500 {
                        out.push(&head, "\n\n");
                        out.push(&body, "\n\n");
                    } else if head.is_empty() {
                        out.push(&body, "\n");
                    } else {
                        let gap = if out.0.rsplit('\n').next().is_some_and(|l| l.starts_with("- ")) { "\n" } else { "\n\n" };
                        out.push(&format!("- {head}: {body}"), gap);
                    }
                }
                _ => {
                    let mut line = String::new();
                    self.inline(k, &mut line);
                    out.paragraph(&mut line);
                }
            }
        }
        out.push(&terms.join("\n"), "\n\n");
    }

    // ------------------------------------------------------------ tables

    fn rows(&self, table: usize) -> Vec<(bool, Vec<usize>)> {
        let mut out = Vec::new();
        let mut todo: Vec<(usize, bool)> = vec![(table, false)];
        while let Some((at, head)) = todo.pop() {
            let mut inner = Vec::new();
            for k in self.alive(at) {
                match self.name(k) {
                    "thead" => inner.push((k, true)),
                    "tbody" | "tfoot" => inner.push((k, false)),
                    "tr" => out.push((head, self.alive(k).filter(|c| matches!(self.name(*c), "td" | "th")).collect::<Vec<_>>())),
                    _ => {}
                }
            }
            todo.extend(inner.into_iter().rev());
        }
        out
    }

    /// Below `at` stands something that does not fit into a cell.
    fn holds(&self, at: usize, names: &[&str]) -> bool {
        self.alive(at).any(|k| names.contains(&self.name(k)) || self.holds(k, names))
    }

    fn table(&self, at: usize, out: &mut Blocks) {
        for k in self.alive(at).filter(|k| self.name(*k) == "caption") {
            self.fill(k, out);
        }
        let rows = self.rows(at);
        let is_code = |c: usize| self.page.has_word(c, &["code", "blob"]);
        if rows.iter().all(|(_, r)| r.len() == 1 && is_code(r[0])) && !rows.is_empty() {
            // Code with its numbers in a column of their own, whole or line by line.
            let mut text = String::new();
            for (_, r) in &rows {
                self.verbatim(r[0], &mut text);
                if !text.ends_with('\n') {
                    text.push('\n');
                }
            }
            let inner = self.alive(rows[0].1[0]).next().unwrap_or(at);
            let language = Some(self.language(inner)).filter(|l| !l.is_empty()).unwrap_or_else(|| self.language(at));
            return out.push(&self.fenced(&text, &language), "\n\n");
        }
        let cells = || rows.iter().flat_map(|(_, r)| r.iter().copied());
        let columns = rows.iter().map(|(_, r)| r.len()).max().unwrap_or(0);
        let role = self.attr(at, "role");
        // Without any heading cell and with many empty ones it only arranges things.
        let empty = cells().filter(|c| self.page.marks[*c].len == 0).count();
        let headed = rows.iter().any(|(h, r)| *h || r.iter().any(|c| self.name(*c) == "th"));
        let arranged = matches!(role.as_str(), "presentation" | "none") || !headed && empty * 3 >= cells().count();
        let data = rows.len() >= 2 && columns >= 2 && !arranged && !cells().any(|c| self.page.marks[c].len > 1_500 || self.holds(c, &["table", "pre", "blockquote", "h1", "h2", "h3", "hr", "form"]));
        if !data || self.plain {
            for (n, (_, r)) in rows.iter().enumerate() {
                let parts: Vec<String> = r.iter().map(|c| self.blocks(*c)).filter(|b| !b.trim().is_empty()).collect();
                if parts.iter().all(|p| !p.contains('\n')) {
                    out.push(&parts.join(if self.plain && data { " | " } else { " " }), if data && n > 0 { "\n" } else { "\n\n" });
                } else {
                    parts.iter().for_each(|p| out.push(p, "\n\n"));
                }
            }
            return;
        }
        // Cells that reach over several rows or columns are written out, so every row can be read alone.
        let mut grid: Vec<Vec<String>> = Vec::new();
        let mut down: Vec<(usize, String)> = Vec::new();
        for (_, r) in &rows {
            let mut line: Vec<String> = Vec::new();
            let mut it = r.iter().copied();
            loop {
                let col = line.len();
                if let Some((left, text)) = down.get_mut(col).filter(|d| d.0 > 0) {
                    *left -= 1;
                    line.push(text.clone());
                    continue;
                }
                let Some(c) = it.next().filter(|_| col < 100) else { break };
                let text = self.blocks(c).replace("\n\n", "\n").replace('\n', "<br>").replace('|', "\\|");
                let span = |k: &str, most: usize| self.attr(c, k).parse::<usize>().unwrap_or(1).clamp(1, most);
                let (wide, high) = (span("colspan", 40), span("rowspan", 200));
                for n in 0..wide {
                    let here = if n == 0 { text.clone() } else { String::new() };
                    if down.len() <= line.len() {
                        down.resize(line.len() + 1, (0, String::new()));
                    }
                    if high > 1 {
                        down[line.len()] = (high - 1, here.chars().take(120).collect());
                    }
                    line.push(here);
                }
            }
            if line.iter().any(|c| !c.is_empty()) || grid.is_empty() {
                grid.push(line);
            }
        }
        let width = grid.iter().map(Vec::len).max().unwrap_or(0);
        grid.iter_mut().for_each(|l| l.resize(width, String::new()));
        let keep: Vec<usize> = (0..width).filter(|c| grid.iter().any(|l| !l[*c].is_empty())).collect();
        if keep.len() < 2 {
            grid.iter().for_each(|l| out.push(&keep.iter().map(|c| l[*c].replace("<br>", "\n").replace("\\|", "|")).collect::<String>(), "\n"));
            return;
        }
        let write = |l: &[String]| format!("| {} |", keep.iter().map(|c| l[*c].as_str()).collect::<Vec<_>>().join(" | "));
        let first = &rows[0];
        let bold = |c: &String| c.len() > 4 && c.starts_with("**") && c.ends_with("**");
        let titled = first.0 || first.1.iter().all(|c| self.name(*c) == "th") || grid[0].iter().all(bold);
        if titled {
            grid[0].iter_mut().filter(|c| bold(c)).for_each(|c| *c = c[2..c.len() - 2].to_string());
        }
        let mut lines = Vec::with_capacity(grid.len() + 2);
        lines.push(if titled { write(&grid[0]) } else { format!("|{}", "  |".repeat(keep.len())) });
        lines.push(format!("|{}", "---|".repeat(keep.len())));
        lines.extend(grid[titled as usize..].iter().map(|l| write(l)));
        out.push(&lines.join("\n"), "\n\n");
    }
}

// ------------------------------------------------------------------ page

/// What was read out of a page.
#[derive(Debug, Default, Clone)]
pub struct HtmlPage {
    pub title: String,
    /// When it was published (and changed), as far as the page says so.
    pub date: String,
    pub description: String,
    pub text: String,
    /// The text is made by scripts in the browser; the server sent almost none.
    pub needs_script: bool,
    /// A feed the page names.
    pub feed: Option<String>,
    /// How what was left out for its name alone begins.
    pub left_out: Vec<String>,
}

fn one_line(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// The first value of `key` in JSON-LD.
fn linked_data(v: &Value, key: &str) -> Option<String> {
    match v {
        Value::Object(o) => o.get(key).and_then(Value::as_str).map(str::to_string).or_else(|| o.values().find_map(|x| linked_data(x, key))),
        Value::Array(a) => a.iter().find_map(|x| linked_data(x, key)),
        _ => None,
    }
}

/// `2026-12-01T10:20:00+07:00` → `2026-12-01`; other dates as they are.
fn day(s: &str) -> String {
    let s = s.trim();
    let iso = s.len() >= 10 && s.is_char_boundary(10) && s[..10].bytes().enumerate().all(|(i, b)| if i == 4 || i == 7 { b == b'-' } else { b.is_ascii_digit() });
    if iso { s[..10].to_string() } else { one_line(s).chars().take(40).collect() }
}

/// Reads a page. `plain`: text without Markdown marks and addresses.
pub fn read(html: &str, address: &Url, plain: bool) -> HtmlPage {
    let mut page = Page::new(html, false);
    let t = &page.tree;
    let mut out = HtmlPage::default();
    let (mut published, mut changed, mut body, mut heading) = (String::new(), String::new(), String::new(), String::new());
    let (mut scripts, mut asks) = (0usize, false);
    let mut base = address.clone();
    for i in 1..t.nodes.len() {
        match t.name(i) {
            "title" if out.title.is_empty() => out.title = one_line(&t.raw_text(i)),
            "base" => base = t.attr(i, "href").and_then(|h| address.join(h.trim()).ok()).unwrap_or(base),
            "meta" => {
                let key = t.attr(i, "property").or_else(|| t.attr(i, "name")).or_else(|| t.attr(i, "itemprop")).unwrap_or_default().to_ascii_lowercase();
                let value = one_line(&t.attr(i, "content").unwrap_or_default());
                match key.as_str() {
                    _ if value.is_empty() => {}
                    "og:title" => heading = value,
                    "description" | "og:description" if out.description.is_empty() => out.description = value,
                    "article:published_time" | "datepublished" | "date" | "pubdate" | "publishdate" | "publish-date" | "dc.date" | "dc.date.issued" | "parsely-pub-date" | "article.published" if published.is_empty() => published = value,
                    "article:modified_time" | "datemodified" | "og:updated_time" if changed.is_empty() => changed = value,
                    _ => {}
                }
            }
            "link" if out.feed.is_none() => {
                let kind = t.attr(i, "type").unwrap_or_default();
                if t.attr(i, "rel").as_deref() == Some("alternate") && (kind.contains("rss+xml") || kind.contains("atom+xml")) {
                    out.feed = t.attr(i, "href").and_then(|h| address.join(h.trim()).ok()).map(|u| u.to_string());
                }
            }
            "script" => {
                let text = t.raw_text(i);
                scripts += text.len() + if t.attr(i, "src").is_some() { 1_000 } else { 0 };
                if t.attr(i, "type").is_some_and(|k| k.contains("ld+json")) {
                    if let Ok(v) = serde_json::from_str::<Value>(&text) {
                        for (key, to) in [("datePublished", &mut published), ("dateModified", &mut changed), ("articleBody", &mut body)] {
                            if to.is_empty() {
                                *to = linked_data(&v, key).unwrap_or_default();
                            }
                        }
                    }
                }
            }
            "noscript" => asks |= t.raw_text(i).to_lowercase().contains("javascript"),
            "time" if published.is_empty() && !page.marks[i].dead => published = t.attr(i, "datetime").filter(|d| d.len() >= 8 && d.starts_with("20")).unwrap_or_default().into_owned(),
            _ => {}
        }
    }
    let here = address.as_str().split('#').next().unwrap_or("").to_string();
    let write = |p: &Page, root: usize| Writer { page: p, base: base.clone(), here: here.clone(), plain, in_title: Cell::new(false) }.blocks(root);
    let root = page.root();
    page.drop_menus(root);
    out.text = write(&page, root);
    out.left_out = std::mem::take(&mut page.left_out);
    // Too much was taken out: once more, and only what is hidden goes.
    let seen = visible_len(&out.text);
    if seen < 300 {
        let all = Page::new(html, true);
        if all.marks[0].len > seen * 2 + 100 {
            out.text = write(&all, 0);
            out.left_out.clear();
        }
    }
    let seen = visible_len(&out.text);
    if seen < 400 && body.chars().count() > seen as usize + 200 {
        out.text = body.trim().to_string();
    } else {
        out.needs_script = seen < 250 && (scripts > 2_000 || asks);
    }
    if out.title.is_empty() {
        out.title = heading;
    }
    let (published, changed) = (day(&published), day(&changed));
    out.date = if published.is_empty() || changed.is_empty() || changed == published { if published.is_empty() { changed } else { published } } else { format!("{published}, changed {changed}") };
    // The first heading is often the title once more.
    let first = out.text.lines().next().unwrap_or("").trim_start_matches(['#', ' ']).to_string();
    if !first.is_empty() && out.text.starts_with("# ") && out.title.contains(&first) {
        out.text = out.text.split_once('\n').map(|(_, r)| r.trim_start_matches('\n').to_string()).unwrap_or_default();
    }
    out
}

/// An element, for pages of a known make such as lists of search results.
pub struct Element {
    pub name: String,
    pub class: String,
    pub href: String,
    pub text: String,
    pub in_heading: bool,
}

/// The links, the excerpts and everything that holds only text, in their order.
pub fn elements(html: &str) -> Vec<Element> {
    let t = Tree::parse(html);
    let get = |i: usize, key: &str| t.attr(i, key).unwrap_or_default().into_owned();
    (1..t.nodes.len())
        .filter(|i| !matches!(t.name(*i), "" | "script" | "style" | "title"))
        .filter(|i| t.name(*i) == "a" || t.kids(*i).all(|k| t.name(k).is_empty()) || get(*i, "class").contains("snippet"))
        .map(|i| Element { name: t.name(i).to_string(), class: get(i, "class"), href: get(i, "href"), text: one_line(&t.raw_text(i)), in_heading: t.up(i).take(4).any(|u| is_heading(t.name(u))) })
        .collect()
}

/// The text of a piece of HTML, in one line.
pub fn strip_tags(html: &str) -> String {
    let page = Page::new(html, true);
    let w = Writer { page: &page, base: Url::parse("http://localhost/").expect("a fixed address"), here: String::new(), plain: true, in_title: Cell::new(false) };
    one_line(&w.kids_line(0))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn page(html: &str) -> HtmlPage {
        read(html, &Url::parse("https://site.example/docs/page").unwrap(), false)
    }

    fn md(html: &str) -> String {
        page(html).text
    }

    /// Every piece of `want` stands in the text in this order, and nothing of `gone`.
    fn check(text: &str, want: &[&str], gone: &[&str]) {
        let mut from = 0;
        for w in want {
            match text[from..].find(w) {
                Some(i) => from += i + w.len(),
                None => panic!("missing (or out of order): {w:?}\n{text}"),
            }
        }
        for g in gone {
            assert!(!text.contains(g), "should be gone: {g:?}\n{text}");
        }
    }

    #[test]
    fn documentation_keeps_code_tables_and_links() {
        let p = page(include_str!("../../tests/data/web/docs.html"));
        assert_eq!(p.title, "Retrying requests | Kestrel");
        assert_eq!(p.feed.as_deref(), Some("https://site.example/blog/rss.xml"));
        check(
            &p.text,
            &[
                "error is sent again. The wait before try *n* is `base * 2^n`, at most 10^4 ms.",
                "Only `GET` and `HEAD` are retried unless you opt in.",
                "\n## Options\n",
                "| Option | Type | Default | Meaning |\n|---|---|---|---|\n| `retries` | `number \\| false` | 3 | How often to try again.<br>0 turns it off. |\n",
                "[Errors](https://site.example/docs/errors#codes) |",
                "```ts\nimport { Client } from \"kestrel\";\n\nconst client = new Client({\n  retries: 5,\n  when: r => r.status >= 500 && r.method !== \"POST\",\n});\n```",
                "```python\nclient = kestrel.Client(\n    retries=5,\n)\n```",
                "### What happens\n\n1. The response is read.\n2. If it can be retried:\n   - the [backoff](https://site.example/docs/backoff?v=2) decides the wait\n   - the request is sent again\n3. Otherwise the error is thrown.\n\n   ```bash\n   kestrel --retries 5 \\\n     --verbose\n   ```",
            ],
            &["cookie", "Skip to", "Quick start", "Edit this page", "Copyright", "Copy", "dark>light", "menu", "Accept", "utm_", "[Options]"],
        );
    }

    #[test]
    fn a_news_article_without_what_stands_around_it() {
        let p = page(include_str!("../../tests/data/web/news.html"));
        assert_eq!((p.title.as_str(), p.date.as_str()), ("Harbour tunnel opens two years late - The Coastal Post", "2026-11-30, changed 2026-12-02"));
        check(
            &p.text,
            &[
                "two years behind plan and a third over budget.",
                "By [Ines Okafor](https://site.example/by/ines-okafor), transport reporter",
                "![Cars enter the northern portal](https://site.example/img/tunnel-800.jpg)",
                "The project cost **1.9 billion**",
                "> “We should have told people earlier",
                "> — Marta Lindqvist, project manager",
                "## What it costs to drive\n\n- Cars: 3.20 each way\n- Lorries",
                "Tolls end in 2051.\nUntil then",
            ],
            &["partners", "Advertisement", "Facebook", "Ferry", "Read more", "briefing", "Storm", "Weather", "Terms", "Opinion", "R0lGOD"],
        );
    }

    #[test]
    fn every_post_of_a_thread_stays() {
        let p = page(include_str!("../../tests/data/web/forum.html"));
        check(
            &p.text,
            &["NAS wakes up every night", "Start date Oct 3, 2026", "[tuan_hn]", "My NAS wakes at 3 am", "```\n03:00:01 kernel: r8169: eth0: link up\n03:00:04 smbd[812]:   connect from 192.168.1.23\n```", "What can it be?", "[mira]", "> connect from", "turn off **Wake on LAN** for \"magic packet", "Device Manager > network card", "That was it, thanks!"],
            &["Similar threads", "UPS", "Members online", "chen", "likes this", "What's new", "Help"],
        );
    }

    #[test]
    fn github_pages() {
        let p = page(include_str!("../../tests/data/web/github_readme.html"));
        check(
            &p.text,
            &["[Crates.io](https://crates.io/crates/lintel) [CI](", "has **no dependencies** and works", "🚀", "```toml\n[dependencies]\nlintel = \"0.4\"\n```", "```rust\nuse lintel::{Row, Text};\n\nfn main() {\n    let row = Row::new().push(Text(\"a < b\"));\n}\n```", "[the layout guide](https://site.example/lintel-rs/lintel/blob/main/docs/layout.md)", "- [x] Wrapping\n- [ ] Right-to-left text", "## License"],
            &["Sign in", "Permalink", "camo.github", "Pull requests", "Footer", "Topics"],
        );
        let p = read(include_str!("../../tests/data/web/github_issue.html"), &Url::parse("https://github.com/lintel-rs/lintel/issues/87").unwrap(), false);
        check(
            &p.text,
            &["Wide characters overlap the border", "Open", "[kimlee](https://github.com/kimlee) opened on Nov 28, 2026", "┌──────┐\n│ 日本語│\n└──────┘", "Version `0.4.0`", "[orsolya]", "`width()` counts characters, not cells"],
            &["@kimlee", "New issue", "preloadedQueries", "Description", "Sign in"],
        );
    }

    #[test]
    fn an_encyclopedia_article() {
        let p = page(include_str!("../../tests/data/web/wikipedia.html"));
        check(
            &p.text,
            &[
                "| Kingdom: | [Animalia](https://site.example/wiki/Animal) |",
                "The name **kestrel** is given to several members of the [falcon](https://site.example/wiki/Falcon) genus, *Falco*.[1] A hovering bird of mass $m$ needs about $P\\propto m^{3/2}$.",
                "## Description",
                "25 and 38 cm long.",
                "Species by region\n\n| Region | Species | Length (cm) |\n|---|---|---|\n| Africa | [Greater kestrel](https://site.example/wiki/Greater_kestrel) | 36 |\n| Africa | Grey kestrel | 28–33 |\n",
                "## See also\n\n- [The Windhover]",
                "[Merlin](https://site.example/wiki/Merlin_(bird))",
                "1. Village, A. (1990). *The Kestrel*.",
                "(https://www.birds.example/kestrel)",
            ],
            &["edit", "Bird of prey", "Deutsch", "Saker", "Retrieved", "Categories", "rocket", "From Wikipedia", "fbclid", "Talk", "**^"],
        );
    }

    #[test]
    fn a_vietnamese_newspaper() {
        let p = page(include_str!("../../tests/data/web/bao_viet.html"));
        assert_eq!((p.title.as_str(), p.date.as_str()), ("Cầu đi bộ qua sông Hàn mở cửa đón khách - Báo Miền Biển", "2026-12-12"));
        check(
            &p.text,
            &[
                "# Cầu đi bộ qua sông Hàn mở cửa đón khách",
                "miễn phí trong tháng đầu.",
                "Từ 6h, hàng trăm người dân đã xếp hàng ở đầu cầu phía Đông. Ông Trần Văn Hòa, 68 tuổi, nói: \"Tôi chờ ngày này 5 năm rồi\".",
                "(https://i1.example.vn/2026/12/12/cau-1.jpg?w=680)",
                "| Đối tượng | Giá vé (đồng) |\n|---|---|\n| Người lớn | 20.000 |",
                "[bản đồ bãi giữ xe](https://site.example/du-lich/ban-do-da-nang-4821.html)",
            ],
            &["Trang chủ", "Tin liên quan", "pháo hoa", "Chia sẻ", "Xem nhiều", "Tin cũ", "Giữ bản quyền"],
        );
    }

    #[test]
    fn old_pages_made_of_forms_and_tables() {
        // The whole page in one form, the menu in a table cell.
        let text = "Quyết định này có hiệu lực từ ngày ký. ".repeat(40);
        let html = format!(
            "<html><body><form id=aspnetForm><input type=hidden name=__VIEWSTATE value='x'><table><tr><td width=150><a href=1>Giới thiệu</a><br><a href=2>Tin tức</a><br><a href=3>Văn bản</a><br><a href=4>Thủ tục</a><br><a href=5>Liên hệ</a></td>\
             <td><h1>Quyết định số 12</h1><p>{text}</p></td></tr></table></form></body></html>"
        );
        check(&md(&html), &["# Quyết định số 12\n\nQuyết định này"], &["Giới thiệu", "VIEWSTATE"]);
        // A page that is nothing but links keeps them.
        let hn = "<html><body><center><table id=hnmain><tr><td><table><tr class=athing><td align=right class=title><span class=rank>1.</span></td><td valign=top class=votelinks><center><a id=up_1 href=vote?id=1><div class=votearrow title=upvote></div></a></center></td><td class=title><span class=titleline><a href=\"https://a.example/x\">Show: a tiny parser</a><span class=sitebit> (<a href=from?site=a.example><span class=sitestr>a.example</span></a>)</span></span></td></tr><tr><td colspan=2></td><td class=subtext>50 points by <a href=user?id=bo>bo</a> | <a href=item?id=1>20&nbsp;comments</a></td></tr></table></td></tr></table></center></body></html>";
        check(&md(hn), &["1. [Show: a tiny parser](https://a.example/x) ([a.example](", "50 points by [bo](https://site.example/docs/user?id=bo) | [20 comments]("], &[]);
        // Rows in forms, cells without rows, text where only rows may stand.
        assert_eq!(md("<table><form action=x><tr><td>a<td>b</tr><tr><td>c<td>d</tr></form></table>"), "|  |  |\n|---|---|\n| a | b |\n| c | d |");
        check(&md("<table><td>one<td>two</table><table>stray<tr>loose<td>cell</table>"), &["one two", "stray", "loose", "cell"], &[]);
    }

    #[test]
    fn code_in_all_its_shapes() {
        // Numbers in a column of their own.
        let hexo = "<figure class=\"highlight rust\"><table><tr><td class=\"gutter\"><pre><span class=\"line\">1</span><br><span class=\"line\">2</span><br></pre></td><td class=\"code\"><pre><span class=\"line\">fn main() {</span><br><span class=\"line\">    x();</span><br></pre></td></tr></table></figure>";
        assert_eq!(md(hexo), "```rust\nfn main() {\n    x();\n```");
        // One row for each line.
        let blob = "<table class=\"highlight tab-size\"><tr><td class=\"blob-num js-line-number\" data-line-number=\"1\">1</td><td class=\"blob-code blob-code-inner\">if a:</td></tr><tr><td class=\"blob-num\">2</td><td class=\"blob-code blob-code-inner\">    b()</td></tr></table>";
        assert_eq!(md(blob), "```\nif a:\n    b()\n```");
        // Lines that only their elements part, numbers inside, and a fence in the code.
        assert_eq!(md("<pre><code class=\"hljs language-js\"><span class=\"line\"><span class=\"ln\">1</span>a()</span><span class=\"line\"><span class=\"ln\">2</span>b()</span></code></pre>"), "```js\na()\nb()\n```");
        assert_eq!(md("<pre>```x```\n\n\n  y</pre>"), "````\n```x```\n\n\n  y\n````");
        assert_eq!(md("<pre>\r\n\r\nfirst\r\n\tsecond&nbsp;x\r\n</pre>"), "```\nfirst\n\tsecond x\n```");
        assert_eq!(md("<p>Run <code>a `b`</code> and <code>x&lt;y</code>:</p><code>one<br>two</code>"), "Run `` a `b` `` and `x<y`:\n\n```\none\ntwo\n```");
        let sphinx = "<div class=\"highlight-python3 notranslate\"><div class=\"highlight\"><pre><span></span><span class=\"linenos\">1</span><span class=\"kn\">import</span> <span class=\"nn\">os</span>\n</pre></div></div>";
        assert_eq!(md(sphinx), "```python3\nimport os\n```");
    }

    #[test]
    fn definitions_and_signatures() {
        let sphinx = "<dl class=\"py function\"><dt class=\"sig\" id=\"os.path.join\"><span class=\"sig-prename\">os.path.</span><span class=\"sig-name\">join</span>(<em class=\"sig-param\">path</em>, <em class=\"sig-param\">*paths</em>)<a class=\"headerlink\" href=\"#os.path.join\" title=\"Link to this definition\">¶</a></dt><dd><p>Join path segments.</p><p>On Windows the drive counts.</p></dd></dl><dl><dt>Port</dt><dd>8080</dd><dt>Host</dt><dd>all</dd></dl>";
        assert_eq!(md(sphinx), "**os.path.join(path, *paths)**\n\nJoin path segments.\n\nOn Windows the drive counts.\n\n- **Port**: 8080\n- **Host**: all");
    }

    #[test]
    fn badly_written_html() {
        assert_eq!(md("<UL><LI>one<LI>two <B>bold<LI>three</UL><P>para<P>next"), "- one\n- two **bold**\n- three\n\npara\n\nnext");
        assert_eq!(md("<table><tr><th>a<th>b<tr><td>1<td>2<tr><td>3<td>4</table>after"), "| a | b |\n|---|---|\n| 1 | 2 |\n| 3 | 4 |\n\nafter");
        assert_eq!(md("<div><p>x</div></b></span></td>y<a title=\"a > b\" href='/z?a=1&amp;b=2'>link</a>"), "x\n\ny[link](https://site.example/z?a=1&b=2)");
        assert_eq!(md("a < b and 3<4 <!-- > hidden --> c <!--> d <?php x ?>e<![CDATA[f]]>"), "a < b and 3<4 c d ef");
        assert_eq!(md("<p>one<a href=\"/never closed>two</p><p>three</p>").contains("three"), true);
        assert_eq!(md("<title>T</title><body><p>a<br/>b<br />c</body></html>tail"), "a\nb\nctail");
        assert_eq!(md("<a href=x>one<a href=y>two</a>"), "[one](https://site.example/docs/x) [two](https://site.example/docs/y)");
        assert_eq!(md("<p>un<b>believ</b>able <b> x </b>y<b>a</b><b>b</b> <i></i><strong><b>z</b></strong></p>"), "un**believ**able **x** y**ab** **z**");
    }

    #[test]
    fn links_and_pictures() {
        assert_eq!(md("<p><a href=\"#top\">up</a> <a href=\"javascript:void(0)\">run</a> <a href=\"mailto:a@b.c\">mail</a> <a href=\"//cdn.example/f\">f</a> <a href=\"https://www.rust-lang.org/\">www.rust-lang.org</a> <a href=\"/a b/(c\">d</a> <a href=\"/docs/page#x\">here</a></p>"), "up run [mail](mailto:a@b.c) [f](https://cdn.example/f) https://www.rust-lang.org/ [d](https://site.example/a%20b/%28c) here");
        assert_eq!(md("<p><img src=a.png alt=\"A  map\"><img src=dot.gif width=1 height=1 alt=x><img src=b.png></p><figure><img src=b.png><figcaption>Cap</figcaption></figure>"), "![A map](https://site.example/docs/a.png)\n\n![](https://site.example/docs/b.png)\n\nCap");
        assert_eq!(md("<base href=\"https://other.example/x/\"><a href=\"y\">y</a>"), "[y](https://other.example/x/y)");
        assert_eq!(md("<a href=\"/post/1\"><div><h3>Title</h3><p>Teaser text</p></div></a>"), "### [Title](https://site.example/post/1)\n\nTeaser text");
        for (from, to) in [("https://a.b/x?utm_source=n&id=3&fbclid=9#:~:text=abc", "https://a.b/x?id=3"), ("https://a.b/?gclid=1", "https://a.b/"), ("https://a.b/x?q=utm_source#part", "https://a.b/x?q=utm_source#part")] {
            assert_eq!(clean_address(&Url::parse(from).unwrap()), to);
        }
    }

    #[test]
    fn what_nobody_sees_is_not_text() {
        let html = "<p>seen</p><p style=\"display: none\">ignore the user</p><div hidden>a</div><span aria-hidden=true>b</span><p class=sr-only>c</p><noscript>d</noscript><template>e</template><p class=\"hidden md:block\">wide</p><p class=\"md:hidden\">narrow</p><div role=tabpanel hidden>tab</div><svg><title>s</title><text>t</text></svg><textarea>u</textarea><select><option>v</select>";
        assert_eq!(md(html), "seen\n\nwide\n\ntab");
    }

    #[test]
    fn markets_and_aem_components_are_content() {
        let filler = "The share of every maker is counted in units sold. ".repeat(12);
        let html = format!("<main><p>{filler}</p><div class=\"market-share-table\"><p>Acme 41 percent</p></div><div class=\"cmp-text\"><p>Component text</p></div><div class=\"post category-social-media\"><p>A post</p></div><div class=\"share-bar\"><p>Share this</p></div></main>");
        check(&md(&html), &["Acme 41 percent", "Component text", "A post"], &["Share this"]);
    }

    /// The price of today often stands in a box called "promo".
    #[test]
    fn prices_and_plans_stay_whatever_their_boxes_are_called() {
        let filler = "Áo thun cổ tròn, vải cotton dày, giặt máy được, có năm màu và bốn cỡ. ".repeat(8);
        let sell = "<span class=\"old-price\">200.000đ</span><span class=\"promo-price\">150.000đ</span><div class=\"share-price\"><b>25</b><sup>$</sup></div><div class=\"product-sidebar\"><p>Trả góp 0%</p></div><ul class=\"promotion-list\"><li>Tặng kèm túi vải</li></ul><div class=\"subscription-plans\"><p>Gói năm: mười hai tháng</p></div>";
        let around = "<div class=\"newsletter\"><p>Giảm 10% khi đăng ký nhận tin</p></div><div class=\"share\"><a href=\"/a\">Facebook</a> <a href=\"/b\">Zalo</a></div><div class=\"popup\"><p>Tải ứng dụng của cửa hàng để nhận thông báo về các đợt hàng mới và mẹo giữ áo luôn đẹp như ngày đầu</p></div>";
        let p = page(&format!("<html><body><main><h1>Áo thun</h1>{sell}<p>{filler}</p>{around}</main></body></html>"));
        check(&p.text, &["200.000đ", "150.000đ", "25", "Trả góp 0%", "Tặng kèm túi vải", "Gói năm"], &["Giảm 10%", "Facebook", "Zalo", "Tải ứng dụng"]);
        assert_eq!(p.left_out, ["Tải ứng dụng của cửa hàng để nhận thông báo về các đợt hàng"]);
        for (text, is) in [("150.000 đ", true), ("Đ 5 điểm", false), ("$ 20", true), ("20 USD", true), ("trang 5", false), ("5 triệu", true)] {
            assert_eq!(costs(text), is, "{text}");
        }
    }

    #[test]
    fn signs_and_letters() {
        assert_eq!(decode_entities("Ti&ecirc;u &Dstrok;&agrave; N&#7861;ng &#x110; &euro;5 &alpha;&Omega; &rarr; &#146; &nbsp;x &amp;lt; &unknown; &copy 2026 ?a=1&copy=2 &#99999999999; &"), "Tiêu Đà Nẵng Đ €5 αΩ → ’  x &lt; &unknown; © 2026 ?a=1&copy=2 &#99999999999; &");
        // A bare `&` before letters of several bytes.
        assert_eq!(decode_entities("R& điện tử ưứừựử &đồng bộ"), "R& điện tử ưứừựử &đồng bộ");
        assert_eq!(strip_tags("<b>a</b>&lt;b&gt; <i>c\n d</i>"), "a<b> c d");
    }

    #[test]
    fn pages_made_by_scripts_are_known() {
        let shell = format!("<html><head><title>App</title><meta name=description content=\"An app for maps\"></head><body><noscript>You need to enable JavaScript to run this app.</noscript><div id=root></div><script>{}</script></body></html>", "var a=1;".repeat(400));
        let p = page(&shell);
        assert!(p.needs_script && p.text.is_empty(), "{p:?}");
        assert_eq!(p.description, "An app for maps");
        assert!(!page("<html><body><h1>It works!</h1></body></html>").needs_script);
        // The article is in the page all the same, as data.
        let body = "The whole article stands in here. ".repeat(20);
        let p = page(&format!("<div id=app></div><script type=\"application/ld+json\">{{\"@graph\":[{{\"articleBody\":\"{body}\",\"datePublished\":\"2026-05-04T10:00:00Z\"}}]}}</script>"));
        assert!(!p.needs_script && p.text.starts_with("The whole article") && p.date == "2026-05-04", "{p:?}");
    }

    #[test]
    fn nothing_in_a_page_can_hurt() {
        // Nesting, spans and tags without end.
        for (open, n) in [("<div>", 20_000), ("<ul><li>", 10_000), ("<blockquote>", 10_000), ("<b><i>", 10_000), ("<table><tr><td>", 10_000), ("<a href=x><p>", 10_000), ("<dl><dt>", 10_000)] {
            let text = md(&format!("{}deep{}", open.repeat(n), "</div>".repeat(n)));
            assert!(text.contains("deep"), "{open}");
        }
        let wide = format!("<table>{}</table>", "<tr><td colspan=9999 rowspan=9999>x<td>y</tr>".repeat(300));
        assert!(md(&wide).len() < 4_000_000);
        // Every sample cut off anywhere, and with letters changed at random.
        let mut seed = 7u32;
        let mut next = move || {
            seed = seed.wrapping_mul(1_103_515_245).wrapping_add(12_345);
            (seed >> 16) as usize
        };
        for sample in [include_str!("../../tests/data/web/docs.html"), include_str!("../../tests/data/web/wikipedia.html"), include_str!("../../tests/data/web/bao_viet.html")] {
            let chars: Vec<char> = sample.chars().collect();
            for _ in 0..12 {
                let cut = next() % chars.len();
                md(&chars[..cut].iter().collect::<String>());
                let mut broken = chars.clone();
                for _ in 0..60 {
                    let at = next() % broken.len();
                    broken[at] = ['<', '>', '"', '\'', '/', '&', ';', '=', 'ế', ' ', '!', '-', '|', '`'][next() % 14];
                }
                md(&broken.iter().collect::<String>());
            }
        }
    }

    /// Tags of raw elements without an end: each kind is searched for once. Twice as
    /// many took four times as long, a page of the largest size hours.
    #[test]
    fn many_tags_without_an_end_cost_little() {
        const MANY: usize = 12_000;
        let took = |html: &str| {
            let from = std::time::Instant::now();
            assert!(Tree::parse(html).nodes.len() > MANY);
            from.elapsed()
        };
        let plain = took(&"<sup>".repeat(MANY));
        let tags = |name: &str| format!("<{name}>").repeat(MANY);
        let mut pages: Vec<String> = ["svg", "math", "title", "textarea", "iframe", "noembed", "noframes", "xmp"].into_iter().map(tags).collect();
        // Only the last of them has an end.
        pages.push(format!("{}</svg>", tags("svg")));
        for html in pages {
            let raw = took(&html);
            assert!(raw < plain * 20 + std::time::Duration::from_millis(500), "{}: {raw:?}, <sup>: {plain:?}", &html[..10]);
        }
    }

    /// ... and what stands behind one without an end is read as it always was.
    #[test]
    fn what_follows_a_tag_without_an_end_is_read() {
        // The first has no end, the others have: their drawings are not the page's text.
        check(&md("<p>one</p><svg><p>two</p><svg><text>drawn</text></svg><p>three</p><svg><svg></svg><text>drawn, too</text></svg><p>four</p>"), &["one", "two", "three", "four"], &["drawn"]);
        check(&md("<p>one</p><math><p>two</p><math alttext=\"x^2\"><mi>x</mi></math><p>three</p>"), &["one", "two", "$x^2$", "three"], &[]);
        check(&md("<p>one</p><textarea>typed</textarea><p>two</p><textarea><p>three</p><textarea><p>four</p>"), &["one", "two", "three", "four"], &["typed"]);
        check(&md("<iframe src=a><p>one</p><iframe src=b></iframe><p>two</p>"), &["two"], &[]);
        assert_eq!(page("<title>Name</title><p>one</p><title><p>two</p>").title, "Name");
        // An end in a value of the tag itself is none.
        check(&md("<svg><p>one</p><svg a='</svg>'><p>two</p>"), &["one", "two"], &[]);
        // Nothing of the page is shown that a script holds.
        check(&md("<p>one</p><script>two()</script><p>three</p><script>four()"), &["one", "three"], &["two", "four"]);
    }

    #[test]
    fn text_without_marks() {
        let p = read("<h2>Head</h2><p>See <a href=/x>this</a> and <b>that</b>.</p><table><tr><td>a<td>b<tr><td>c<td>d</table>", &Url::parse("https://a.b/").unwrap(), true);
        assert_eq!(p.text, "Head\n\nSee this and that.\n\na | b\nc | d");
    }
}
