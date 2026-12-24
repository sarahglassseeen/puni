//! Text extraction for PDF and Office (DOCX/XLSX/PPTX) files, used by
//! `read_file`, `grep` and `web_fetch`. Office files are zip archives of XML
//! parts; PDF text comes from lopdf.

use quick_xml::events::Event;
use quick_xml::Reader;
use std::collections::HashMap;
use std::io::{Cursor, Read, Seek};
use std::path::Path;
use std::time::Instant;

/// Largest XML part we will inflate from an Office archive (zip-bomb guard).
const MAX_PART_BYTES: u64 = 64 * 1024 * 1024;
/// Most text taken out of one workbook.
const MAX_SHEET_TEXT: usize = 64 * 1024 * 1024;

/// One extracted line with a source locator such as `page=3,line=2`,
/// `sheet='Data',row=7` or `slide=2`.
#[derive(Debug, Clone, Default)]
pub struct DocLine {
    pub text: String,
    pub locator: String,
    /// What is shown in front of it where a document is read, not where it is
    /// searched: the number of a row in its sheet.
    pub front: String,
}

impl DocLine {
    /// The line as it is read.
    pub fn shown(&self) -> String {
        format!("{}{}", self.front, self.text)
    }
}

pub fn is_office(ext: &str) -> bool {
    matches!(ext, "docx" | "xlsx" | "pptx")
}

pub fn is_document(ext: &str) -> bool {
    ext == "pdf" || is_office(ext)
}

pub fn ext_of(path: &Path) -> String {
    path.extension().and_then(|e| e.to_str()).unwrap_or("").to_ascii_lowercase()
}

/// Extracted lines of a DOCX/XLSX/PPTX file, with section headers
/// (`--- Sheet: X ---`, `--- Slide N ---`) as their own lines.
pub fn office_lines(path: &Path) -> Result<Vec<DocLine>, String> {
    let file = std::fs::File::open(path).map_err(|e| e.to_string())?;
    lines_of(Box::new(file), &ext_of(path))
}

/// [`office_lines`] for a file in memory; `ext` as [`office_kind`] gives it.
pub fn office_lines_in(bytes: Vec<u8>, ext: &str) -> Result<Vec<DocLine>, String> {
    lines_of(Box::new(Cursor::new(bytes)), ext)
}

/// What an Office file is, by its content and not by its name.
pub fn office_kind(bytes: &[u8]) -> Option<&'static str> {
    let zip = zip::ZipArchive::new(Cursor::new(bytes)).ok()?;
    let has = |name: &str| zip.file_names().any(|n| n == name);
    [("word/document.xml", "docx"), ("xl/workbook.xml", "xlsx"), ("ppt/presentation.xml", "pptx")].into_iter().find(|(part, _)| has(part)).map(|(_, ext)| ext)
}

fn lines_of(source: Box<dyn Source>, ext: &str) -> Result<Vec<DocLine>, String> {
    let mut zip = zip::ZipArchive::new(source).map_err(|e| format!("failed to open {}: {e}", ext.to_uppercase()))?;
    match ext {
        "docx" => docx_lines(&mut zip),
        "xlsx" => xlsx_lines(&mut zip),
        "pptx" => pptx_lines(&mut zip),
        other => Err(format!("Unsupported file format: .{other}")),
    }
}

/// A file on disk, or bytes in memory.
trait Source: Read + Seek {}
impl<T: Read + Seek> Source for T {}
type Zip = zip::ZipArchive<Box<dyn Source>>;

fn read_part(zip: &mut Zip, name: &str) -> Option<String> {
    let f = zip.by_name(name).ok()?;
    let mut s = String::new();
    f.take(MAX_PART_BYTES).read_to_string(&mut s).ok()?;
    Some(s)
}

fn local(name: &[u8]) -> &[u8] {
    match name.iter().position(|&b| b == b':') {
        Some(i) => &name[i + 1..],
        None => name,
    }
}

fn attr(e: &quick_xml::events::BytesStart, key: &[u8]) -> Option<String> {
    e.attributes().flatten().find(|a| a.key.as_ref() == key || local(a.key.as_ref()) == key).and_then(|a| a.unescape_value().ok().map(|v| v.into_owned()))
}

