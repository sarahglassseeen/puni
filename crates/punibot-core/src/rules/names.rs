//! Names of several words that stand in a sentence without quotation marks:
//! "thư mục Hợp đồng nhé", "bảng Công nợ tháng 12.xlsx".
//!
//! Where the name of a folder ends, or that of a file begins, no word tells for
//! certain. A guess that is wrong would look like protection and name nothing
//! that exists, so everything it may be is kept, with marks between the words,
//! and the disk says which one is meant: the longest name that is there.

use std::borrow::Cow;
use std::path::Path;

use super::checks::{Check, Item};
use super::reach::is_there;
use super::text::one_spelling;

/// Between two words of a folder's name: it may end here.
const ENDS: char = '\u{2005}';
/// ... and here it most likely does.
const LIKELY_END: char = '\u{2004}';
/// Between two words of a file's name: it may begin behind it.
const BEGINS: char = '\u{2006}';
const LIKELY_BEGIN: char = '\u{2008}';
const MARKS: [char; 4] = [ENDS, LIKELY_END, BEGINS, LIKELY_BEGIN];

/// `mark` between all words, `likely` in front of the word `at`.
fn joined(words: &[&str], at: usize, mark: char, likely: char) -> String {
    let mut out = String::new();
    for (i, w) in words.iter().enumerate() {
        if i > 0 {
            out.push(if i == at { likely } else { mark });
        }
        out.push_str(w);
    }
    out
}

/// A folder whose name begins with `words` and most likely is the first `n`.
pub(super) fn folder(words: &[&str], n: usize) -> String {
    joined(words, n, ENDS, LIKELY_END)
}

/// A file whose name ends with `words` and most likely begins with the one at
/// `from`.
pub(super) fn file(words: &[&str], from: usize) -> String {
    joined(words, from, BEGINS, LIKELY_BEGIN)
}

/// A pattern as people read it: with the likely name.
pub(super) fn shown(pattern: &str) -> Cow<'_, str> {
    if pattern.contains('\u{2}') {
        return Cow::Owned(pattern.replace('\u{2}', ""));
    }
    if !pattern.contains(MARKS) {
        return Cow::Borrowed(pattern);
    }
    let parts = pattern.split('/').map(|p| {
        let p = p.split(LIKELY_END).next().unwrap_or(p);
        let p = p.rsplit(LIKELY_BEGIN).next().unwrap_or(p).replace(MARKS, " ").replace(" ? ", " & ");
        // "Hợp đồng ?cũ?": brackets of some kind.
        let words = p.split(' ').scan(false, |open, w| {
            let first = !*open && w.starts_with('?');
            let w = if first { format!("({}", &w[1..]) } else { w.to_string() };
            *open |= first;
            let ends = *open && w.ends_with('?');
            *open &= !ends;
            Some(if ends { format!("{})", &w[..w.len() - 1]) } else { w })
        });
        words.collect::<Vec<_>>().join(" ")
    });
    Cow::Owned(parts.collect::<Vec<_>>().join("/"))
}

/// Of an entry that is nothing but the name: all its words, and the likely ones.
pub(super) fn exact(pattern: &str) -> Vec<String> {
    let (all, likely) = (pattern.replace(MARKS, " "), shown(pattern).into_owned());
    if all == likely { vec![all] } else { vec![all, likely] }
}

