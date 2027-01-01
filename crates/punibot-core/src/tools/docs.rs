//! Text extraction for PDF and Office (DOCX/XLSX/PPTX) files, used by
//! `read_file`, `grep` and `web_fetch`. Office files are zip archives of XML
//! parts; PDF text comes from lopdf.

use lopdf::content::{Content, Operation};
use lopdf::{Dictionary, Document, Encoding, Object, ObjectId, Stream};
use quick_xml::events::Event;
use quick_xml::Reader;
use std::collections::HashMap;
use std::io::{Cursor, Read, Seek};
use std::path::Path;
use std::rc::Rc;
use std::time::{Duration, Instant};
use unicode_normalization::UnicodeNormalization;

// A file of a few kilobytes can be made to ask for any amount of memory, and
// where there is none left the whole app ends. So everything that is taken out
// of one document has its limit, not only each piece of it.

/// Largest XML part we will inflate from an Office archive (zip-bomb guard),
/// and all of its parts together: one may be named many times.
const MAX_PART_BYTES: u64 = 64 * 1024 * 1024;
const MAX_ALL_PARTS: u64 = 8 * MAX_PART_BYTES;
/// Most text taken out of one document, and most memory for its lines with the
/// places they stand at.
const MAX_TEXT: usize = 64 * 1024 * 1024;
const MAX_KEPT: usize = 256 * 1024 * 1024;
/// What a line takes besides its letters.
const LINE_COST: usize = 64;
/// How deep paragraphs and tables may lie in each other, and how many cells a
/// row of a table may have (Word knows 63).
const MAX_DEPTH: usize = 500;
const MAX_CELLS: usize = 1_000;
/// Largest stream of a PDF: a page.
const MAX_PDF_STREAM: usize = 64 * 1024 * 1024;
/// Largest list of objects of a PDF, and most memory for what is in all of them. A page of
/// words takes about 100 KB there, one that Word has filled with a table of 450 cells
/// 2.6 MB, since every cell is an object with its own fields: a thousand of those just fit.
const MAX_PDF_LIST: usize = 32 * 1024 * 1024;
const MAX_PDF_ROOM: usize = 2560 * 1024 * 1024;
/// Most that stands in front of one operator of a page: a line of text has a few hundred
/// characters there.
const MAX_OPERANDS: usize = 4 * 1024 * 1024;
/// Largest table that says which letters the codes of a font are, and how many fonts are
/// kept at once.
const MAX_PDF_FONT: usize = 8 * 1024 * 1024;
const MAX_FONTS: usize = 256;
/// Characters a row of a table may have on one line.
const MAX_ROW_CHARS: usize = 2_000;
/// The locator of a line that says what of a document could not be read.
pub const INCOMPLETE: &str = "incomplete";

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

    /// Tells the reader that something is missing.
    fn incomplete(what: String) -> Self {
        DocLine { front: format!("({what})"), locator: INCOMPLETE.into(), ..Default::default() }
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
    lines_up_to(source, ext, MAX_PART_BYTES)
}