/// Paragraph texts from a WordprocessingML/DrawingML part: `para` is the
/// paragraph element's local name (`p`), `text` the run text (`t`).
fn paragraphs(xml: &str) -> Vec<String> {
    let mut reader = Reader::from_str(xml);
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut in_text = false;
    let mut in_para = false;
    loop {
        match reader.read_event() {
            Ok(Event::Start(e)) => match local(e.name().as_ref()) {
                b"p" => {
                    in_para = true;
                    cur.clear();
                }
                b"t" => in_text = true,
                _ => {}
            },
            Ok(Event::Empty(e)) => match local(e.name().as_ref()) {
                b"tab" => cur.push('\t'),
                b"br" | b"cr" => cur.push('\n'),
                _ => {}
            },
            Ok(Event::Text(t)) if in_text => {
                if let Ok(s) = t.unescape() {
                    cur.push_str(&s);
                }
            }
            Ok(Event::End(e)) => match local(e.name().as_ref()) {
                b"t" => in_text = false,
                b"p" if in_para => {
                    in_para = false;
                    for l in cur.split('\n') {
                        out.push(l.trim_end().to_string());
                    }
                    cur.clear();
                }
                _ => {}
            },
            Ok(Event::Eof) | Err(_) => break,
            _ => {}
        }
    }
    out
}

fn docx_lines(zip: &mut Zip) -> Result<Vec<DocLine>, String> {
    let xml = read_part(zip, "word/document.xml").ok_or("missing word/document.xml")?;
    let mut out = Vec::new();
    for (i, p) in paragraphs(&xml).into_iter().enumerate() {
        if p.trim().is_empty() {
            continue;
        }
        out.push(DocLine { text: p, locator: format!("paragraph={}", i + 1), ..Default::default() });
    }
    Ok(out)
}

fn pptx_lines(zip: &mut Zip) -> Result<Vec<DocLine>, String> {
    let mut slides: Vec<(u32, String)> = (0..zip.len())
        .filter_map(|i| zip.name_for_index(i).map(str::to_string))
        .filter_map(|n| {
            let num = n.strip_prefix("ppt/slides/slide")?.strip_suffix(".xml")?.parse::<u32>().ok()?;
            Some((num, n))
        })
        .collect();
    slides.sort();
    let mut out = Vec::new();
    for (num, name) in slides {
        let Some(xml) = read_part(zip, &name) else { continue };
        out.push(DocLine { text: format!("--- Slide {num} ---"), locator: format!("slide={num}"), ..Default::default() });
        for p in paragraphs(&xml) {
            if !p.trim().is_empty() {
                out.push(DocLine { text: p, locator: format!("slide={num}"), ..Default::default() });
            }
        }
    }
    Ok(out)
}

/// How a number is shown: Excel keeps a date as the days since 1900.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
enum Shown {
    #[default]
    Number,
    Date,
    Time,
    DateTime,
    /// Hours that go on behind 24: `[h]:mm`.
    Hours,
}

/// What a number format makes of a number.
fn shown_as(code: &str) -> Shown {
    let mut plain = String::new();
    let mut hours = false;
    let mut chars = code.split(';').next().unwrap_or("").chars();
    while let Some(c) = chars.next() {
        match c {
            '"' => _ = chars.by_ref().find(|c| *c == '"'),
            '\\' | '_' | '*' => _ = chars.next(),
            '[' => {
                let inner: String = chars.by_ref().take_while(|c| *c != ']').collect();
                hours |= !inner.is_empty() && inner.chars().all(|c| matches!(c.to_ascii_lowercase(), 'h' | 'm' | 's'));
            }
            c => plain.push(c.to_ascii_lowercase()),
        }
    }
    if hours {
        return Shown::Hours;
    }
    if plain.contains("general") {
        return Shown::Number;
    }
    let time = plain.contains(['h', 's']);
    let date = plain.contains(['y', 'd']) || plain.contains('m') && !time;
    match (date, time) {
        (true, true) => Shown::DateTime,
        (true, false) => Shown::Date,
        (false, true) => Shown::Time,
        _ => Shown::Number,
    }
}

/// How the numbers of each cell style are shown (`xl/styles.xml`).
fn styles_of(xml: &str) -> Vec<Shown> {
    let mut custom: HashMap<String, Shown> = HashMap::new();
    let mut out = Vec::new();
    let mut in_cells = false;
    let mut reader = Reader::from_str(xml);
    loop {
        match reader.read_event() {
            Ok(Event::Start(e)) | Ok(Event::Empty(e)) => match local(e.name().as_ref()) {
                b"numFmt" => {
                    if let (Some(id), Some(code)) = (attr(&e, b"numFmtId"), attr(&e, b"formatCode")) {
                        custom.insert(id, shown_as(&code));
                    }
                }
                b"cellXfs" => in_cells = true,
                b"xf" if in_cells => {
                    let id = attr(&e, b"numFmtId").unwrap_or_default();
                    out.push(custom.get(&id).copied().unwrap_or_else(|| match id.parse().unwrap_or(0) {
                        14..=17 | 27..=31 | 36 | 50..=58 => Shown::Date,
                        18..=21 | 32..=35 | 45 | 47 => Shown::Time,
                        22 => Shown::DateTime,
                        46 => Shown::Hours,
                        _ => Shown::Number,
                    }));
                }
                _ => {}
            },
            Ok(Event::End(e)) if local(e.name().as_ref()) == b"cellXfs" => break,
            Ok(Event::Eof) | Err(_) => break,
            _ => {}
        }
    }
    out
}