/// Every pattern it may stand for. `project`: where the chat works. What is
/// shorter than the longest name that is there is not meant.
fn readings(pattern: &str, project: Option<&Path>) -> Vec<String> {
    let Some(first) = pattern.find(MARKS) else { return vec![pattern.to_string()] };
    let from = pattern[..first].rfind(['/', '\\']).map_or(0, |i| i + 1);
    let to = pattern[first..].find('/').map_or(pattern.len(), |i| first + i);
    let (front, name, rest) = (&pattern[..from], &pattern[from..to], &pattern[to..]);
    let begins = name.contains([BEGINS, LIKELY_BEGIN]);
    let words: Vec<&str> = name.split(MARKS).collect();
    // The longest first.
    let mut all: Vec<String> = (0..words.len()).map(|cut| if begins { words[cut..].join(" ") } else { words[..words.len() - cut].join(" ") }).collect();
    // The name as it stands on the disk.
    let there = |n: &String| -> Option<String> {
        let path = format!("{front}{n}");
        if project.is_none() && !Path::new(&path).is_absolute() {
            return None;
        }
        let base = project.unwrap_or(Path::new(""));
        if !n.contains('?') {
            return is_there(base, &path).then(|| n.clone());
        }
        let want = one_spelling(n);
        let mut here = std::fs::read_dir(base.join(front)).ok()?.flatten().map(|e| e.file_name().to_string_lossy().into_owned());
        here.find(|f| crate::coding::command_files::fits(&one_spelling(f), &want))
    };
    if let Some((i, name)) = all.iter().enumerate().find_map(|(i, n)| Some((i, there(n)?))) {
        all.truncate(i + 1);
        all[i] = name;
    } else if rest.is_empty() {
        // Nobody knows the sign: what lies in such a folder, too.
        let below: Vec<String> = all.iter().filter(|n| n.contains('?')).map(|n| format!("{n}/**")).collect();
        all.extend(below);
    }
    all.iter().flat_map(|n| readings(&format!("{front}{n}{rest}"), project)).collect()
}

impl Check {
    /// The same check of what `f` makes of its paths, one for each of them.
    fn of_paths(&self, f: &dyn Fn(&str) -> Vec<String>) -> Vec<Check> {
        match self {
            Check::Edit(p) => f(p).into_iter().map(Check::Edit).collect(),
            Check::Delete(p) => f(p).into_iter().map(Check::Delete).collect(),
            Check::Rows(p) => f(p).into_iter().map(Check::Rows).collect(),
            Check::Create(p) => f(p).into_iter().map(Check::Create).collect(),
            Check::Read(p) => f(p).into_iter().map(Check::Read).collect(),
            Check::Move(p) => f(p).into_iter().map(Check::Move).collect(),
            Check::Into(p) => f(p).into_iter().map(Check::Into).collect(),
            Check::OutOf(p) => f(p).into_iter().map(Check::OutOf).collect(),
            Check::Open(p) => f(p).into_iter().map(Check::Open).collect(),
            Check::KeepOut(p) => f(p).into_iter().map(Check::KeepOut).collect(),
            Check::Install(p) => f(p).into_iter().map(Check::Install).collect(),
            Check::OnlyEdit(l) => vec![Check::OnlyEdit(l.iter().flat_map(|p| f(p)).collect())],
            Check::Ask(c) => c.of_paths(f).into_iter().map(|c| Check::Ask(Box::new(c))).collect(),
            _ => vec![self.clone()],
        }
    }

    /// The files it is about, when it is about files by their name (or programs, by
    /// theirs): whether it asks first, what is done to them, and which.
    pub(super) fn files(&self) -> Option<(bool, u8, &str)> {
        Some(match self {
            Check::Edit(p) => (false, 0, p),
            Check::Delete(p) => (false, 1, p),
            Check::Create(p) => (false, 2, p),
            Check::Read(p) => (false, 3, p),
            Check::KeepOut(p) if p != super::checks::SECRETS => (false, 4, p),
            Check::Move(p) => (false, 5, p),
            Check::Open(p) => (false, 6, p),
            Check::Install(p) => (false, 7, p),
            // (What is held of one and only told of the other is not said in one breath.)
            Check::Rows(p) => (false, if super::checks::of_an_office(p) { 11 } else { 8 }, p),
            Check::Into(p) => (false, 9, p),
            Check::OutOf(p) => (false, 10, p),
            Check::Ask(c) => c.files().map(|(_, k, p)| (true, k, p))?,
            _ => return None,
        })
    }

    /// The same said of several files at once.
    pub(super) fn describe_all(&self, paths: &[String], vi: bool) -> String {
        const NAMED: usize = 6;
        let more = paths.len().saturating_sub(NAMED);
        let named: Vec<Cow<str>> = paths[..paths.len() - more].iter().map(|p| shown(p)).collect();
        let mut d = self.of_paths(&|_| vec![named.join("`, `")]).swap_remove(0).describe(vi);
        if more > 0 {
            d.push_str(&if vi { format!(" và {more} loại khác") } else { format!(" and {more} more") });
        }
        d
    }