/// `most`: bytes read of each part.
fn lines_up_to(source: Box<dyn Source>, ext: &str, most: u64) -> Result<Vec<DocLine>, String> {
    let zip = zip::ZipArchive::new(source).map_err(|e| format!("failed to open {}: {e}", ext.to_uppercase()))?;
    let mut zip = Zip { zip, most, left: MAX_ALL_PARTS, room: Room::new() };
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
struct Zip {
    zip: zip::ZipArchive<Box<dyn Source>>,
    most: u64,
    /// Bytes that may still be read of all parts.
    left: u64,
    room: Room,
}

/// The room left for the lines of a document.
struct Room {
    text: usize,
    all: usize,
}

impl Room {
    fn new() -> Self {
        Room { text: MAX_TEXT, all: MAX_KEPT }
    }

    /// Takes the room for a line with so much text, and what is kept beside it.
    /// `false`: there is none for it.
    fn take(&mut self, text: usize, beside: usize) -> bool {
        let left = self.text.checked_sub(text).zip(self.all.checked_sub(text + beside + LINE_COST));
        if let Some(left) = left {
            (self.text, self.all) = left;
        }
        left.is_some()
    }
}

/// A part of the archive, and whether that is all of it: what is too long or
/// damaged is read as far as it goes.
fn read_part(zip: &mut Zip, name: &str) -> Option<(String, bool)> {
    let most = zip.most.min(zip.left);
    let f = zip.zip.by_name(name).ok()?;
    let mut bytes = Vec::new();
    let read = f.take(most.saturating_add(1)).read_to_end(&mut bytes);
    zip.left = zip.left.saturating_sub(bytes.len() as u64);
    if read.is_err() && bytes.is_empty() {
        return None;
    }
    let whole = read.is_ok() && bytes.len() as u64 <= most;
    bytes.truncate(usize::try_from(most).unwrap_or(usize::MAX));
    let text = String::from_utf8(bytes).unwrap_or_else(|e| {
        // The cut may lie inside a letter.
        let (good, mut bytes) = (e.utf8_error().valid_up_to(), e.into_bytes());
        if !whole && bytes.len() - good < 4 {
            bytes.truncate(good);
        }
        String::from_utf8_lossy(&bytes).into_owned()
    });
    Some((text, whole))
}

fn local(name: &[u8]) -> &[u8] {
    match name.iter().position(|&b| b == b':') {
        Some(i) => &name[i + 1..],
        None => name,
    }
}

fn attr(e: &quick_xml::events::BytesStart, key: &[u8]) -> Option<String> {
    // Without the search for names that stand there twice: it compares each one
    // with all before it, and a small file made for that kept PUNI busy for half
    // a minute.
    e.attributes().with_checks(false).flatten().find(|a| a.key.as_ref() == key || local(a.key.as_ref()) == key).and_then(|a| a.unescape_value().ok().map(|v| v.into_owned()))
}

/// What is open at a place of a document, from the outside in: a paragraph may
/// hold a text box with paragraphs of its own, and a cell a whole table.
enum Open {
    /// `run`: inside a piece of text. (Outside of one a `tab` is a tab stop.)
    Para { text: String, run: bool },
    /// Its number in the document, and its rows so far.
    Table { no: usize, rows: usize },
    Row(Vec<Cell>),
    Cell(Cell),
}

#[derive(Default)]
struct Cell {
    lines: Vec<String>,
    /// Columns it covers besides its own.
    more: usize,
    /// It goes on from the cell above it.
    above: bool,
}

impl Open {
    /// How the innermost cell or row is laid out.
    fn layout(open: &mut [Open], e: &quick_xml::events::BytesStart) {
        let columns = || attr(e, b"val").and_then(|v| v.parse::<usize>().ok()).unwrap_or(0).min(100);
        match (open.last_mut(), local(e.name().as_ref())) {
            (Some(Open::Cell(c)), b"gridSpan") => c.more = columns().saturating_sub(1),
            (Some(Open::Cell(c)), b"vMerge") => c.above = attr(e, b"val").is_none_or(|v| v == "continue"),
            // (It stands in front of the cells, once.)
            (Some(Open::Row(cells)), b"gridBefore") if cells.is_empty() => cells.extend((0..columns()).map(|_| Cell::default())),
            _ => {}
        }
    }

    /// Adds to the text of the paragraph that is open.
    fn say(open: &mut [Open], what: &str) {
        if let Some(Open::Para { text, .. }) = open.last_mut() {
            text.push_str(what);
        }
    }
}

/// The lines of a row of a table: one, with its cells parted by ` | `, so that
/// a value stays under its heading and an empty cell is seen. (A single cell is
/// a frame around text, and a row with very much text gives its cells lines of
/// their own.)
fn row_lines(cells: Vec<Cell>) -> Vec<String> {
    let size: usize = cells.iter().flat_map(|c| &c.lines).map(|l| l.chars().count()).sum();
    if size == 0 {
        return Vec::new();
    }
    if cells.len() == 1 {
        return cells.into_iter().flat_map(|c| c.lines).collect();
    }
    if size > MAX_ROW_CHARS {
        let (mut column, mut out) = (1, Vec::new());
        for c in cells {
            out.extend(c.lines.into_iter().enumerate().map(|(i, l)| if i == 0 { format!("[column {column}] {l}") } else { l }));
            column += 1 + c.more;
        }
        return out;
    }
    let mut row: Vec<String> = Vec::new();
    for c in cells {
        row.push(if c.above && c.lines.is_empty() { "(as above)".into() } else { c.lines.join(" / ") });
        row.extend((0..c.more.min(MAX_CELLS.saturating_sub(row.len()))).map(|_| String::new()));
    }
    vec![row.join(" | ").trim_end().to_string()]
}

/// The lines of a WordprocessingML/DrawingML part with their places in tables
/// (`table=1,row=2`, else empty), and whether all of it could be read:
/// paragraphs (`p`), their text (`t`) and the rows of tables (`tbl`, `tr`, `tc`).
fn paragraphs(xml: &str, room: &mut Room) -> (Vec<(String, String)>, bool) {
    /// Lines go into the cell they stand in, else into the document. `false`:
    /// there is no room for them.
    fn keep(open: &mut [Open], out: &mut Vec<(String, String)>, lines: impl Iterator<Item = String>, place: &str, room: &mut Room) -> bool {
        let mut cell = open.iter_mut().rev().find_map(|o| if let Open::Cell(c) = o { Some(c) } else { None });
        for l in lines {
            if let Some(c) = &mut cell {
                // (Its text counts when the line leaves the table.)
                if !l.trim().is_empty() {
                    if !room.take(0, l.len()) {
                        return false;
                    }
                    c.lines.push(l);
                }
            } else {
                if !room.take(l.len(), place.len()) {
                    return false;
                }
                out.push((l, place.to_string()));
            }
        }
        true
    }
    let mut reader = Reader::from_str(xml);
    let mut out = Vec::new();
    let mut open: Vec<Open> = Vec::new();
    let mut tables = 0;
    let mut in_text = false;
    let whole = loop {
        // Nobody writes a document like that.
        if open.len() > MAX_DEPTH || matches!(open.last(), Some(Open::Row(cells)) if cells.len() > MAX_CELLS) {
            break false;
        }
        match reader.read_event() {
            Ok(Event::Start(e)) => match local(e.name().as_ref()) {
                b"p" => open.push(Open::Para { text: String::new(), run: false }),
                b"tbl" => {
                    tables += 1;
                    open.push(Open::Table { no: tables, rows: 0 });
                }
                b"tr" => open.push(Open::Row(Vec::new())),
                b"tc" => open.push(Open::Cell(Cell { above: attr(&e, b"vMerge").is_some_and(|v| v == "1" || v == "true"), ..Default::default() })),
                b"r" => {
                    if let Some(Open::Para { run, .. }) = open.last_mut() {
                        *run = true;
                    }
                }
                b"t" => in_text = true,
                b"br" | b"cr" => Open::say(&mut open, "\n"),
                // The same once more, for programs that do not know the first way.
                b"Fallback" => _ = reader.read_to_end(e.name()),
                _ => Open::layout(&mut open, &e),
            },
            Ok(Event::Empty(e)) => match local(e.name().as_ref()) {
                b"tab" | b"ptab" if matches!(open.last(), Some(Open::Para { run: true, .. })) => Open::say(&mut open, "\t"),
                b"br" | b"cr" => Open::say(&mut open, "\n"),
                b"noBreakHyphen" => Open::say(&mut open, "-"),
                b"tc" => {
                    if let Some(Open::Row(cells)) = open.last_mut() {
                        cells.push(Cell::default());
                    }
                }
                _ => Open::layout(&mut open, &e),
            },
            Ok(Event::Text(t)) if in_text => {
                if let Ok(s) = t.unescape() {
                    Open::say(&mut open, &s);
                }
            }
            Ok(Event::End(e)) => match local(e.name().as_ref()) {
                b"t" => in_text = false,
                b"r" => {
                    if let Some(Open::Para { run, .. }) = open.last_mut() {
                        *run = false;
                    }
                }
                // (Each of these was opened, and what was opened in it is closed.)
                b"p" | b"tbl" | b"tr" | b"tc" => {
                    let fits = match open.pop() {
                        Some(Open::Para { text, .. }) => keep(&mut open, &mut out, text.split('\n').map(|l| l.trim_end().to_string()), "", room),
                        Some(Open::Cell(c)) => {
                            if let Some(Open::Row(cells)) = open.last_mut() {
                                cells.push(c);
                            }
                            true
                        }
                        Some(Open::Row(cells)) => {
                            let place = match open.last_mut() {
                                Some(Open::Table { no, rows }) => {
                                    *rows += 1;
                                    format!("table={no},row={rows}")
                                }
                                _ => String::new(),
                            };
                            keep(&mut open, &mut out, row_lines(cells).into_iter(), &place, room)
                        }
                        Some(Open::Table { .. }) | None => true,
                    };
                    if !fits {
                        break false;
                    }
                }
                _ => {}
            },
            Ok(Event::Eof) => break true,
            Err(_) => break false,
            _ => {}
        }
    };
    // What was still open when the text broke off.
    for o in open {
        let lines = match o {
            Open::Para { text, .. } => vec![text],
            Open::Cell(c) => c.lines,
            Open::Row(cells) => row_lines(cells),
            Open::Table { .. } => continue,
        };
        out.extend(lines.into_iter().take_while(|l| room.take(l.len(), 0)).map(|l| (l, String::new())));
    }
    (out, whole)
}

fn docx_lines(zip: &mut Zip) -> Result<Vec<DocLine>, String> {
    let (xml, whole) = read_part(zip, "word/document.xml").ok_or("missing word/document.xml")?;
    let (lines, read) = paragraphs(&xml, &mut zip.room);
    let mut out = Vec::new();
    for (i, (p, place)) in lines.into_iter().enumerate() {
        if p.trim().is_empty() {
            continue;
        }
        out.push(DocLine { text: p, locator: if place.is_empty() { format!("paragraph={}", i + 1) } else { place }, ..Default::default() });
    }
    if !(whole && read) {
        out.push(DocLine::incomplete("The document goes on here, but the rest of it is too long or damaged and was not read".into()));
    }
    Ok(out)
}

fn pptx_lines(zip: &mut Zip) -> Result<Vec<DocLine>, String> {
    let mut slides: Vec<(u32, String)> = (0..zip.zip.len())
        .filter_map(|i| zip.zip.name_for_index(i).map(str::to_string))
        .filter_map(|n| {
            let num = n.strip_prefix("ppt/slides/slide")?.strip_suffix(".xml")?.parse::<u32>().ok()?;
            Some((num, n))
        })
        .collect();
    slides.sort();
    let mut out = Vec::new();
    for (num, name) in slides {
        let (xml, whole) = read_part(zip, &name).unwrap_or_default();
        let title = format!("--- Slide {num} ---");
        if !zip.room.take(title.len(), 0) {
            out.push(DocLine::incomplete(format!("The slides are too long: nothing from slide {num} on was read")));
            break;
        }
        out.push(DocLine { text: title, locator: format!("slide={num}"), ..Default::default() });
        let (lines, read) = paragraphs(&xml, &mut zip.room);
        for (p, place) in lines {
            if !p.trim().is_empty() {
                out.push(DocLine { text: p, locator: format!("slide={num}{}{place}", if place.is_empty() { "" } else { "," }), ..Default::default() });
            }
        }
        if !(whole && read) {
            out.push(DocLine::incomplete(format!("Slide {num} is too long or damaged and was not read to its end")));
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

/// A formula as far as Excel takes one. Many cells may share it.
fn formula_of(text: &str) -> &str {
    text.char_indices().nth(8_192).map_or(text, |(i, _)| &text[..i])
}

fn xlsx_lines(zip: &mut Zip) -> Result<Vec<DocLine>, String> {
    // Shared strings.
    let mut strings = Room::new();
    let mut shared: Vec<String> = Vec::new();
    let mut all_shared = true;
    if let Some((xml, whole)) = read_part(zip, "xl/sharedStrings.xml") {
        all_shared = whole;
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
                // The cells count them: an empty one has its number, too.
                Ok(Event::Empty(e)) if local(e.name().as_ref()) == b"si" && strings.take(0, 0) => shared.push(String::new()),
                Ok(Event::Text(t)) if in_si && in_t => {
                    if let Ok(s) = t.unescape() {
                        cur.push_str(&s);
                    }
                }
                Ok(Event::End(e)) => match local(e.name().as_ref()) {
                    b"t" => in_t = false,
                    b"si" => {
                        in_si = false;
                        if !strings.take(cur.len(), 0) {
                            all_shared = false;
                            break;
                        }
                        shared.push(std::mem::take(&mut cur));
                    }
                    _ => {}
                },
                Ok(Event::Eof) => break,
                Err(_) => {
                    all_shared = false;
                    break;
                }
                _ => {}
            }
        }
    }
    // Sheet names in workbook order -> part paths through the relationships.
    let mut rels: HashMap<String, String> = HashMap::new();
    if let Some((xml, _)) = read_part(zip, "xl/_rels/workbook.xml.rels") {
        let mut reader = Reader::from_str(&xml);
        loop {
            match reader.read_event() {
                Ok(Event::Empty(e)) | Ok(Event::Start(e)) if local(e.name().as_ref()) == b"Relationship" => {
                    if let (Some(id), Some(target)) = (attr(&e, b"Id"), attr(&e, b"Target")) {
                        let t = target.trim_start_matches('/');
                        let full = if t.starts_with("xl/") { t.to_string() } else { format!("xl/{t}") };
                        // (Every sheet takes a copy of its own.)
                        if full.len() <= 1_000 {
                            rels.insert(id, full);
                        }
                    }
                }
                Ok(Event::Eof) | Err(_) => break,
                _ => {}
            }
        }
    }
    let styles = read_part(zip, "xl/styles.xml").map(|(x, _)| styles_of(&x)).unwrap_or_default();
    let mut from_1904 = false;
    let mut all_sheets = true;
    let mut sheets: Vec<(String, String)> = Vec::new();
    if let Some((xml, _)) = read_part(zip, "xl/workbook.xml") {
        let mut reader = Reader::from_str(&xml);
        let mut idx = 0;
        loop {
            match reader.read_event() {
                Ok(Event::Empty(e)) | Ok(Event::Start(e)) if local(e.name().as_ref()) == b"sheet" => {
                    idx += 1;
                    // (Excel takes 31 letters. The name stands at every row.)
                    let name: String = attr(&e, b"name").unwrap_or_else(|| format!("Sheet{idx}")).chars().take(100).collect();
                    let part = attr(&e, b"id").and_then(|id| rels.get(&id).cloned()).unwrap_or_else(|| format!("xl/worksheets/sheet{idx}.xml"));
                    let hidden = attr(&e, b"state").is_some_and(|s| s.to_ascii_lowercase().contains("hidden"));
                    if !zip.room.take(0, name.len() + part.len()) {
                        all_sheets = false;
                        break;
                    }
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
    for (name, part) in sheets {
        let place = format!("sheet={name:?}");
        if !zip.room.take(name.len(), place.len()) {
            out.push(DocLine::incomplete(format!("The workbook is too long: nothing from the sheet {name:?} on was read")));
            return Ok(out);
        }
        let too_long = |row: u32| DocLine::incomplete(format!("The workbook is too long: it was read up to row {row} of the sheet {name:?}, and nothing behind that"));
        let (xml, mut whole) = read_part(zip, &part).unwrap_or_default();
        out.push(DocLine { text: format!("--- Sheet: {name} ---"), locator: place.clone(), ..Default::default() });
        // Which column is which, once the rows are known.
        let head = out.len();
        let mut widest = 0;
        // The first formula, how many there are, and the ones others share.
        let (mut first, mut formulas) = (None::<String>, 0usize);
        let mut shared_formulas: HashMap<String, String> = HashMap::new();
        let (mut in_f, mut formula, mut share, mut cell_ref, mut style) = (false, String::new(), None::<String>, String::new(), 0usize);
        let mut reader = Reader::from_str(&xml);
        // The cells of a row, the column of the next one, and how much text they hold.
        let (mut row, mut next, mut held) = (Vec::<String>::new(), 0usize, 0usize);
        let mut row_num = 0u32;
        let (mut cell_col, mut cell_type, mut val) = (0usize, String::new(), String::new());
        let (mut in_v, mut in_is_t) = (false, false);
        loop {
            match reader.read_event() {
                Ok(Event::Start(e)) => match local(e.name().as_ref()) {
                    b"row" => {
                        row.clear();
                        (next, held) = (0, 0);
                        row_num = attr(&e, b"r").and_then(|r| r.parse().ok()).unwrap_or(row_num.saturating_add(1));
                    }
                    b"c" => {
                        // (`XFD1048576` is the last cell there is.)
                        cell_ref = attr(&e, b"r").filter(|r| r.len() <= 20).unwrap_or_default();
                        cell_col = if cell_ref.is_empty() { next } else { col_index(&cell_ref) };
                        next = cell_col.saturating_add(1);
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
                            shared_formulas.insert(s, format!("{} (from {cell_ref})", formula_of(&formula)));
                        }
                    }
                    b"c" => {
                        if !formula.is_empty() {
                            formulas += 1;
                            first.get_or_insert_with(|| format!("{cell_ref}: ={}", formula_of(&formula)));
                        }
                        let text = match cell_type.as_str() {
                            // Never calculated: a program wrote it, and nobody has opened it since.
                            _ if val.trim().is_empty() && !formula.is_empty() => format!("={formula}"),
                            "s" => val.trim().parse::<usize>().ok().and_then(|i| shared.get(i).cloned()).unwrap_or_else(|| if all_shared { String::new() } else { "[text not read]".into() }),
                            "b" => if val.trim() == "1" { "TRUE".into() } else { "FALSE".into() },
                            "" | "n" => as_shown(&val, styles.get(style).copied().unwrap_or_default(), from_1904),
                            _ => val.clone(),
                        };
                        // One text may stand in every cell: before the row ends there
                        // can be more of them than there is memory.
                        held += text.len();
                        if held > zip.room.text {
                            out.push(too_long(row_num));
                            return Ok(out);
                        }
                        if cell_col < 16_384 && !text.is_empty() {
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
                            let line = DocLine { text: row.join("\t"), locator: format!("{place},row={row_num}"), front: format!("{row_num}\t") };
                            if !zip.room.take(line.text.len(), line.locator.len() + line.front.len()) {
                                out.push(too_long(row_num));
                                return Ok(out);
                            }
                            widest = widest.max(row.len());
                            out.push(line);
                        }
                    }
                    _ => {}
                },
                Ok(Event::Eof) => break,
                Err(_) => {
                    whole = false;
                    break;
                }
                _ => {}
            }
        }
        if widest > 0 {
            let columns: Vec<String> = (0..widest.min(60)).map(col_name).collect();
            out.insert(head, DocLine { front: format!("row\t{}{}", columns.join("\t"), if widest > 60 { "\t…" } else { "" }), ..Default::default() });
        }
        if let Some(f) = first.filter(|f| zip.room.take(0, f.len())) {
            let what = if formulas == 1 { "1 cell holds a formula".to_string() } else { format!("{formulas} cells hold formulas, the first") };
            out.push(DocLine { front: format!("({what}: {f})"), ..Default::default() });
        }
        if !whole {
            out.push(DocLine::incomplete(format!("The sheet {name:?} is too long or damaged: its rows behind {row_num} were not read")));
        }
    }
    if !all_sheets {
        out.push(DocLine::incomplete("The workbook has more sheets than were read".into()));
    }
    if !all_shared {
        out.push(DocLine::incomplete("The texts of this workbook are too long or damaged: cells whose text is missing say [text not read]".into()));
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

fn load_pdf(path: &Path) -> Result<Document, String> {
    open_pdf(&std::fs::read(path).map_err(|e| format!("failed to open PDF: {e}"))?, MAX_PDF_ROOM)
}

/// Opens a PDF for which about `room` bytes of memory are enough. lopdf unfolds every
/// list of objects as soon as it opens a file and has a limit for each of them alone:
/// thirty kilobytes can become gigabytes. So it reads the file twice, and the first time
/// the lists are only weighed.
fn open_pdf(bytes: &[u8], room: usize) -> Result<Document, String> {
    const TOO_LARGE: &str = "failed to open PDF: it has too many parts to be opened at once (a very long table, or it is damaged). Tell the user, who can print it to a new PDF (that one has fewer parts) or may have another copy";
    let options = lopdf::LoadOptions { max_decompressed_size: Some(MAX_PDF_LIST), ..Default::default() };
    PDF_ROOM.set(room);
    let _ = Document::load_mem_with_options(bytes, lopdf::LoadOptions { filter: Some(weigh), ..options.clone() });
    if PDF_ROOM.get() == 0 {
        return Err(TOO_LARGE.into());
    }
    unlocked(Document::load_mem_with_options(bytes, options).map_err(|e| match e {
        lopdf::Error::Decompress(lopdf::DecompressError::MemoryLimitExceeded { .. }) => TOO_LARGE.to_string(),
        e => format!("failed to open PDF: {e}"),
    })?)
}

thread_local! {
    /// The room left for the PDF that is being weighed: [`weigh`] is told of nothing but
    /// the objects.
    static PDF_ROOM: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Is shown every object of a file before the list that it may be is unfolded, and lets
/// none of them through.
fn weigh(_: ObjectId, object: &mut Object) -> Option<(ObjectId, Object)> {
    let list = object.as_stream().ok().filter(|s| s.dict.has_type(b"ObjStm") && PDF_ROOM.get() > 0);
    if let Some(list) = list {
        PDF_ROOM.set(PDF_ROOM.get().saturating_sub(weight(list)));
    }
    None
}

/// About the memory the objects in a list take: a value of two bytes (`0 `) becomes one of
/// more than a hundred, and an object that is named many times is made for each of them.
fn weight(list: &Stream) -> usize {
    const VALUE: usize = 128;
    let values = |text: &[u8]| {
        let (mut n, mut inside) = (0, false);
        for b in text {
            let opens = b"/[(<".contains(b);
            let part = !b.is_ascii_whitespace() && !b"])>".contains(b);
            n += usize::from(opens || part && !inside);
            inside = part && *b != b'[';
        }
        n
    };
    // (What cannot be unfolded or is no list has no objects. One that is too large has
    // the file refused when it is opened.)
    let Ok(data) = list.get_plain_content_with_limit(MAX_PDF_LIST) else { return 0 };
    let first = list.dict.get(b"First").and_then(Object::as_i64).ok().and_then(|n| usize::try_from(n).ok());
    let Some((index, objects)) = first.and_then(|n| data.split_at_checked(n)) else { return 0 };
    let Ok(index) = std::str::from_utf8(index) else { return 0 };
    // The number of each object and where it begins; a comment goes to the end of its line.
    let words = index.split(['\r', '\n']).flat_map(|l| l.split('%').next().unwrap_or("").split_whitespace());
    let mut places: Vec<usize> = words.skip(1).step_by(2).filter_map(|n| n.parse().ok()).collect();
    places.sort_unstable();
    let (mut end, mut all) = (objects.len(), data.len());
    for same in places.chunk_by(|a, b| a == b).rev() {
        let from = same[0].min(end);
        let one = &objects[from..end];
        all = all.saturating_add((one.len() + values(one) * VALUE).saturating_mul(same.len()));
        end = from;
    }
    all
}

/// A PDF nobody can read without its password has no pages here: that is not
/// the same as an empty one.
fn unlocked(doc: lopdf::Document) -> Result<lopdf::Document, String> {
    if doc.trailer.has(b"Encrypt") && !doc.was_encrypted() {
        return Err("it is locked with a password, or in a way PUNI cannot read: ask the user for a copy without a password".into());
    }
    Ok(doc)
}

/// A transform as PDF writes it: `[a b c d e f]`.
type Matrix = [f64; 6];
const UPRIGHT: Matrix = [1.0, 0.0, 0.0, 1.0, 0.0, 0.0];

/// First `a`, then `b`.
fn both(a: &Matrix, b: &Matrix) -> Matrix {
    [
        a[0] * b[0] + a[1] * b[2],
        a[0] * b[1] + a[1] * b[3],
        a[2] * b[0] + a[3] * b[2],
        a[2] * b[1] + a[3] * b[3],
        a[4] * b[0] + a[5] * b[2] + b[4],
        a[4] * b[1] + a[5] * b[3] + b[5],
    ]
}

fn moved(x: f64, y: f64, m: &Matrix) -> Matrix {
    both(&[1.0, 0.0, 0.0, 1.0, x, y], m)
}

/// How wide the letters of the standard fonts are, which a PDF need not say: from
/// the blank to `~`, in thousandths of the font size.
const HELVETICA: [u16; 95] = [
    278, 278, 355, 556, 556, 889, 667, 191, 333, 333, 389, 584, 278, 333, 278, 278, 556, 556, 556, 556, 556, 556, 556, 556, 556, 556, 278, 278, 584, 584, 584, 556, 1015, 667, 667, 722, 722, 667, 611, 778, 722, 278, 500, 667, 556, 833,
    722, 778, 667, 778, 722, 667, 611, 722, 667, 944, 667, 667, 611, 278, 278, 278, 469, 556, 333, 556, 556, 500, 556, 556, 278, 556, 556, 222, 222, 500, 222, 833, 556, 556, 556, 556, 333, 500, 278, 556, 500, 722, 500, 500, 500, 334,
    260, 334, 584,
];
const HELVETICA_BOLD: [u16; 95] = [
    278, 333, 474, 556, 556, 889, 722, 238, 333, 333, 389, 584, 278, 333, 278, 278, 556, 556, 556, 556, 556, 556, 556, 556, 556, 556, 333, 333, 584, 584, 584, 611, 975, 722, 722, 722, 722, 667, 611, 778, 722, 278, 556, 722, 611, 833,
    722, 778, 667, 778, 722, 667, 611, 722, 667, 944, 667, 667, 611, 333, 278, 333, 584, 556, 333, 556, 611, 556, 611, 556, 333, 611, 611, 278, 278, 556, 278, 889, 611, 611, 611, 611, 389, 556, 333, 611, 556, 778, 556, 556, 500, 389,
    280, 389, 584,
];
const TIMES: [u16; 95] = [
    250, 333, 408, 500, 500, 833, 778, 180, 333, 333, 500, 564, 250, 333, 250, 278, 500, 500, 500, 500, 500, 500, 500, 500, 500, 500, 278, 278, 564, 564, 564, 444, 921, 722, 667, 667, 722, 611, 556, 722, 722, 333, 389, 722, 611, 889,
    722, 722, 556, 722, 667, 556, 611, 722, 722, 944, 722, 722, 611, 333, 278, 333, 469, 500, 333, 444, 500, 444, 500, 444, 333, 500, 500, 278, 278, 500, 278, 778, 500, 500, 500, 500, 333, 389, 278, 500, 500, 722, 500, 500, 444, 480,
    200, 480, 541,
];
const TIMES_BOLD: [u16; 95] = [
    250, 333, 555, 500, 500, 1000, 833, 278, 333, 333, 500, 570, 250, 333, 250, 278, 500, 500, 500, 500, 500, 500, 500, 500, 500, 500, 333, 333, 570, 570, 570, 500, 930, 722, 667, 722, 722, 667, 611, 778, 778, 389, 500, 778, 667, 944,
    722, 778, 611, 778, 722, 556, 667, 722, 722, 1000, 722, 722, 667, 333, 278, 333, 581, 500, 333, 500, 556, 444, 556, 444, 333, 500, 556, 278, 333, 556, 278, 833, 556, 500, 556, 556, 444, 389, 333, 556, 500, 722, 500, 500, 444, 394,
    220, 394, 520,
];

/// The same for any letter of a standard font called `name`.
fn standard_width(c: char, name: &str) -> f64 {
    let (times, bold) = (name.contains("Times"), name.contains("Bold"));
    let one = |helvetica: u16, in_times: u16| if times { in_times } else { helvetica };
    let w = match c {
        ' '..='~' => {
            let all = match (times, bold) {
                (false, false) => &HELVETICA,
                (false, true) => &HELVETICA_BOLD,
                (true, false) => &TIMES,
                (true, true) => &TIMES_BOLD,
            };
            all[c as usize - ' ' as usize]
        }
        '\u{fb01}' | '\u{fb02}' => one(500, 556),
        '‘' | '’' => one(222, 333),
        '“' | '”' => one(333, 444),
        '•' => 350,
        '−' => 570,
        '—' | '…' => 1000,
        _ => one(556, 500),
    };
    f64::from(w) / 1000.0
}

/// A font as far as its text matters: which letters its codes are, and how far
/// each of them moves on, in parts of the font size.
struct PdfFont<'a> {
    letters: Encoding<'a>,
    /// Two bytes are one code.
    pairs: bool,
    wide: HashMap<u32, f64>,
    /// The same for runs of codes: first, last, width.
    runs: Vec<(u32, u32, f64)>,
    /// For the codes in neither.
    other: f64,
    /// The size of its letters, in parts of the font size.
    em: f64,
}

impl<'a> PdfFont<'a> {
    fn of(doc: &'a Document, font: &'a Dictionary) -> Option<Self> {
        let letters = font.get_font_encoding_with_limit(doc, MAX_PDF_FONT).ok()?;
        let float = |o: &'a Object| doc.dereference(o).and_then(|(_, o)| o.as_float()).ok().map(f64::from);
        let number = |d: &'a Dictionary, key: &[u8]| d.get(key).ok().and_then(float);
        let list = |d: &'a Dictionary, key: &[u8]| d.get_deref(key, doc).and_then(Object::as_array).ok();
        let name = font.get(b"BaseFont").and_then(Object::as_name).map(|n| String::from_utf8_lossy(n).into_owned()).unwrap_or_default();
        let mut f = PdfFont { letters, pairs: false, wide: HashMap::new(), runs: Vec::new(), other: if name.contains("Courier") { 0.6 } else { 0.5 }, em: 1.0 };
        let kind = font.get(b"Subtype").and_then(Object::as_name).unwrap_or_default();
        if kind == b"Type0" {
            f.pairs = true;
            f.other = 1.0;
            let below = list(font, b"DescendantFonts").and_then(|a| doc.dereference(a.first()?).ok()?.1.as_dict().ok());
            let Some(below) = below else { return Some(f) };
            if let Some(w) = number(below, b"DW") {
                f.other = w / 1000.0;
            }
            // Only then a code is the number its width is listed under.
            let same = font.get_deref(b"Encoding", doc).and_then(Object::as_name).is_ok_and(|n| n.starts_with(b"Identity"));
            let items: &'a [Object] = match list(below, b"W") {
                Some(w) if same => w,
                _ => &[],
            };
            // `first [w w w]`, or `first last w`.
            let at = |i: usize| items.get(i).and_then(float);
            let mut i = 0;
            while let Some(first) = at(i) {
                if let Some(Ok((_, Object::Array(each)))) = items.get(i + 1).map(|o| doc.dereference(o)) {
                    for (n, w) in each.iter().enumerate() {
                        if let Some(w) = float(w) {
                            f.wide.insert((first as u32).saturating_add(n as u32), w / 1000.0);
                        }
                    }
                    i += 2;
                } else {
                    let (Some(last), Some(w)) = (at(i + 1), at(i + 2)) else { break };
                    f.runs.push((first as u32, last as u32, w / 1000.0));
                    i += 3;
                }
            }
            return Some(f);
        }
        let own = kind == b"Type3";
        let unit = list(font, b"FontMatrix").filter(|_| own).and_then(|m| float(m.first()?)).map_or(0.001, f64::abs);
        let first = number(font, b"FirstChar").unwrap_or(0.0) as u32;
        for (n, w) in list(font, b"Widths").into_iter().flatten().enumerate().take(256) {
            if let Some(w) = float(w) {
                f.wide.insert(first.saturating_add(n as u32), w * unit);
            }
        }
        if own {
            // Its size says nothing by itself: a letter is about twice as high as wide.
            let drawn: Vec<f64> = f.wide.values().copied().filter(|w| *w > 0.0).collect();
            if !drawn.is_empty() {
                f.em = 2.0 * drawn.iter().sum::<f64>() / drawn.len() as f64;
            }
            f.other = f.em / 2.0;
        } else if f.wide.is_empty() && !name.contains("Courier") {
            for code in 0..=255u8 {
                // (An accent makes no letter wider.)
                if let Some(c) = f.letters.bytes_to_string(&[code]).ok().and_then(|t| t.chars().next()).and_then(|c| std::iter::once(c).nfd().next()) {
                    f.wide.insert(u32::from(code), standard_width(c, &name));
                }
            }
        }
        Some(f)
    }

    fn width(&self, code: u32) -> f64 {
        let listed = self.wide.get(&code).copied().or_else(|| self.runs.iter().find(|(first, last, _)| (*first..=*last).contains(&code)).map(|r| r.2));
        listed.unwrap_or(self.other)
    }
}

/// What the operators of a page have set before a text is drawn.
#[derive(Clone)]
struct Drawn<'a> {
    page: Matrix,
    font: Option<Rc<PdfFont<'a>>>,
    size: f64,
    spacing: f64,
    word: f64,
    stretch: f64,
    leading: f64,
}

impl Drawn<'_> {
    fn new() -> Self {
        Drawn { page: UPRIGHT, font: None, size: 1.0, spacing: 0.0, word: 0.0, stretch: 1.0, leading: 0.0 }
    }
}

/// A place on the page where text begins or ends: the direction it runs in, and
/// how large it is along that and across.
#[derive(Clone, Copy)]
struct Spot {
    x: f64,
    y: f64,
    way: (f64, f64),
    em: f64,
    high: f64,
}

/// Whether more stands in front of one operator than any page has there: all of it is kept
/// until the operator comes, and a value of two bytes takes more than a hundred.
fn endless(data: &[u8]) -> bool {
    let (mut from, mut before) = (0, b' ');
    for (i, b) in data.iter().enumerate() {
        if (b.is_ascii_alphabetic() || b"'\"".contains(b)) && (before.is_ascii_whitespace() || b"])>".contains(&before)) {
            from = i;
        } else if i - from > MAX_OPERANDS {
            return true;
        }
        before = *b;
    }
    false
}

/// The text of the pages of a PDF, in the order it is drawn. A PDF has no words
/// and no lines, only pieces of text with their places: where one begins says
/// whether it goes on with the word before it, is the next word or cell, or
/// stands on a new line.
struct PdfText<'a> {
    doc: &'a Document,
    /// The fonts met so far, by where their dictionaries lie.
    fonts: HashMap<*const Dictionary, Option<Rc<PdfFont<'a>>>>,
    out: String,
    /// Where the last text ended.
    last: Option<Spot>,
    /// The next text begins a line, wherever it stands.
    anew: bool,
    /// The forms being drawn, one inside the other: one may name itself.
    inside: Vec<*const Stream>,
    /// How many forms of this page may still be drawn, and how large they may be.
    forms: usize,
    bytes: usize,
    /// The text that may still be taken out of the document: all its pages may
    /// draw the same long one.
    room: usize,
    /// Not all of the page was read.
    left_out: bool,
    /// The text being drawn is a word in parts, set wide throughout.
    wide: bool,
}

impl<'a> PdfText<'a> {
    fn new(doc: &'a Document) -> Self {
        PdfText { doc, fonts: HashMap::new(), out: String::new(), last: None, anew: false, inside: Vec::new(), forms: 0, bytes: 0, room: MAX_TEXT, left_out: false, wide: false }
    }

    fn page(&mut self, id: ObjectId) -> String {
        let doc = self.doc;
        self.out.clear();
        (self.last, self.anew, self.left_out) = (None, false, false);
        (self.forms, self.bytes) = (10_000, MAX_PDF_STREAM);
        let (near, further) = doc.get_page_resources(id).unwrap_or_default();
        let resources: Vec<&'a Dictionary> = near.into_iter().chain(further.into_iter().filter_map(|r| doc.get_dictionary(r).ok())).collect();
        match doc.get_page_content_with_limit(id, MAX_PDF_STREAM) {
            Ok(data) => self.walk(&data, &resources, Drawn::new()),
            Err(_) => self.left_out = true,
        }
        self.put_on(id);
        self.room = self.room.saturating_sub(self.out.len());
        if self.left_out {
            self.line("(Not all of this page could be read.)");
        }
        std::mem::take(&mut self.out).replace("\r\n", "\n")
    }

    /// Adds a line of its own.
    fn line(&mut self, text: &str) {
        if !self.out.is_empty() && !self.out.ends_with('\n') {
            self.out.push('\n');
        }
        self.out.push_str(text);
        self.out.push('\n');
    }

    /// An entry of the resources, those of the innermost form first.
    fn find(&self, resources: &[&'a Dictionary], kind: &[u8], name: &[u8]) -> Option<&'a Object> {
        let doc = self.doc;
        resources.iter().copied().find_map(|r| r.get_deref(kind, doc).ok()?.as_dict().ok()?.get_deref(name, doc).ok())
    }

    fn font(&mut self, font: &'a Dictionary) -> Option<Rc<PdfFont<'a>>> {
        let doc = self.doc;
        // (Each may be made to be large.)
        if self.fonts.len() >= MAX_FONTS && !self.fonts.contains_key(&(font as *const Dictionary)) {
            self.fonts.clear();
        }
        self.fonts.entry(font as *const Dictionary).or_insert_with(|| PdfFont::of(doc, font).map(Rc::new)).clone()
    }

    fn walk(&mut self, data: &[u8], resources: &[&'a Dictionary], mut g: Drawn<'a>) {
        if endless(data) {
            self.left_out = true;
            return;
        }
        let mut kept: Vec<Drawn<'a>> = Vec::new();
        // Where text is drawn next, and where its line began.
        let (mut at, mut begin) = (UPRIGHT, UPRIGHT);
        for op in Content::<Vec<Operation>>::decode_iter(data) {
            let Ok(op) = op else {
                self.left_out = true;
                break;
            };
            let n = |i: usize| op.operands.get(i).and_then(|o| o.as_float().ok()).map(f64::from);
            let six = || Some([n(0)?, n(1)?, n(2)?, n(3)?, n(4)?, n(5)?]);
            let name = || op.operands.first().and_then(|o| o.as_name().ok());
            match op.operator.as_str() {
                "q" if kept.len() < 10_000 => kept.push(g.clone()),
                "Q" => g = kept.pop().unwrap_or(g),
                "cm" => {
                    if let Some(m) = six() {
                        g.page = both(&m, &g.page);
                    }
                }
                "BT" => (at, begin) = (UPRIGHT, UPRIGHT),
                "Tf" => {
                    let font = name().and_then(|n| self.find(resources, b"Font", n)).and_then(|o| o.as_dict().ok());
                    g.font = font.and_then(|f| self.font(f));
                    g.size = n(1).unwrap_or(g.size);
                }
                "Tc" => g.spacing = n(0).unwrap_or(0.0),
                "Tw" => g.word = n(0).unwrap_or(0.0),
                "Tz" => g.stretch = n(0).unwrap_or(100.0) / 100.0,
                "TL" => g.leading = n(0).unwrap_or(0.0),
                "Td" | "TD" => {
                    let (x, y) = (n(0).unwrap_or(0.0), n(1).unwrap_or(0.0));
                    if op.operator == "TD" {
                        g.leading = -y;
                    }
                    begin = moved(x, y, &begin);
                    at = begin;
                }
                "Tm" => {
                    begin = six().unwrap_or(begin);
                    at = begin;
                }
                "T*" | "'" | "\"" => {
                    if op.operator == "\"" {
                        (g.word, g.spacing) = (n(0).unwrap_or(0.0), n(1).unwrap_or(0.0));
                    }
                    begin = moved(0.0, -g.leading, &begin);
                    at = begin;
                    self.anew = true;
                    if let Some(Object::String(text, _)) = op.operands.last() {
                        self.show(&g, &mut at, text);
                    }
                }
                "Tj" | "TJ" => {
                    for o in &op.operands {
                        let pieces = if let Object::Array(items) = o { items.as_slice() } else { std::slice::from_ref(o) };
                        // The parts of a heading keep the spacing between them. Where it
                        // makes a blank (see `show`), it is taken back behind the letters.
                        let mut joints = pieces
                            .windows(3)
                            .filter_map(|w| match w {
                                [Object::String(..), back, Object::String(..)] => back.as_float().ok(),
                                _ => None,
                            })
                            .peekable();
                        self.wide = joints.peek().is_some() && joints.all(|back| f64::from(back) / 1000.0 * g.size < g.spacing / 2.0);
                        for piece in pieces {
                            if let Object::String(text, _) = piece {
                                self.show(&g, &mut at, text);
                            } else if let Ok(back) = piece.as_float() {
                                at = moved(-f64::from(back) / 1000.0 * g.size * g.stretch, 0.0, &at);
                            }
                        }
                    }
                    self.wide = false;
                }
                "Do" => {
                    let form = name().and_then(|n| self.find(resources, b"XObject", n)).and_then(|o| o.as_stream().ok());
                    if let Some(f) = form.filter(|f| f.dict.get(b"Subtype").and_then(Object::as_name).is_ok_and(|s| s == b"Form")) {
                        self.form(f, resources, g.clone());
                    }
                }
                _ => {}
            }
        }
    }

    /// Draws a text at `at`, which moves on to its end.
    fn show(&mut self, g: &Drawn<'a>, at: &mut Matrix, bytes: &[u8]) {
        // (A string may have 32,767 bytes. What a font makes of one is longer.)
        let Some(font) = g.font.as_ref().filter(|_| self.out.len() < self.room && bytes.len() <= 1 << 16) else {
            self.left_out = true;
            return;
        };
        let size = if font.pairs { 2 } else { 1 };
        // Ghostscript makes the blank in `. A` with letters set wide apart. (A
        // whole word set that way is a heading and stays a word.)
        let loose = !self.wide && bytes.len() <= 3 * size && g.spacing > 0.15 * g.size * font.em;
        if loose && bytes.len() > size {
            for code in bytes.chunks(size) {
                self.show(g, at, code);
            }
            return;
        }
        let mut far = 0.0;
        for code in bytes.chunks(size) {
            far += font.width(code.iter().fold(0, |n, b| n * 256 + u32::from(*b))) * g.size + g.spacing;
            if code == [32u8] {
                far += g.word;
            }
        }
        let from = both(at, &g.page);
        let to = both(&moved((far - if loose { g.spacing } else { 0.0 }) * g.stretch, 0.0, at), &g.page);
        *at = moved(far * g.stretch, 0.0, at);
        let mut text = String::new();
        // (Letters in front of one that has no name count.) There are encodings
        // nobody here knows, those of older Chinese files for one.
        if font.letters.write_to_string(bytes, &mut text).is_err() && !bytes.trim_ascii().is_empty() {
            self.left_out = true;
        }
        if text.is_empty() {
            return;
        }
        // (Some fonts call their blank a tab, which parts cells here.)
        let text = text.replace('\t', " ");
        let em = g.size * g.stretch * font.em;
        let (wx, wy) = (em * from[0], em * from[1]);
        let long = wx.hypot(wy);
        let (way, em) = if long.is_finite() && long > 1e-9 { ((wx / long, wy / long), long) } else { ((1.0, 0.0), 1.0) };
        let start = Spot { x: from[4], y: from[5], way, em, high: (g.size * font.em).abs() * from[2].hypot(from[3]) };
        match self.between(&start) {
            "\n" if self.out.ends_with('\n') => {}
            " " if self.out.ends_with(char::is_whitespace) || text.starts_with(char::is_whitespace) => {}
            s => self.out.push_str(s),
        }
        self.out.push_str(&text);
        self.anew = false;
        self.last = Some(Spot { x: to[4], y: to[5], ..start });
    }

    /// What stands between the last text and one that begins at `now`.
    fn between(&self, now: &Spot) -> &'static str {
        let Some(last) = &self.last else { return "" };
        let (dx, dy) = (now.x - last.x, now.y - last.y);
        let along = dx * now.way.0 + dy * now.way.1;
        let across = (dx * now.way.1 - dy * now.way.0).abs();
        let turned = now.way.0 * last.way.0 + now.way.1 * last.way.1 < 0.9;
        // (Half a letter up or down: a small figure like the one in m².)
        if self.anew || turned || across > now.high.max(last.high) * 0.5 || along < -now.em.max(last.em) {
            "\n"
        } else if along > now.em.max(last.em) * 1.5 {
            "\t"
        } else if along > now.em.min(last.em) * 0.15 {
            " "
        } else {
            ""
        }
    }

    /// The text of a form: a page laid into this one, a stamp, a field.
    fn form(&mut self, f: &'a Stream, around: &[&'a Dictionary], mut g: Drawn<'a>) {
        let doc = self.doc;
        let me: *const Stream = f;
        if self.inside.contains(&me) {
            return;
        }
        let data = if self.inside.len() < 20 && self.forms > 0 { f.decompressed_content_with_limit(self.bytes).ok() } else { None };
        let Some(data) = data else {
            self.left_out = true;
            return;
        };
        self.forms -= 1;
        self.bytes = self.bytes.saturating_sub(data.len());
        let own = f.dict.get_deref(b"Resources", doc).and_then(Object::as_dict).ok();
        let resources: Vec<&'a Dictionary> = own.into_iter().chain(around.iter().copied()).collect();
        let place: Vec<f64> = f.dict.get_deref(b"Matrix", doc).and_then(Object::as_array).into_iter().flatten().filter_map(|o| o.as_float().ok()).map(f64::from).collect();
        if let Ok(m) = Matrix::try_from(place) {
            g.page = both(&m, &g.page);
        }
        self.inside.push(me);
        self.walk(&data, &resources, g);
        self.inside.pop();
    }

    /// What lies on the page and is no part of it: fields somebody filled in,
    /// text typed over it, stamps. Each is a line behind the text of the page.
    fn put_on(&mut self, page: ObjectId) {
        let doc = self.doc;
        // Where the fields of a form find the fonts they do not name themselves.
        let fonts: Vec<&'a Dictionary> = doc.catalog().ok().and_then(|c| c.get_deref(b"AcroForm", doc).ok()?.as_dict().ok()?.get_deref(b"DR", doc).ok()?.as_dict().ok()).into_iter().collect();
        for a in doc.get_page_annotations(page).unwrap_or_default() {
            let kind = a.get(b"Subtype").and_then(Object::as_name).unwrap_or_default();
            let field = kind == b"Widget";
            let hidden = a.get(b"F").and_then(Object::as_i64).is_ok_and(|f| f & 0x22 != 0);
            if hidden || !field && kind != b"FreeText" && kind != b"Stamp" {
                continue;
            }
            if self.out.len() >= self.room {
                self.left_out = true;
                break;
            }
            // (What a field is, it may have from the one above it.)
            let mut up: Vec<&'a Dictionary> = vec![a];
            let mut one = a;
            while field && up.len() < 10 {
                let Some(above) = one.get_deref(b"Parent", doc).ok().and_then(|o| o.as_dict().ok()) else { break };
                up.push(above);
                one = above;
            }
            let entry = |key: &[u8]| up.iter().copied().find_map(|d| d.get_deref(key, doc).ok());
            let words = |key: &[u8]| entry(key).and_then(|o| lopdf::decode_text_string(o).ok()).map(|t| t.trim().to_string()).filter(|t| !t.is_empty());
            let look = a.get_deref(b"AP", doc).and_then(Object::as_dict).and_then(|ap| ap.get_deref(b"N", doc)).and_then(Object::as_stream).ok();
            let sort = entry(b"FT").and_then(|o| o.as_name().ok()).unwrap_or_default();
            let kept: &[u8] = if field { b"V" } else { b"Contents" };
            let value = if field && sort == b"Btn" {
                a.get(b"AS").and_then(Object::as_name).ok().filter(|s| *s != b"Off").map(|s| format!("[x] {}", String::from_utf8_lossy(s)))
            } else {
                // A typed value is kept as it is; drawn into boxes its figures stand apart.
                let typed = words(b"V").filter(|_| field && sort == b"Tx");
                typed.or_else(|| look.map(|f| self.apart(f, &fonts)).filter(|t| !t.is_empty())).or_else(|| words(kept))
            };
            if let Some(value) = value {
                let name = words(b"TU").or_else(|| words(b"T")).filter(|_| field);
                self.line(&name.map_or(value.clone(), |n| format!("{n}: {value}")));
            }
        }
    }

    /// The text of a form that stands for itself.
    fn apart(&mut self, f: &'a Stream, fonts: &[&'a Dictionary]) -> String {
        let page = std::mem::take(&mut self.out);
        (self.last, self.anew) = (None, false);
        self.form(f, fonts, Drawn::new());
        std::mem::replace(&mut self.out, page).trim().to_string()
    }
}

/// Text of each page in the range, as `(page_index, text)`, and how many pages
/// there are. After `until` no further page is read.
pub fn pdf_page_texts(path: &Path, pages: Option<&str>, max_pages: usize, until: Instant) -> Result<(Vec<(usize, String)>, usize), String> {
    let doc = load_pdf(path)?;
    let ids: Vec<ObjectId> = doc.page_iter().collect();
    let total = ids.len();
    let (start, end) = parse_page_range(pages, total, max_pages)?;
    let mut reader = PdfText::new(&doc);
    let mut out = Vec::new();
    for (idx, id) in ids.into_iter().enumerate().take(end.saturating_add(1)).skip(start) {
        if !out.is_empty() && (Instant::now() > until || reader.room == 0) {
            break;
        }
        out.push((idx, reader.page(id)));
    }
    Ok((out, total))
}

/// The text of every page of a PDF in memory, as far as it can be read before
/// `until`, and how many pages it has.
pub fn pdf_texts_in(bytes: &[u8], until: Instant) -> Result<(Vec<String>, usize), String> {
    let doc = open_pdf(bytes, MAX_PDF_ROOM)?;
    let pages: Vec<ObjectId> = doc.page_iter().collect();
    let mut reader = PdfText::new(&doc);
    let mut out = Vec::new();
    for id in &pages {
        if Instant::now() > until || reader.room == 0 {
            break;
        }
        out.push(reader.page(*id));
    }
    Ok((out, pages.len()))
}

pub fn pdf_pages(path: &Path, pages: Option<&str>, max_pages: usize, max_chars: usize) -> Result<PdfExtract, String> {
    let (texts, total) = pdf_page_texts(path, pages, max_pages, Instant::now() + Duration::from_secs(600))?;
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
    fn a_file_made_to_be_slow_is_read_at_once() {
        // Tens of thousands of attributes on one cell: a few kilobytes when packed.
        let many: String = (0..60_000).map(|i| format!(" a{i}=\"\"")).collect();
        let sheet = format!("<worksheet><sheetData><row r=\"1\"><c{many} r=\"A1\" t=\"inlineStr\"><is><t>đọc được</t></is></c></row></sheetData></worksheet>");
        let path = std::env::temp_dir().join(format!("puni-slow-{}.xlsx", uuid::Uuid::new_v4().simple()));
        make_zip(&path, &[
            ("xl/workbook.xml", r#"<workbook xmlns:r="r"><sheets><sheet name="S" sheetId="1" r:id="rId1"/></sheets></workbook>"#),
            ("xl/_rels/workbook.xml.rels", r#"<Relationships><Relationship Id="rId1" Target="worksheets/sheet1.xml"/></Relationships>"#),
            ("xl/worksheets/sheet1.xml", &sheet),
        ]);
        let begun = std::time::Instant::now();
        let shown: Vec<String> = office_lines(&path).unwrap().iter().map(DocLine::shown).collect();
        let _ = std::fs::remove_file(&path);
        assert!(shown.iter().any(|l| l.contains("đọc được")), "{shown:?}");
        // (Half a minute before; a debug build on a busy PC gets its time.)
        assert!(begun.elapsed().as_secs() < 5, "{:?}", begun.elapsed());
    }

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

    /// The cells of a table stay under their headings, whatever stands in them.
    #[test]
    fn a_row_of_a_word_table_is_one_line() {
        let cell = |more: &str, text: &str| format!("<w:tc><w:tcPr><w:tcW w:w=\"100\"/>{more}</w:tcPr><w:p>{}</w:p></w:tc>", if text.is_empty() { String::new() } else { format!("<w:r><w:t>{text}</w:t></w:r>") });
        let row = |cells: &[&str]| format!("<w:tr>{}</w:tr>", cells.iter().map(|c| cell("", c)).collect::<String>());
        let body = [
            "<w:p><w:r><w:t>Bảng giá</w:t></w:r></w:p>".to_string(),
            format!("<w:tbl><w:tblPr/><w:tblGrid/>{}{}{}{}{}</w:tbl>", row(&["Tên", "Giá cũ", "Giá mới", "Ghi chú"]), row(&["Áo thun", "150.000", "", "hết hàng"]), row(&["Quần jean", "", "320.000", ""]), row(&["Mũ", "50.000", "", ""]), row(&["", "", "", ""])),
            // Cells over several columns and rows, two paragraphs in one, a table in one.
            format!("<w:tbl><w:tr>{}{}</w:tr><w:tr><w:trPr><w:gridBefore w:val=\"1\"/></w:trPr>{}{}</w:tr><w:tr>{}<w:tc><w:p><w:r><w:t>một</w:t></w:r></w:p><w:p/><w:p><w:r><w:t>hai</w:t></w:r></w:p>{}</w:tc>{}</w:tr></w:tbl>", cell("<w:gridSpan w:val=\"2\"/>", "Tổng"), cell("<w:vMerge w:val=\"restart\"/>", "9"), cell("", "b"), cell("<w:vMerge/>", ""), cell("", "x"), format!("<w:tbl>{}</w:tbl>", row(&["trong", "ngoài"])), cell("<w:vMerge w:val=\"continue\"/>", "")),
            // A frame around text is no table.
            format!("<w:tbl><w:tr><w:tc>{}</w:tc></w:tr></w:tbl>", ["Điều 1", "Điều 2"].map(|t| format!("<w:p><w:r><w:t>{t}</w:t></w:r></w:p>")).concat()),
            format!("<w:tbl>{}</w:tbl>", row(&["dài ".repeat(600).as_str(), "", "ngắn"])),
            "<w:p><w:r><w:t>Hết</w:t></w:r></w:p>".to_string(),
        ]
        .concat();
        let (lines, whole) = paragraphs(&format!("<w:document><w:body>{body}</w:body></w:document>"), &mut Room::new());
        assert!(whole);
        let long = format!("[column 1] {}", "dài ".repeat(600).trim_end());
        let want = [
            ("Bảng giá", ""),
            ("Tên | Giá cũ | Giá mới | Ghi chú", "table=1,row=1"),
            ("Áo thun | 150.000 |  | hết hàng", "table=1,row=2"),
            ("Quần jean |  | 320.000 |", "table=1,row=3"),
            ("Mũ | 50.000 |  |", "table=1,row=4"),
            ("Tổng |  | 9", "table=2,row=1"),
            (" | b | (as above)", "table=2,row=2"),
            ("x | một / hai / trong | ngoài | (as above)", "table=2,row=3"),
            ("Điều 1", "table=4,row=1"),
            ("Điều 2", "table=4,row=1"),
            (long.as_str(), "table=5,row=1"),
            ("[column 3] ngắn", "table=5,row=1"),
            ("Hết", ""),
        ];
        assert_eq!(lines.iter().map(|(text, place)| (text.as_str(), place.as_str())).collect::<Vec<_>>(), want);
        // The same in slides, which write it in their own way.
        let slide = "<p:sld><a:tbl><a:tr><a:tc><a:txBody><a:p><a:r><a:t>Tên</a:t></a:r></a:p></a:txBody></a:tc><a:tc><a:txBody><a:p><a:endParaRPr/></a:p></a:txBody></a:tc><a:tc><a:txBody><a:p><a:r><a:t>Giá</a:t></a:r><a:br><a:rPr/></a:br><a:r><a:t>mới</a:t></a:r></a:p></a:txBody></a:tc></a:tr><a:tr><a:tc vMerge=\"1\"><a:txBody><a:p/></a:txBody></a:tc><a:tc/><a:tc><a:txBody><a:p><a:r><a:t>5</a:t></a:r></a:p></a:txBody></a:tc></a:tr></a:tbl></p:sld>";
        let (lines, _) = paragraphs(slide, &mut Room::new());
        assert_eq!(lines.iter().map(|l| l.0.as_str()).collect::<Vec<_>>(), ["Tên |  | Giá / mới", "(as above) |  | 5"]);
    }

    /// A stamp in a text box, drawn twice for old and new programs, stands
    /// inside the paragraph it is anchored in.
    #[test]
    fn a_text_box_does_not_swallow_its_paragraph() {
        let dir = std::env::temp_dir().join(format!("punibot-docs-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("a.docx");
        let stamp = "<w:txbxContent><w:p><w:pPr><w:tabs><w:tab w:val=\"left\"/></w:tabs></w:pPr><w:r><w:t>MẬT</w:t></w:r></w:p></w:txbxContent>";
        let xml = format!(
            "<w:document><w:body><w:p><w:pPr><w:tabs><w:tab w:val=\"left\" w:pos=\"720\"/></w:tabs></w:pPr><w:r><w:t xml:space=\"preserve\">Tổng giá trị hợp đồng: </w:t></w:r><w:r><mc:AlternateContent><mc:Choice Requires=\"wps\">{stamp}</mc:Choice><mc:Fallback>{stamp}</mc:Fallback></mc:AlternateContent></w:r><w:r><w:t>150.000.000 đồng</w:t></w:r></w:p><w:p><w:r><w:t>Hạn: 12</w:t><w:noBreakHyphen/><w:t>24 th</w:t><w:softHyphen/><w:t>áng</w:t><w:tab/><w:t>x</w:t></w:r></w:p></w:body></w:document>"
        );
        make_zip(&path, &[("word/document.xml", xml.as_str())]);
        let lines: Vec<(String, String)> = office_lines(&path).unwrap().into_iter().map(|l| (l.text, l.locator)).collect();
        let want = [("MẬT", "paragraph=1"), ("Tổng giá trị hợp đồng: 150.000.000 đồng", "paragraph=2"), ("Hạn: 12-24 tháng\tx", "paragraph=3")];
        assert_eq!(lines, want.map(|(a, b)| (a.to_string(), b.to_string())));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// What could not be read is said, and nothing takes the place of something else.
    #[test]
    fn a_document_that_is_read_in_part_says_so() {
        let dir = std::env::temp_dir().join(format!("punibot-docs-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&dir).unwrap();
        let read = |parts: &[(&str, &str)], ext: &str, most: u64| -> Vec<String> {
            let path = dir.join("x");
            make_zip(&path, parts);
            lines_up_to(Box::new(std::fs::File::open(&path).unwrap()), ext, most).unwrap().iter().map(DocLine::shown).collect()
        };
        let book = ("xl/workbook.xml", r#"<workbook><sheets><sheet name="Sổ" sheetId="1"/><sheet name="Mất" sheetId="2"/></sheets></workbook>"#);
        let names = ("xl/sharedStrings.xml", "<sst><si><t>Tên</t></si><si/><si><t>An</t></si><si><t>Bình</t></si></sst>");
        let rows: String = (1..=60).map(|r| format!(r#"<row r="{r}"><c r="A{r}" t="s"><v>{}</v></c><c r="B{r}"><v>{r}</v></c></row>"#, if r == 1 { 1 } else { 2 + r % 2 })).collect();
        let sheet = format!("<worksheet><sheetData>{rows}</sheetData></worksheet>");
        let all = read(&[book, names, ("xl/worksheets/sheet1.xml", sheet.as_str())], "xlsx", MAX_PART_BYTES);
        assert_eq!(all[..5], ["--- Sheet: Sổ ---", "row\tA\tB", "1\t\t1", "2\tAn\t2", "3\tBình\t3"]);
        assert_eq!(all[61..], ["60\tAn\t60", "--- Sheet: Mất ---", "(The sheet \"Mất\" is too long or damaged: its rows behind 0 were not read)"]);
        // The end of the sheet, and of the texts, is over the limit.
        let part = read(&[book, names, ("xl/worksheets/sheet1.xml", sheet.as_str())], "xlsx", 2_000);
        assert!(part[4] == "3\tBình\t3" && !part.iter().any(|l| l.starts_with("60\t")), "{part:?}");
        assert!(part.iter().any(|l| l.starts_with("(The sheet \"Sổ\" is too long or damaged: its rows behind ")), "{part:?}");
        let long = names.1.replace("</sst>", &format!("<si><t>{}</t></si></sst>", "ộ".repeat(100)));
        for most in 170..175 {
            let part = read(&[("xl/workbook.xml", r#"<workbook><sheets><sheet name="A" sheetId="1"/></sheets></workbook>"#), ("xl/sharedStrings.xml", long.as_str()), ("xl/worksheets/sheet1.xml", r#"<sheetData><row r="1"><c r="A1" t="s"><v>3</v></c><c r="B1" t="s"><v>4</v></c></row></sheetData>"#)], "xlsx", most);
            assert!(part[2] == "1\tBình\t[text not read]" && part.last().unwrap().starts_with("(The texts of this workbook are too long"), "{most}: {part:?}");
        }
        let text = format!("<w:document>{}</w:document>", "<w:p><w:r><w:t>một dòng</w:t></w:r></w:p>".repeat(50));
        let part = read(&[("word/document.xml", text.as_str())], "docx", 1_000);
        assert!(part[0] == "một dòng" && part.len() < 50 && part.last().unwrap().starts_with("(The document goes on here"), "{part:?}");
        assert_eq!(read(&[("word/document.xml", text.as_str())], "docx", MAX_PART_BYTES).len(), 50);
        // All of it stands in one table, which does not end either.
        let part = read(&[("word/document.xml", text.replace("<w:document>", "<w:document><w:tbl><w:tr><w:tc>").as_str())], "docx", 1_000);
        assert!(part[0] == "một dòng" && part.len() > 10 && part.last().unwrap().starts_with("(The document goes on here"), "{part:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn archive(parts: &[(&str, &str)]) -> Zip {
        let mut z = zip::ZipWriter::new(Cursor::new(Vec::<u8>::new()));
        for (name, body) in parts {
            // (Not packed: that takes long in a debug build.)
            z.start_file(*name, zip::write::SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored)).unwrap();
            z.write_all(body.as_bytes()).unwrap();
        }
        let source: Box<dyn Source> = Box::new(z.finish().unwrap());
        Zip { zip: zip::ZipArchive::new(source).unwrap(), most: MAX_PART_BYTES, left: MAX_ALL_PARTS, room: Room::new() }
    }

    /// Everything that is kept of a document.
    fn kept(lines: &[DocLine]) -> usize {
        lines.iter().map(|l| l.text.len() + l.locator.len() + l.front.len()).sum()
    }

    fn says_so(lines: &[DocLine]) -> bool {
        lines.last().is_some_and(|l| l.locator == INCOMPLETE)
    }

    /// Small files that ask for much: each of them stands for one that would
    /// have taken all the memory there is.
    #[test]
    fn a_small_file_does_not_become_a_large_one() {
        let book = |name: &str| format!("<workbook><sheets><sheet name=\"{name}\" sheetId=\"1\"/></sheets></workbook>");
        let sheet = |rows: &str| format!("<worksheet><sheetData>{rows}</sheetData></worksheet>");
        // A long name of the sheet, which stands at every row.
        let rows = sheet(&"<row><c><v>1</v></c></row>".repeat(2_000));
        let lines = xlsx_lines(&mut archive(&[("xl/workbook.xml", &book(&"A".repeat(10_000))), ("xl/worksheets/sheet1.xml", &rows)])).unwrap();
        assert!(lines.len() == 2_002 && !says_so(&lines) && kept(&lines) < 400_000, "{} lines, {} bytes", lines.len(), kept(&lines));
        assert_eq!((lines[2_001].text.as_str(), lines[2_001].front.as_str()), ("1", "2000\t"));
        // One long text in every cell of a row.
        let texts = format!("<sst><si><t>{}</t></si></sst>", "x".repeat(4 << 20));
        let cells = sheet(&format!("<row r=\"1\"><c><v>5</v></c></row><row r=\"2\">{}</row>", "<c t=\"s\"><v>0</v></c>".repeat(500)));
        let lines = xlsx_lines(&mut archive(&[("xl/workbook.xml", &book("S")), ("xl/sharedStrings.xml", &texts), ("xl/worksheets/sheet1.xml", &cells)])).unwrap();
        assert!(says_so(&lines) && kept(&lines) < 1_000 && lines.iter().any(|l| l.text == "5"), "{} bytes", kept(&lines));
        // One long formula shared by many cells, and cells at the far end of their rows.
        let long = format!("<row><c r=\"A1\"><f si=\"0\">{}</f><v>1</v></c></row>", "1+".repeat(500_000));
        let far = "<row><c r=\"XFD1\"></c><c r=\"B1\"><f si=\"0\"/><v>7</v></c></row>".repeat(2_000);
        let lines = xlsx_lines(&mut archive(&[("xl/workbook.xml", &book("S")), ("xl/worksheets/sheet1.xml", &sheet(&format!("{long}{far}")))])).unwrap();
        assert!(!says_so(&lines) && lines.len() == 2_004 && lines[5].text == "\t7" && kept(&lines) < 100_000, "{} lines, {} bytes", lines.len(), kept(&lines));
        // The same part under many names of sheets.
        let many = format!("<workbook><sheets>{}</sheets></workbook>", "<sheet name=\"S\" id=\"a\"/>".repeat(50));
        let rels = "<Relationships><Relationship Id=\"a\" Target=\"worksheets/sheet1.xml\"/></Relationships>";
        let mut zip = archive(&[("xl/workbook.xml", &many), ("xl/_rels/workbook.xml.rels", rels), ("xl/worksheets/sheet1.xml", &rows)]);
        zip.left = 200_000;
        let lines = xlsx_lines(&mut zip).unwrap();
        assert!(says_so(&lines) && (2_000..10_000).contains(&lines.len()), "{}", lines.len());

        // Tables whose cells claim more than there is, and paragraphs without an end.
        let text = |xml: &str| paragraphs(xml, &mut Room::new());
        let cell = |more: &str| format!("<w:tc>{more}<w:p><w:r><w:t>a</w:t></w:r></w:p></w:tc>");
        let (lines, whole) = text(&format!("<w:tbl><w:tr>{}{}{}</w:tr></w:tbl>", "<w:gridBefore w:val=\"100\"/>".repeat(5_000), cell(""), cell("")));
        assert!(whole && lines.len() == 1 && lines[0].0.len() < 400, "{lines:?}");
        let (lines, whole) = text(&format!("<w:tbl><w:tr>{}</w:tr></w:tbl>", cell("<w:gridSpan w:val=\"100\"/>").repeat(900)));
        assert!(whole && lines.len() == 1 && lines[0].0.len() < 10_000, "{}", lines[0].0.len());
        for endless in [format!("<w:p><w:r><w:t>a</w:t></w:r></w:p>{}", "<w:p>".repeat(50_000)), format!("<w:tbl><w:tr>{}", cell("").repeat(50_000))] {
            let (lines, whole) = text(&endless);
            assert!(!whole && lines[0].0.starts_with('a') && lines.len() < 1_000, "{}", lines.len());
        }
        // Many slides: all of them together count.
        let slide = format!("<p:sld>{}</p:sld>", "<a:p><a:r><a:t>một dòng</a:t></a:r></a:p>".repeat(20));
        let mut zip = archive(&[("ppt/slides/slide1.xml", &slide), ("ppt/slides/slide2.xml", &slide), ("ppt/slides/slide3.xml", &slide)]);
        zip.room.text = 300;
        let lines = pptx_lines(&mut zip).unwrap();
        assert!(says_so(&lines) && lines[1].text == "một dòng" && kept(&lines) < 2_500, "{}", kept(&lines));
    }

    /// A long workbook somebody really has.
    #[test]
    fn a_long_workbook_is_read_to_its_end() {
        let rows: String = (1..=100_000).map(|r| format!("<row r=\"{r}\"><c r=\"A{r}\" t=\"s\"><v>{}</v></c><c r=\"B{r}\"><v>{r}</v></c><c r=\"D{r}\"><v>150000</v></c></row>", r % 2)).collect();
        let sheet = format!("<worksheet><dimension ref=\"A1:XFD1048576\"/><sheetData>{rows}</sheetData><mergeCells><mergeCell ref=\"A1:XFD1048576\"/></mergeCells></worksheet>");
        let lines = xlsx_lines(&mut archive(&[
            ("xl/workbook.xml", "<workbook><sheets><sheet name=\"Sổ bán hàng\" sheetId=\"1\"/></sheets></workbook>"),
            ("xl/sharedStrings.xml", "<sst><si><t>Áo thun</t></si><si><t>Quần jean</t></si></sst>"),
            ("xl/worksheets/sheet1.xml", &sheet),
        ]))
        .unwrap();
        assert!(lines.len() == 100_002 && !says_so(&lines), "{}", lines.len());
        assert_eq!((lines[100_001].text.as_str(), lines[100_001].locator.as_str()), ("Áo thun\t100000\t\t150000", "sheet=\"Sổ bán hàng\",row=100000"));
    }

    #[test]
    fn the_text_of_all_pages_of_a_pdf_has_its_limit() {
        let page = "BT /F2 10 Tf 72 700 Td (mot) Tj 0 -20 Td (hai ba bon) Tj 0 -20 Td (nam) Tj ET";
        let doc = pdf_of(&[page, page], Vec::new());
        assert_eq!(pages_of(&doc), ["mot\nhai ba bon\nnam"; 2]);
        let mut reader = PdfText::new(&doc);
        reader.room = 8;
        let pages: Vec<String> = doc.page_iter().map(|id| reader.page(id)).collect();
        assert_eq!(pages, ["mot\nhai ba bon\n(Not all of this page could be read.)\n", "(Not all of this page could be read.)\n"]);
        assert_eq!(reader.room, 0);
        // No string is that long.
        let long = format!("BT /F2 10 Tf 72 700 Td (mot) Tj ({}) Tj ET", "a".repeat(70_000));
        assert_eq!(pages_of(&pdf_of(&[&long], Vec::new())), ["mot\n(Not all of this page could be read.)\n"]);
    }

    /// A PDF of one page that says "mot", with these lists of objects: where each one
    /// begins, and what they are. (Written by hand: lopdf only writes lists of its own.)
    fn with_lists(lists: &[(&str, &str)]) -> Vec<u8> {
        let stream = |head: &str, data: &[u8]| [format!("<<{head}/Length {}>>\nstream\n", data.len()).as_bytes(), data, b"\nendstream".as_slice()].concat();
        let mut objects = vec![
            b"<</Type/Catalog/Pages 2 0 R>>".to_vec(),
            b"<</Type/Pages/Kids[3 0 R]/Count 1>>".to_vec(),
            b"<</Type/Page/Parent 2 0 R/Contents 4 0 R/Resources<</Font<</F1<</Type/Font/Subtype/Type1/BaseFont/Courier>>>>>>>>".to_vec(),
            stream("", b"BT /F1 10 Tf 72 700 Td (mot) Tj ET"),
        ];
        for (index, inside) in lists {
            let mut packed = Stream::new(Dictionary::new(), format!("{index}\n{inside}").into_bytes());
            packed.compress().unwrap();
            let head = format!("/Type/ObjStm/N {}/First {}/Filter/FlateDecode", index.split(' ').count() / 2, index.len() + 1);
            objects.push(stream(&head, &packed.content));
        }
        let mut out = b"%PDF-1.5\n".to_vec();
        let mut table = format!("xref\n0 {}\n0000000000 65535 f \n", objects.len() + 1);
        for (i, object) in objects.iter().enumerate() {
            table.push_str(&format!("{:010} 00000 n \n", out.len()));
            out.extend([format!("{} 0 obj\n", i + 1).as_bytes(), object.as_slice(), b"\nendobj\n".as_slice()].concat());
        }
        let at = out.len();
        out.extend(format!("{table}trailer\n<</Size {}/Root 1 0 R>>\nstartxref\n{at}\n%%EOF\n", objects.len() + 1).into_bytes());
        out
    }

    /// A few kilobytes that become gigabytes. (With less room here, to be quick.)
    #[test]
    fn a_pdf_made_to_take_all_memory_is_not_opened() {
        const ROOM: usize = 20_000_000;
        let zeros = |n: usize| format!("[{}]", "0 ".repeat(n));
        let (long, short) = (zeros(200_000), zeros(20_000));
        let named = (900..910).map(|n| format!("{n} 0")).collect::<Vec<_>>().join(" ");
        for (lists, what) in [(vec![("900 0", long.as_str())], "one long list"), (vec![("900 0", short.as_str()); 10], "many short ones"), (vec![(named.as_str(), short.as_str())], "one object with many names")] {
            let bytes = with_lists(&lists);
            assert!(bytes.len() < 10_000, "{what}: {}", bytes.len());
            assert!(open_pdf(&bytes, ROOM).is_err_and(|e| e.starts_with("failed to open PDF: it has too many parts to be opened at once (a very long table")), "{what}");
        }
        // One of them alone is no harm, and all that a PDF has inside of it is there.
        let doc = open_pdf(&with_lists(&[("900 0 901 40002", &format!("{short} (hai)"))]), ROOM).unwrap();
        assert_eq!(pages_of(&doc), ["mot"]);
        assert!(doc.get_object((900, 0)).unwrap().as_array().unwrap().len() == 20_000 && doc.get_object((901, 0)).unwrap().as_str().unwrap() == b"hai");
        // Nor is a long document that is packed as programs do it.
        let page = "BT /F2 10 Tf 72 700 Td (mot) Tj 0 -20 Td (hai ba bon) Tj ET";
        let mut bytes = Vec::new();
        pdf_of(&[page; 300], Vec::new()).save_modern(&mut bytes).unwrap();
        assert!(bytes.windows(6).any(|w| w == b"ObjStm"));
        assert_eq!(pages_of(&open_pdf(&bytes, ROOM).unwrap()), ["mot\nhai ba bon"; 300]);
        assert_eq!(pdf_texts_in(&bytes, Instant::now() + Duration::from_secs(60)).unwrap().1, 300);
    }

    /// A long price list as Word packs it: each cell is an object, and so is what it says.
    #[test]
    fn a_long_table_is_no_reason_to_refuse_a_pdf() {
        let (rows, columns) = (45, 10);
        let cell = "<</P 123456 0 R/S/TD/Type/StructElem/K[ 123457 0 R] /Pg 1203 0 R>> <</P 123456 0 R/S/P/Type/StructElem/K[ 77] /Pg 1203 0 R>> ";
        let row = format!("<</P 123456 0 R/S/TR/Type/StructElem/K[{}] /Pg 1203 0 R>> {}", " 123456 0 R".repeat(columns), cell.repeat(columns));
        // (With where the page says which cell stands where.)
        let inside = format!("{}[{}]", row.repeat(rows), " 123456 0 R".repeat(rows * columns));
        let page = Stream::new(lopdf::dictionary! { "Type" => "ObjStm", "N" => 1, "First" => 6 }, format!("900 0\n{inside}").into_bytes());
        let one = weight(&page);
        assert!(one > 2_000_000 && one.saturating_mul(1_000) < MAX_PDF_ROOM, "{one}");
    }

    #[test]
    fn a_page_with_an_endless_operation_is_left_out() {
        let long = format!("BT /F2 10 Tf 72 700 Td (mot) Tj [{}] TJ ET", "0 ".repeat(MAX_OPERANDS / 2 + 1));
        assert_eq!(pages_of(&pdf_of(&[&long, "BT /F2 10 Tf 72 700 Td (hai) Tj ET"], Vec::new())), ["(Not all of this page could be read.)\n", "hai"]);
        // Many short ones are no harm.
        let drawing = "0.5 0 m 1 -1.5 l S\n[(mot) -20 (hai)] TJ\n".repeat(MAX_OPERANDS / 30);
        assert!(drawing.len() > MAX_OPERANDS && !endless(drawing.as_bytes()));
    }

    /// A PDF whose pages draw this, with the fonts `F1` (a standard one, without
    /// widths), `F2` (every letter half as wide as it is high), `F3` (two bytes a
    /// letter: 1 to 4 are Đ, ồ, n, g) and `F4` (in an encoding nobody here knows),
    /// and with these forms.
    fn pdf_of(pages: &[&str], forms: Vec<(&str, lopdf::Stream)>) -> lopdf::Document {
        use lopdf::dictionary;
        let mut doc = Document::with_version("1.5");
        let root = doc.new_object_id();
        let f1 = dictionary! { "Type" => "Font", "Subtype" => "Type1", "BaseFont" => "Helvetica", "Encoding" => "WinAnsiEncoding" };
        let names = "/CIDInit /ProcSet findresource begin\n12 dict begin\nbegincmap\n/CMapName /X def\n1 begincodespacerange\n<0000> <FFFF>\nendcodespacerange\n4 beginbfchar\n<0001> <0110>\n<0002> <1ED3>\n<0003> <006E>\n<0004> <0067>\nendbfchar\nendcmap\nCMapName currentdict /CMap defineresource pop\nend\nend\n";
        let names = doc.add_object(Stream::new(Dictionary::new(), names.as_bytes().to_vec()));
        let below = doc.add_object(dictionary! { "Type" => "Font", "Subtype" => "CIDFontType2", "BaseFont" => "X", "W" => vec![1.into(), vec![Object::Integer(722)].into(), 2.into(), 4.into(), 500.into()] });
        let f3 = dictionary! { "Type" => "Font", "Subtype" => "Type0", "BaseFont" => "X", "Encoding" => "Identity-H", "DescendantFonts" => vec![below.into()], "ToUnicode" => names };
        let f4 = dictionary! { "Type" => "Font", "Subtype" => "Type0", "BaseFont" => "SimSun", "Encoding" => "GBK-EUC-H", "DescendantFonts" => vec![below.into()] };
        let fonts = dictionary! { "F1" => f1, "F2" => half_wide(), "F3" => f3, "F4" => f4 };
        let mut drawn = Dictionary::new();
        for (name, form) in forms {
            drawn.set(name, doc.add_object(form));
        }
        let mut kids: Vec<Object> = Vec::new();
        for page in pages {
            let content = doc.add_object(Stream::new(Dictionary::new(), page.as_bytes().to_vec()));
            kids.push(doc.add_object(dictionary! { "Type" => "Page", "Parent" => root, "Contents" => content }).into());
        }
        let count = kids.len() as i64;
        doc.objects.insert(root, Object::Dictionary(dictionary! { "Type" => "Pages", "Kids" => kids, "Count" => count, "Resources" => dictionary! { "Font" => fonts, "XObject" => drawn } }));
        let catalog = doc.add_object(dictionary! { "Type" => "Catalog", "Pages" => root });
        doc.trailer.set("Root", catalog);
        doc
    }

    fn half_wide() -> Dictionary {
        lopdf::dictionary! { "Type" => "Font", "Subtype" => "TrueType", "BaseFont" => "Arial", "Encoding" => "WinAnsiEncoding", "FirstChar" => 32, "Widths" => vec![Object::Integer(500); 224] }
    }

    fn pages_of(doc: &lopdf::Document) -> Vec<String> {
        let mut reader = PdfText::new(doc);
        doc.page_iter().map(|id| reader.page(id)).collect()
    }

    /// Words, cells and lines of a PDF are known by where they stand.
    #[test]
    fn pdf_words_and_cells_stand_apart() {
        for (draws, want) in [
            ("BT /F2 10 Tf 72 700 Td (Ao thun) Tj 150 0 Td (150.000) Tj 100 0 Td (320.000) Tj -250 -14 Td (Quan jean) Tj 150 0 Td (90.000) Tj ET", "Ao thun\t150.000\t320.000\nQuan jean\t90.000"),
            // The parts of a word, and the word behind it.
            ("BT /F2 10 Tf 72 700 Td (o) Tj 5 0 Td (ver) Tj 20 0 Td (all) Tj ET", "over all"),
            ("BT /F2 10 Tf 72 700 Td [(T) 80 (est) -300 (word) -3000.5 (cell)] TJ ET", "Test word\tcell"),
            ("BT /F2 10 Tf 14 TL 72 700 Td (a) Tj T* (b) Tj (c) ' 0 0 (d) \" ET", "a\nb\nc\nd"),
            ("BT /F2 10 Tf 72 700 TD (a) Tj 0 -14 TD (b) Tj T* (c) Tj ET", "a\nb\nc"),
            // A small figure above the line, a line in two text objects, a page upside down.
            ("BT /F2 10 Tf 72 700 Td (25 m) Tj /F2 6 Tf 20 4 Td (2) Tj ET", "25 m2"),
            ("BT /F2 10 Tf 72 700 Td (Tong) Tj ET BT /F2 10 Tf 1 0 0 1 97 700 Tm (cong) Tj ET", "Tong cong"),
            ("q 0.75 0 0 -0.75 0 842 cm BT /F2 10 Tf 1 0 0 -1 72 100 Tm (mot) Tj 1 0 0 -1 72 114 Tm (hai) Tj ET Q", "mot\nhai"),
            // The size of the letters stands in the font or in the place.
            ("BT /F2 1 Tf 10 0 0 10 72 700 Tm (o) Tj 0.5 0 Td (ver) Tj 2 0 Td (all) Tj ET", "over all"),
            // Blanks made of letters set apart; a heading set wide stays a word.
            ("BT /F2 10 Tf 72 700 Td (x) Tj 5 Tc 5 0 Td (.E) Tj 0 Tc 15 0 Td (mbed) Tj ET", "x. Embed"),
            ("BT /F2 10 Tf 2 Tc 72 700 Td (THONG BAO) Tj ET", "THONG BAO"),
            // The same in parts, and blanks between letters whose spacing is taken back.
            ("BT /F2 10 Tf 2 Tc 72 700 Td [(TH) 5 (ONG)] TJ ET", "THONG"),
            ("BT /F2 10 Tf 2 Tc 72 700 Td [(T) 18 (H) 5 (ON) -3 (G) -300 (BA) 5 (O)] TJ ET", "THONG BAO"),
            ("BT /F2 10 Tf 72 700 Td (belo) Tj 2.7 Tc 20 0 Td (wf) Tj 0 Tc 12.7 0 Td (or) Tj ET", "below for"),
            ("BT /F2 10 Tf 3 Tc 72 700 Td [(fn) 300 (oa)] TJ 0 Tc 26 0 Td (rg) Tj ET", "f no arg"),
            ("BT /F2 10 Tf 8 Tw 72 700 Td (a b) Tj 23 0 Td (c) Tj ET", "a bc"),
            // Widths nobody wrote down, and those of letters with two bytes.
            ("BT /F1 10 Tf 72 700 Td (Hel) Tj 15 0 Td (lo) Tj 10.56 0 Td (World) Tj ET", "Hello World"),
            ("BT /F3 10 Tf 72 700 Td <0001> Tj 7.22 0 Td <00020003> Tj 10 0 Td <0004> Tj 8 0 Td <0001> Tj ET", "Đồng Đ"),
        ] {
            let doc = pdf_of(&[draws], Vec::new());
            assert_eq!(pages_of(&doc), [want], "{draws}");
            // Nothing is lost, and nothing is there twice.
            let letters = |t: &str| t.chars().filter(|c| !c.is_whitespace()).collect::<String>();
            assert_eq!(letters(want), letters(&doc.extract_text(&[1]).unwrap()), "{draws}");
        }
        // Damaged numbers and fonts end nothing.
        for draws in ["BT /F2 0 Tf (a) Tj /F2 10 Tf 0 0 0 0 0 0 Tm (b) Tj ET", "Q Q BT /F2 10 Tf Td Tm TJ (c) Tj [[(d)]] TJ ET", "BT /Nope 10 Tf (e) Tj ET", "BT /F2 1e38 Tf 1e38 0 0 1e38 1e38 1e38 Tm (f) Tj (g) Tj ET", "BT (h) Tj ET", "/Nope Do cm"] {
            pages_of(&pdf_of(&[draws], Vec::new()));
        }
        assert_eq!(pages_of(&pdf_of(&["BT /Nope 10 Tf (e) Tj ET"], Vec::new())), ["(Not all of this page could be read.)\n"]);
        // A name in letters nobody here can read is missing beside its price.
        let named = pdf_of(&["BT /F2 10 Tf 72 700 Td (12.500) Tj /F4 10 Tf 60 0 Td <B0B2> Tj ET", "BT /F2 10 Tf 72 700 Td (12.500) Tj /F4 10 Tf 60 0 Td ( ) Tj () Tj ET"], Vec::new());
        assert_eq!(pages_of(&named), ["12.500\n(Not all of this page could be read.)\n", "12.500"]);
    }

    /// Pages laid into others, stamps and what somebody filled in.
    #[test]
    fn pdf_text_in_forms_and_fields_is_read() {
        use lopdf::dictionary;
        let form = |more: Dictionary, draws: &str| {
            let mut dict = dictionary! { "Type" => "XObject", "Subtype" => "Form" };
            dict.extend(&more);
            Stream::new(dict, draws.as_bytes().to_vec())
        };
        let own = dictionary! { "Resources" => dictionary! { "Font" => dictionary! { "Own" => half_wide() } } };
        let forms = vec![
            // It draws itself once more, which nobody can.
            ("Fm0", form(own, "BT /Own 10 Tf 72 650 Td (Inside 777) Tj ET /Fm0 Do")),
            ("Fm1", form(dictionary! { "Matrix" => vec![1.into(), 0.into(), 0.into(), 1.into(), 72.into(), 40.into()] }, "BT /F2 10 Tf (Stamp) Tj ET /Fm0 Do")),
            ("Im0", Stream::new(dictionary! { "Subtype" => "Image" }, b"BT (no) Tj ET".to_vec())),
        ];
        let mut doc = pdf_of(&["BT /F2 10 Tf 72 700 Td (Own) Tj ET /Fm0 Do BT /F2 10 Tf 72 600 Td (After) Tj ET /Im0 Do", "/Fm1 Do"], forms);
        assert_eq!(pages_of(&doc), ["Own\nInside 777\nAfter", "Stamp\nInside 777"]);
        // Fields, words typed over the page, and one that is hidden.
        let look = |doc: &mut Document, text: &str| {
            let f = doc.add_object(form(Dictionary::new(), &format!("/Tx BMC BT /F2 10 Tf 2 2 Td ({text}) Tj ET EMC")));
            dictionary! { "N" => f }
        };
        let parent = doc.add_object(dictionary! { "FT" => "Tx", "T" => Object::string_literal("Ho ten") });
        let place = doc.add_object(dictionary! { "Font" => dictionary! { "F2" => half_wide() } });
        let (typed, over) = (look(&mut doc, "N g u y e n"), look(&mut doc, "Da duyet"));
        let notes: Vec<Object> = vec![
            dictionary! { "Subtype" => "Widget", "Parent" => parent, "V" => Object::string_literal("Nguyen Van An"), "AP" => typed }.into(),
            dictionary! { "Subtype" => "Widget", "FT" => "Btn", "TU" => Object::string_literal("Dong y"), "AS" => "Yes" }.into(),
            dictionary! { "Subtype" => "Widget", "FT" => "Btn", "T" => Object::string_literal("Khong"), "AS" => "Off" }.into(),
            dictionary! { "Subtype" => "Widget", "FT" => "Tx", "T" => Object::string_literal("Trong") }.into(),
            dictionary! { "Subtype" => "FreeText", "AP" => over }.into(),
            dictionary! { "Subtype" => "FreeText", "F" => 2, "Contents" => Object::string_literal("hidden") }.into(),
            dictionary! { "Subtype" => "Link" }.into(),
        ];
        let first = doc.page_iter().next().unwrap();
        doc.get_object_mut(first).and_then(Object::as_dict_mut).unwrap().set("Annots", notes);
        doc.catalog_mut().unwrap().set("AcroForm", dictionary! { "DR" => place });
        assert_eq!(pages_of(&doc)[0], "Own\nInside 777\nAfter\nHo ten: Nguyen Van An\nDong y: [x] Yes\nDa duyet\n");
        // All of its text lies in a form: that is no scan.
        let path = std::env::temp_dir().join(format!("punibot-{}.pdf", uuid::Uuid::new_v4().simple()));
        doc.save(&path).unwrap();
        assert_eq!(pdf_pages(&path, Some("2"), 20, 9_000).unwrap().text, "--- Page 2 ---\nStamp\nInside 777");
        let _ = std::fs::remove_file(&path);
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