/// A number as its cell shows it, dates as 2026-12-31. `old`: the days are
/// counted from 1904.
fn as_shown(val: &str, how: Shown, old: bool) -> String {
    let Ok(n) = val.trim().parse::<f64>() else { return val.to_string() };
    let clock = |secs: i64| {
        let (h, m, s) = (secs / 3_600, secs / 60 % 60, secs % 60);
        if s == 0 { format!("{h:02}:{m:02}") } else { format!("{h:02}:{m:02}:{s:02}") }
    };
    let (mut days, mut secs) = (n.floor() as i64, ((n - n.floor()) * 86_400.0).round() as i64);
    if secs >= 86_400 {
        (days, secs) = (days + 1, 0);
    }
    // (Excel takes 1900 for a leap year: its days before March are one off.)
    let from = if old { chrono::NaiveDate::from_ymd_opt(1904, 1, 1) } else { chrono::NaiveDate::from_ymd_opt(1899, 12, if days < 60 { 31 } else { 30 }) };
    let date = || (0..2_958_466).contains(&days).then(|| from?.checked_add_signed(chrono::Duration::days(days))).flatten().map(|d| d.format("%Y-%m-%d").to_string());
    let shown = match how {
        Shown::Number => None,
        Shown::Hours => (n >= 0.0).then(|| clock(days * 86_400 + secs)),
        Shown::Time if days == 0 => Some(clock(secs)),
        Shown::Date if secs == 0 => date(),
        Shown::Time | Shown::Date | Shown::DateTime => date().map(|d| if secs == 0 { d } else { format!("{d} {}", clock(secs)) }),
    };
    shown.unwrap_or_else(|| {
        // 0.30000000000000004: Excel shows fifteen figures.
        let long = val.chars().filter(char::is_ascii_digit).count() > 15 && val.contains('.') && !val.contains(['e', 'E']);
        if long { format!("{:.*}", 14usize.saturating_sub(n.abs().log10().max(0.0) as usize), n).trim_end_matches('0').trim_end_matches('.').to_string() } else { val.trim().to_string() }
    })
}

/// `0` is A, `27` is AB.
fn col_name(mut i: usize) -> String {
    let mut out = Vec::new();
    loop {
        out.push(b'A' + (i % 26) as u8);
        if i < 26 {
            break;
        }
        i = i / 26 - 1;
    }
    out.reverse();
    String::from_utf8(out).unwrap_or_default()
}

fn col_index(cell_ref: &str) -> usize {
    let mut n = 0usize;
    for c in cell_ref.chars().take_while(|c| c.is_ascii_alphabetic()) {
        n = n.saturating_mul(26).saturating_add(c.to_ascii_uppercase() as usize - 'A' as usize + 1);
    }
    n.saturating_sub(1)
}