    /// Its paths hold a name nobody knows the end of.
    fn is_open(&self) -> bool {
        match self {
            Check::Edit(p) | Check::Delete(p) | Check::Rows(p) | Check::Create(p) | Check::Read(p) | Check::KeepOut(p) | Check::Move(p) | Check::Into(p) | Check::OutOf(p) | Check::Open(p) => p.contains(MARKS),
            Check::OnlyEdit(l) => l.iter().any(|p| p.contains(MARKS)),
            Check::Ask(c) => c.is_open(),
            _ => false,
        }
    }

    /// As it is told to people: with the likely names. `None`: as it stands.
    pub(super) fn as_told(&self) -> Option<Check> {
        self.is_open().then(|| self.of_paths(&|p| vec![shown(p).into_owned()]).swap_remove(0))
    }
}

/// `../shared/**` with the folder of the chat in front, `D:/web/../shared/**`: what is read
/// is known by its whole path, and `reach::spelled_out` takes the `..` out. (What changes
/// files asks [`super::reach::Target`], which knows the folder.)
fn beside(pattern: &str, project: &Path) -> String {
    let t = pattern.trim().replace('\\', "/");
    if !t.starts_with("../") {
        return pattern.to_string();
    }
    format!("{}/{t}", crate::workspaces::clean_win_path(&super::real_path(project)).replace('\\', "/").trim_end_matches('/'))
}

/// `items` with every name they may stand for.
pub(super) fn settle(items: Vec<Item>, project: Option<&Path>) -> Vec<Item> {
    let mut out = Vec::with_capacity(items.len());
    for mut it in items {
        if it.globs.iter().any(|g| g.contains(MARKS)) {
            it.globs = it.globs.iter().flat_map(|g| readings(g, project)).collect();
        }
        let reads = |c: &Check| matches!(c, Check::Read(_));
        if let Some(at) = project.filter(|_| reads(&it.check) || matches!(&it.check, Check::Ask(c) if reads(c))) {
            it.check = it.check.of_paths(&|p| vec![beside(p, at)]).swap_remove(0);
        }
        if !it.check.is_open() {
            out.push(it);
            continue;
        }
        out.extend(it.check.of_paths(&|p| readings(p, project)).into_iter().map(|check| Item { check, ..it.clone() }));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_name_is_all_it_may_be_until_the_disk_tells() {
        let dir = std::env::temp_dir().join(format!("puni-names-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("Báo giá")).unwrap();
        std::fs::create_dir_all(dir.join("Báo giá cũ")).unwrap();
        std::fs::write(dir.join("Báo giá.xlsx"), "x").unwrap();
        let p = folder(&["Báo", "giá", "cũ", "nhé"], 2);
        assert_eq!(shown(&p), "Báo giá");
        assert_eq!(readings(&p, None), ["Báo giá cũ nhé", "Báo giá cũ", "Báo giá", "Báo"]);
        // "Báo giá" is there as well, and is not the one that is named.
        assert_eq!(readings(&p, Some(&dir)), ["Báo giá cũ nhé", "Báo giá cũ"]);
        assert_eq!(readings(&folder(&["Hợp", "đồng"], 2), Some(&dir)), ["Hợp đồng", "Hợp"]);
        // In front of other parts of a path.
        let p = format!("{}/**/*.xlsx", folder(&["Hợp", "đồng", "nhé"], 2));
        assert_eq!(shown(&p), "Hợp đồng/**/*.xlsx");
        assert_eq!(readings(&p, None), ["Hợp đồng nhé/**/*.xlsx", "Hợp đồng/**/*.xlsx", "Hợp/**/*.xlsx"]);
        // A file: where its name begins.
        let p = file(&["bảng", "Báo", "giá.xlsx"], 1);
        assert_eq!(shown(&p), "Báo giá.xlsx");
        assert_eq!(readings(&p, None), ["bảng Báo giá.xlsx", "Báo giá.xlsx", "giá.xlsx"]);
        assert_eq!(readings(&p, Some(&dir)), ["bảng Báo giá.xlsx", "Báo giá.xlsx"]);
        // From a drive on.
        let drive = format!("{}\\{}", dir.display(), folder(&["Báo", "giá", "cũ", "nhé"], 3));
        assert_eq!(readings(&drive, None), ["Báo giá cũ nhé", "Báo giá cũ"].map(|n| format!("{}\\{n}", dir.display())));
        assert_eq!(shown("src/**"), "src/**");
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