fn xlsx_lines(zip: &mut Zip) -> Result<Vec<DocLine>, String> {
    // Shared strings.
    let mut shared: Vec<String> = Vec::new();
    if let Some(xml) = read_part(zip, "xl/sharedStrings.xml") {
        let mut reader = Reader::from_str(&xml);
        let (mut cur, mut in_si, mut in_t) = (String::new(), false, false);
        loop {
            match reader.read_event() {
                Ok(Event::Start(e)) => match local(e.name().as_ref()) {
                    b"si" => {
                        in_si = true;
                        cur.clear();
                    }
                    b"t" => in_t = true,
                    _ => {}
                },
                Ok(Event::Text(t)) if in_si && in_t => {
                    if let Ok(s) = t.unescape() {
                        cur.push_str(&s);
                    }
                }
                Ok(Event::End(e)) => match local(e.name().as_ref()) {
                    b"t" => in_t = false,
                    b"si" => {
                        in_si = false;
                        shared.push(std::mem::take(&mut cur));
                    }
                    _ => {}
                },
                Ok(Event::Eof) | Err(_) => break,
                _ => {}
            }
        }
    }
    // Sheet names in workbook order -> part paths through the relationships.
    let mut rels: HashMap<String, String> = HashMap::new();
    if let Some(xml) = read_part(zip, "xl/_rels/workbook.xml.rels") {
        let mut reader = Reader::from_str(&xml);
        loop {
            match reader.read_event() {
                Ok(Event::Empty(e)) | Ok(Event::Start(e)) if local(e.name().as_ref()) == b"Relationship" => {
                    if let (Some(id), Some(target)) = (attr(&e, b"Id"), attr(&e, b"Target")) {
                        let t = target.trim_start_matches('/');
                        let full = if t.starts_with("xl/") { t.to_string() } else { format!("xl/{t}") };
                        rels.insert(id, full);
                    }
                }
                Ok(Event::Eof) | Err(_) => break,
                _ => {}
            }
        }
    }
    let styles = read_part(zip, "xl/styles.xml").map(|x| styles_of(&x)).unwrap_or_default();
    let mut from_1904 = false;
    let mut sheets: Vec<(String, String)> = Vec::new();
    if let Some(xml) = read_part(zip, "xl/workbook.xml") {
        let mut reader = Reader::from_str(&xml);
        let mut idx = 0;
        loop {
            match reader.read_event() {
                Ok(Event::Empty(e)) | Ok(Event::Start(e)) if local(e.name().as_ref()) == b"sheet" => {
                    idx += 1;
                    let name = attr(&e, b"name").unwrap_or_else(|| format!("Sheet{idx}"));
                    let part = attr(&e, b"id").and_then(|id| rels.get(&id).cloned()).unwrap_or_else(|| format!("xl/worksheets/sheet{idx}.xml"));
                    let hidden = attr(&e, b"state").is_some_and(|s| s.to_ascii_lowercase().contains("hidden"));
                    sheets.push((if hidden { format!("{name} (hidden)") } else { name }, part));
                }
                Ok(Event::Empty(e)) | Ok(Event::Start(e)) if local(e.name().as_ref()) == b"workbookPr" => {
                    from_1904 = attr(&e, b"date1904").is_some_and(|v| v == "1" || v.eq_ignore_ascii_case("true"));
                }
                Ok(Event::Eof) | Err(_) => break,
                _ => {}
            }
        }
    }
    let mut out = Vec::new();
    let mut size = 0;
    for (name, part) in sheets {
        let Some(xml) = read_part(zip, &part) else { continue };
        out.push(DocLine { text: format!("--- Sheet: {name} ---"), locator: format!("sheet={name:?}"), ..Default::default() });
        // Which column is which, once the rows are known.
        let head = out.len();
        let mut widest = 0;
        // The first formula, how many there are, and the ones others share.
        let (mut first, mut formulas) = (None::<String>, 0usize);
        let mut shared_formulas: HashMap<String, String> = HashMap::new();
        let (mut in_f, mut formula, mut share, mut cell_ref, mut style) = (false, String::new(), None::<String>, String::new(), 0usize);
        let mut reader = Reader::from_str(&xml);
        let mut row: Vec<String> = Vec::new();
        let mut row_num = 0u32;
        let (mut cell_col, mut cell_type, mut val) = (0usize, String::new(), String::new());
        let (mut in_v, mut in_is_t) = (false, false);
        loop {
            match reader.read_event() {
                Ok(Event::Start(e)) => match local(e.name().as_ref()) {
                    b"row" => {
                        row.clear();
                        row_num = attr(&e, b"r").and_then(|r| r.parse().ok()).unwrap_or(row_num.saturating_add(1));
                    }
                    b"c" => {
                        cell_ref = attr(&e, b"r").unwrap_or_default();
                        cell_col = if cell_ref.is_empty() { row.len() } else { col_index(&cell_ref) };
                        cell_type = attr(&e, b"t").unwrap_or_default();
                        style = attr(&e, b"s").and_then(|s| s.parse().ok()).unwrap_or(0);
                        val.clear();
                        formula.clear();
                        share = None;
                    }
                    b"f" => {
                        in_f = true;
                        share = attr(&e, b"si");
                    }
                    b"v" => in_v = true,
                    b"t" => in_is_t = true,
                    _ => {}
                },
                Ok(Event::Empty(e)) if local(e.name().as_ref()) == b"f" => {
                    formula = attr(&e, b"si").and_then(|s| shared_formulas.get(&s).cloned()).unwrap_or_default();
                }
                Ok(Event::Text(t)) if in_f => {
                    if let Ok(s) = t.unescape() {
                        formula.push_str(&s);
                    }
                }
                Ok(Event::Text(t)) if in_v || in_is_t => {
                    if let Ok(s) = t.unescape() {
                        val.push_str(&s);
                    }
                }
                Ok(Event::End(e)) => match local(e.name().as_ref()) {
                    b"v" => in_v = false,
                    b"t" => in_is_t = false,
                    b"f" => {
                        in_f = false;
                        if let Some(s) = share.take().filter(|_| !formula.is_empty()) {
                            shared_formulas.insert(s, format!("{formula} (from {cell_ref})"));
                        }
                    }
                    b"c" => {
                        if !formula.is_empty() {
                            formulas += 1;
                            first.get_or_insert_with(|| format!("{cell_ref}: ={formula}"));
                        }
                        let text = match cell_type.as_str() {
                            // Never calculated: a program wrote it, and nobody has opened it since.
                            _ if val.trim().is_empty() && !formula.is_empty() => format!("={formula}"),
                            "s" => val.trim().parse::<usize>().ok().and_then(|i| shared.get(i).cloned()).unwrap_or_default(),
                            "b" => if val.trim() == "1" { "TRUE".into() } else { "FALSE".into() },
                            "" | "n" => as_shown(&val, styles.get(style).copied().unwrap_or_default(), from_1904),
                            _ => val.clone(),
                        };
                        if cell_col < 16_384 {
                            if row.len() <= cell_col {
                                row.resize(cell_col + 1, String::new());
                            }
                            row[cell_col] = text.replace(['\t', '\n', '\r'], " ");
                        }
                    }
                    b"row" => {
                        while row.last().is_some_and(|c| c.is_empty()) {
                            row.pop();
                        }
                        if !row.is_empty() {
                            let text = row.join("\t");
                            size += text.len();
                            if size > MAX_SHEET_TEXT {
                                return Ok(out);
                            }
                            widest = widest.max(row.len());
                            out.push(DocLine { text, locator: format!("sheet={name:?},row={row_num}"), front: format!("{row_num}\t") });
                        }
                    }
                    _ => {}
                },
                Ok(Event::Eof) | Err(_) => break,
                _ => {}
            }
        }
        if widest > 0 {
            let columns: Vec<String> = (0..widest.min(60)).map(col_name).collect();
            out.insert(head, DocLine { front: format!("row\t{}{}", columns.join("\t"), if widest > 60 { "\t…" } else { "" }), ..Default::default() });
        }
        if let Some(f) = first {
            let what = if formulas == 1 { "1 cell holds a formula".to_string() } else { format!("{formulas} cells hold formulas, the first") };
            out.push(DocLine { front: format!("({what}: {f})"), ..Default::default() });
        }
    }
    Ok(out)
}

// ---------------------------------------------------------------- PDF

pub struct PdfExtract {
    pub text: String,
    pub start_page: usize, // 0-based
    pub end_page: usize,   // 0-based, inclusive
    pub total_pages: usize,
    pub truncated: bool,
}

/// Parse `"7"` or `"1-5"` (1-based) into a 0-based inclusive range.
pub fn parse_page_range(spec: Option<&str>, total: usize, max_pages: usize) -> Result<(usize, usize), String> {
    if total == 0 {
        return Ok((0, 0));
    }
    let Some(spec) = spec.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok((0, (max_pages.min(total)) - 1));
    };
    let (a, b) = match spec.split_once('-') {
        Some((a, b)) => (a.trim(), b.trim()),
        None => (spec, spec),
    };
    let a: usize = a.parse().map_err(|_| "expected a page number or range like '1-5'".to_string())?;
    let b: usize = if b.is_empty() { total } else { b.parse().map_err(|_| "expected a page number or range like '1-5'".to_string())? };
    if a == 0 || b < a {
        return Err("pages are 1-based and the range must not be reversed".into());
    }
    if a > total {
        return Err(format!("the document has {total} pages"));
    }
    if b - a + 1 > max_pages {
        return Err(format!("at most {max_pages} pages per request"));
    }
    Ok((a - 1, b.min(total) - 1))
}

fn load_pdf(path: &Path) -> Result<lopdf::Document, String> {
    unlocked(lopdf::Document::load(path).map_err(|e| format!("failed to open PDF: {e}"))?)
}

/// A PDF nobody can read without its password has no pages here: that is not
/// the same as an empty one.
fn unlocked(doc: lopdf::Document) -> Result<lopdf::Document, String> {
    if doc.trailer.has(b"Encrypt") && !doc.was_encrypted() {
        return Err("it is locked with a password, or in a way PUNI cannot read: ask the user for a copy without a password".into());
    }
    Ok(doc)
}

/// Text of each page in the range, as `(page_index, text)`.
pub fn pdf_page_texts(path: &Path, pages: Option<&str>, max_pages: usize) -> Result<(Vec<(usize, String)>, usize), String> {
    let doc = load_pdf(path)?;
    let page_nums: Vec<u32> = doc.get_pages().keys().copied().collect();
    let total = page_nums.len();
    let (start, end) = parse_page_range(pages, total, max_pages)?;
    let mut out = Vec::new();
    if total == 0 {
        return Ok((out, 0));
    }
    for idx in start..=end {
        let text = doc.extract_text(&[page_nums[idx]]).unwrap_or_default();
        out.push((idx, text.replace("\r\n", "\n")));
    }
    Ok((out, total))
}

/// The text of every page of a PDF in memory, as far as it can be read before
/// `until`, and how many pages it has.
pub fn pdf_texts_in(bytes: &[u8], until: Instant) -> Result<(Vec<String>, usize), String> {
    let doc = unlocked(lopdf::Document::load_mem(bytes).map_err(|e| format!("failed to open PDF: {e}"))?)?;
    let pages: Vec<u32> = doc.get_pages().keys().copied().collect();
    let mut out = Vec::new();
    for n in &pages {
        if Instant::now() > until {
            break;
        }
        out.push(doc.extract_text(&[*n]).unwrap_or_default().replace("\r\n", "\n"));
    }
    Ok((out, pages.len()))
}

pub fn pdf_pages(path: &Path, pages: Option<&str>, max_pages: usize, max_chars: usize) -> Result<PdfExtract, String> {
    let (texts, total) = pdf_page_texts(path, pages, max_pages)?;
    let mut text = String::new();
    let mut truncated = false;
    let start_page = texts.first().map(|t| t.0).unwrap_or(0);
    let mut end_page = start_page;
    let any_text = texts.iter().any(|(_, t)| !t.trim().is_empty());
    for (idx, body) in texts {
        let block = format!("--- Page {} ---\n{}", idx + 1, body.trim_end());
        let sep = if text.is_empty() { 0 } else { 2 };
        if text.chars().count() + sep + block.chars().count() > max_chars {
            if text.is_empty() {
                text = block.chars().take(max_chars).collect();
                truncated = true;
                end_page = idx;
            }
            break;
        }
        if sep > 0 {
            text.push_str("\n\n");
        }
        text.push_str(&block);
        end_page = idx;
    }
    if !any_text {
        text.clear();
    }
    Ok(PdfExtract { text, start_page, end_page, total_pages: total, truncated })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn a_workbook_is_read_as_people_see_it() {
        let path = std::env::temp_dir().join(format!("puni-xlsx-{}.xlsx", uuid::Uuid::new_v4().simple()));
        // Styles: plain, a date, a date of the owner's own, a time, both, hours
        // that go on, money.
        let styles = r##"<styleSheet><numFmts><numFmt numFmtId="164" formatCode="[$-42A]dd/mm/yyyy;@"/><numFmt numFmtId="165" formatCode="[h]:mm"/><numFmt numFmtId="166" formatCode="#,##0\ &quot;đồng&quot;"/></numFmts><cellStyleXfs><xf numFmtId="14"/></cellStyleXfs><cellXfs><xf numFmtId="0"/><xf numFmtId="14"/><xf numFmtId="164"/><xf numFmtId="20"/><xf numFmtId="22"/><xf numFmtId="165"/><xf numFmtId="166"/></cellXfs></styleSheet>"##;
        let sheet = r#"<worksheet><sheetData>
<row r="1"><c r="A1" t="inlineStr"><is><t>Ngày</t></is></c><c r="B1" t="inlineStr"><is><t>Tiền</t></is></c></row>
<row r="4"><c r="A4" s="1"><v>46387</v></c><c r="B4" s="6"><v>150000.5</v></c><c r="C4" s="3"><v>0.354166666666667</v></c><c r="D4" s="4"><v>46379.354166666664</v></c><c r="E4" s="5"><v>1.25</v></c></row>
<row r="5"><c r="A5" s="2"><v>31412</v></c><c r="B5"><f>SUM(B2:B4)</f><v>300001</v></c><c r="C5"><f t="shared" ref="C5:C6" si="0">A5*2</f></c><c r="D5"><v>0.30000000000000004</v></c><c r="E5" t="b"><v>1</v></c></row>
<row r="6"><c r="C6"><f t="shared" si="0"/></c><c r="D6" t="e"><v>#DIV/0!</v></c></row>
</sheetData></worksheet>"#;
        make_zip(&path, &[
            ("xl/workbook.xml", r#"<workbook xmlns:r="r"><sheets><sheet name="Sổ" sheetId="1" r:id="rId1"/><sheet name="Nháp" sheetId="2" state="hidden" r:id="rId2"/></sheets></workbook>"#),
            ("xl/_rels/workbook.xml.rels", r#"<Relationships><Relationship Id="rId1" Target="worksheets/sheet1.xml"/><Relationship Id="rId2" Target="worksheets/sheet2.xml"/></Relationships>"#),
            ("xl/styles.xml", styles),
            ("xl/worksheets/sheet1.xml", sheet),
            ("xl/worksheets/sheet2.xml", "<worksheet><sheetData/></worksheet>"),
        ]);
        let shown: Vec<String> = office_lines(&path).unwrap().iter().map(DocLine::shown).collect();
        assert_eq!(shown, [
            "--- Sheet: Sổ ---",
            "row\tA\tB\tC\tD\tE",
            "1\tNgày\tTiền",
            "4\t2026-12-31\t150000.5\t08:30\t2026-12-23 08:30\t30:00",
            "5\t1985-12-31\t300001\t=A5*2\t0.3\tTRUE",
            "6\t\t\t=A5*2 (from C5)\t#DIV/0!",
            "(3 cells hold formulas, the first: B5: =SUM(B2:B4))",
            "--- Sheet: Nháp (hidden) ---",
        ]);
        let _ = std::fs::remove_file(&path);
        assert_eq!((as_shown("61", Shown::Date, false), as_shown("59", Shown::Date, false), as_shown("0", Shown::Date, true)), ("1900-03-01".into(), "1900-02-28".into(), "1904-01-01".into()));
        assert_eq!((as_shown("-1", Shown::Date, false).as_str(), as_shown("abc", Shown::Date, false).as_str(), as_shown("1E+20", Shown::Number, false).as_str()), ("-1", "abc", "1E+20"));
        assert_eq!([0, 25, 26, 27, 701, 702].map(col_name), ["A", "Z", "AA", "AB", "ZZ", "AAA"].map(String::from));
        for (code, how) in [("General", Shown::Number), ("0.00E+00", Shown::Number), ("#,##0.00 [$₫-42A]", Shown::Number), ("_-* #,##0\\ _₫_-", Shown::Number), ("d-mmm-yy", Shown::Date), ("mm:ss.0", Shown::Time), ("h:mm AM/PM", Shown::Time), ("yyyy-mm-dd hh:mm", Shown::DateTime), ("[Red]0%", Shown::Number), ("0 \"ngày\"", Shown::Number), ("[mm]:ss", Shown::Hours)] {
            assert_eq!(shown_as(code), how, "{code}");
        }
    }

    fn make_zip(path: &Path, parts: &[(&str, &str)]) {
        let f = std::fs::File::create(path).unwrap();
        let mut z = zip::ZipWriter::new(f);
        for (name, body) in parts {
            z.start_file(*name, zip::write::SimpleFileOptions::default()).unwrap();
            z.write_all(body.as_bytes()).unwrap();
        }
        z.finish().unwrap();
    }

    #[test]
    fn docx_xlsx_pptx_text() {
        let dir = std::env::temp_dir().join(format!("punibot-docs-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&dir).unwrap();
        let docx = dir.join("a.docx");
        make_zip(&docx, &[("word/document.xml", r#"<w:document xmlns:w="x"><w:body><w:p><w:r><w:t>Xin chào</w:t></w:r><w:r><w:tab/><w:t xml:space="preserve"> &amp; bạn</w:t></w:r></w:p><w:p/><w:p><w:r><w:t>Line two</w:t></w:r></w:p></w:body></w:document>"#)]);
        let lines = office_lines(&docx).unwrap();
        assert_eq!(lines.iter().map(|l| l.text.as_str()).collect::<Vec<_>>(), vec!["Xin chào\t & bạn", "Line two"]);

        let xlsx = dir.join("b.xlsx");
        make_zip(&xlsx, &[
            ("xl/workbook.xml", r#"<workbook xmlns:r="r"><sheets><sheet name="Data" sheetId="1" r:id="rId1"/></sheets></workbook>"#),
            ("xl/_rels/workbook.xml.rels", r#"<Relationships><Relationship Id="rId1" Target="worksheets/sheet1.xml"/></Relationships>"#),
            ("xl/sharedStrings.xml", r#"<sst><si><t>Name</t></si><si><t>Ann</t></si></sst>"#),
            ("xl/worksheets/sheet1.xml", r#"<worksheet><sheetData><row r="1"><c r="A1" t="s"><v>0</v></c><c r="C1"><v>42</v></c></row><row r="2"><c r="A2" t="s"><v>1</v></c><c r="B2" t="inlineStr"><is><t>x</t></is></c></row></sheetData></worksheet>"#),
        ]);
        let lines = office_lines(&xlsx).unwrap();
        let shown: Vec<_> = lines.iter().map(DocLine::shown).collect();
        assert_eq!(shown, vec!["--- Sheet: Data ---", "row\tA\tB\tC", "1\tName\t\t42", "2\tAnn\tx"]);
        assert_eq!((lines[3].locator.as_str(), lines[3].text.as_str(), lines[1].text.as_str()), ("sheet=\"Data\",row=2", "Ann\tx", ""));

        let pptx = dir.join("c.pptx");
        make_zip(&pptx, &[
            ("ppt/slides/slide10.xml", r#"<p:sld xmlns:a="a" xmlns:p="p"><a:p><a:r><a:t>Ten</a:t></a:r></a:p></p:sld>"#),
            ("ppt/slides/slide2.xml", r#"<p:sld xmlns:a="a" xmlns:p="p"><a:p><a:r><a:t>Two</a:t></a:r></a:p></p:sld>"#),
        ]);
        let texts: Vec<_> = office_lines(&pptx).unwrap().into_iter().map(|l| l.text).collect();
        assert_eq!(texts, vec!["--- Slide 2 ---", "Two", "--- Slide 10 ---", "Ten"]);

        // The same from memory, known by what is inside.
        let bytes = std::fs::read(&docx).unwrap();
        assert_eq!(office_kind(&bytes), Some("docx"));
        assert_eq!(office_lines_in(bytes, "docx").unwrap()[1].text, "Line two");
        assert_eq!(office_kind(&std::fs::read(&xlsx).unwrap()), Some("xlsx"));
        assert_eq!(office_kind(b"PK\x03\x04nothing"), None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn pdf_text_by_page() {
        use lopdf::content::{Content, Operation};
        use lopdf::{dictionary, Document, Object, Stream};
        let mut doc = Document::with_version("1.5");
        let pages_id = doc.new_object_id();
        let font_id = doc.add_object(dictionary! { "Type" => "Font", "Subtype" => "Type1", "BaseFont" => "Courier" });
        let resources_id = doc.add_object(dictionary! { "Font" => dictionary! { "F1" => font_id } });
        let mut kids = Vec::new();
        for text in ["Hello PDF one", "Second page here"] {
            let content = Content {
                operations: vec![
                    Operation::new("BT", vec![]),
                    Operation::new("Tf", vec!["F1".into(), 24.into()]),
                    Operation::new("Td", vec![100.into(), 600.into()]),
                    Operation::new("Tj", vec![Object::string_literal(text)]),
                    Operation::new("ET", vec![]),
                ],
            };
            let content_id = doc.add_object(Stream::new(dictionary! {}, content.encode().unwrap()));
            let page_id = doc.add_object(dictionary! { "Type" => "Page", "Parent" => pages_id, "Contents" => content_id });
            kids.push(page_id.into());
        }
        let pages = dictionary! { "Type" => "Pages", "Kids" => kids, "Count" => 2, "Resources" => resources_id, "MediaBox" => vec![0.into(), 0.into(), 595.into(), 842.into()] };
        doc.objects.insert(pages_id, Object::Dictionary(pages));
        let catalog_id = doc.add_object(dictionary! { "Type" => "Catalog", "Pages" => pages_id });
        doc.trailer.set("Root", catalog_id);
        let path = std::env::temp_dir().join(format!("punibot-{}.pdf", uuid::Uuid::new_v4().simple()));
        doc.save(&path).unwrap();
        let ex = pdf_pages(&path, None, 20, 100_000).unwrap();
        assert_eq!(ex.total_pages, 2);
        assert!(ex.text.contains("--- Page 1 ---") && ex.text.contains("Hello PDF one") && ex.text.contains("Second page here"), "{}", ex.text);
        let ex = pdf_pages(&path, Some("2"), 20, 100_000).unwrap();
        assert!(!ex.text.contains("Hello PDF one") && ex.text.contains("Second page"), "{}", ex.text);
        let bytes = std::fs::read(&path).unwrap();
        let (texts, total) = pdf_texts_in(&bytes, Instant::now() + std::time::Duration::from_secs(60)).unwrap();
        assert!(total == 2 && texts.len() == 2 && texts[1].contains("Second page here"), "{texts:?}");
        assert_eq!(pdf_texts_in(&bytes, Instant::now() - std::time::Duration::from_secs(1)).unwrap(), (vec![], 2));
        assert!(pdf_texts_in(b"%PDF-1.4 broken", Instant::now()).is_err());
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn page_ranges() {
        assert_eq!(parse_page_range(None, 50, 20).unwrap(), (0, 19));
        assert_eq!(parse_page_range(Some("7"), 50, 20).unwrap(), (6, 6));
        assert_eq!(parse_page_range(Some("3-5"), 4, 20).unwrap(), (2, 3));
        assert!(parse_page_range(Some("1-30"), 50, 20).is_err());
        assert!(parse_page_range(Some("0"), 50, 20).is_err());
    }
}
