//! `.gitignore` for the search tools: build output, logs and data a project
//! ignores only cost time and tokens. Covers the usual syntax (comments, `!`,
//! anchored and any-depth patterns, trailing `/`, `*`, `?`, `**`, `[…]`), with
//! plain names and `*.ext` compared without a regex.

use regex::Regex;
use std::fs;
use std::path::{Path, PathBuf};

enum Pattern {
    /// A name at any depth ("node_modules", ".env").
    Name(String),
    /// "*.log"
    Suffix(String),
    Path(Regex),
}

struct Rule {
    pattern: Pattern,
    negated: bool,
    dirs_only: bool,
}

struct File {
    /// Folder the rules are relative to.
    base: PathBuf,
    rules: Vec<Rule>,
}

/// The ignore files that apply while walking one tree.
#[derive(Default)]
pub struct Ignore {
    files: Vec<File>,
}

fn parse(text: &str) -> Vec<Rule> {
    let mut out = Vec::new();
    for line in text.trim_start_matches('\u{feff}').lines() {
        let mut l = line.trim_end();
        if l.is_empty() || l.starts_with('#') {
            continue;
        }
        let negated = l.starts_with('!');
        if negated {
            l = &l[1..];
        }
        let dirs_only = l.ends_with('/');
        let body = l.trim_end_matches('/');
        if body.is_empty() {
            continue;
        }
        let special = |s: &str| s.contains(['*', '?', '[', '\\']);
        let pattern = if !body.contains('/') && !special(body) {
            Pattern::Name(body.to_lowercase())
        } else if !body.contains('/') && body.starts_with('*') && !special(&body[1..]) {
            Pattern::Suffix(body[1..].to_lowercase())
        } else {
            // A slash anywhere but at the end anchors the pattern to the file's
            // folder. The "_" in front stands for that folder in both texts.
            let rooted = body.trim_start_matches('/').replace('\\', "");
            let glob = if body.contains('/') { format!("_/{rooted}") } else { format!("_/**/{rooted}") };
            match super::files::glob_regex(&glob) {
                Some(r) => Pattern::Path(r),
                None => continue,
            }
        };
        out.push(Rule { pattern, negated, dirs_only });
    }
    out
}

impl Ignore {
    /// The ignore files from the repository root down to `root` (none outside a repository).
    pub fn for_walk(root: &Path) -> Self {
        let mut me = Self::default();
        let Some(repo) = crate::coding::project::git_root(root) else { return me };
        let mut dirs: Vec<&Path> = root.ancestors().take_while(|d| d.starts_with(&repo)).collect();
        dirs.reverse();
        me.add(&repo.join(".git").join("info"), &repo, "exclude");
        for d in dirs {
            me.enter(d);
        }
        // The folder asked for is itself ignored: the model wants to look there.
        if root != repo && root.ancestors().take_while(|d| d.starts_with(&repo) && *d != repo).any(|d| me.ignored(d, true)) {
            me.files.clear();
        }
        me
    }

    fn add(&mut self, dir: &Path, base: &Path, name: &str) {
        if let Ok(text) = fs::read_to_string(dir.join(name)) {
            let rules = parse(&text);
            if !rules.is_empty() {
                self.files.push(File { base: base.to_path_buf(), rules });
            }
        }
    }

    /// Reads the folder's own ignore files (call on the way down).
    pub fn enter(&mut self, dir: &Path) {
        self.add(dir, dir, ".gitignore");
        self.add(dir, dir, ".ignore");
    }

    /// Whether a path below the walk's root is ignored (its parents are asked
    /// on the way down, so only the path itself counts here).
    pub fn ignored(&self, path: &Path, is_dir: bool) -> bool {
        if self.files.is_empty() {
            return false;
        }
        let name = path.file_name().map(|n| n.to_string_lossy().to_lowercase()).unwrap_or_default();
        let mut verdict = false;
        for f in &self.files {
            let Ok(rel) = path.strip_prefix(&f.base) else { continue };
            let mut rel_text: Option<String> = None;
            for r in &f.rules {
                // Only a rule that would change the verdict matters.
                if r.negated != verdict || (r.dirs_only && !is_dir) {
                    continue;
                }
                let hit = match &r.pattern {
                    Pattern::Name(n) => *n == name,
                    Pattern::Suffix(s) => name.ends_with(s.as_str()),
                    Pattern::Path(re) => re.is_match(rel_text.get_or_insert_with(|| format!("_/{}", rel.to_string_lossy().replace('\\', "/")))),
                };
                if hit {
                    verdict = !r.negated;
                }
            }
        }
        verdict
    }
}

/// Whether the project's ignore files name this file, or a folder it lies in.
pub fn is_ignored(file: &Path) -> bool {
    let Some(repo) = crate::coding::project::git_root(file) else { return false };
    let mut me = Ignore::default();
    me.add(&repo.join(".git").join("info"), &repo, "exclude");
    let mut dirs: Vec<&Path> = file.ancestors().skip(1).take_while(|d| d.starts_with(&repo)).collect();
    dirs.reverse();
    for d in dirs {
        if d != repo && me.ignored(d, true) {
            return true;
        }
        me.enter(d);
    }
    me.ignored(file, false)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn follows_the_usual_rules() {
        let root = std::env::temp_dir().join(format!("punibot-ignore-{}", uuid::Uuid::new_v4().simple()));
        fs::create_dir_all(root.join(".git/info")).unwrap();
        fs::create_dir_all(root.join("app/logs")).unwrap();
        fs::write(root.join(".gitignore"), "# build\n/out\n*.log\n!keep.log\ndata/\nsrc/gen/**/*.ts\nfoo?.txt\n").unwrap();
        fs::write(root.join("app/.gitignore"), "secret.env\n").unwrap();
        let mut ig = Ignore::for_walk(&root);
        ig.enter(&root.join("app"));
        let is = |p: &str, dir: bool| ig.ignored(&root.join(p), dir);
        assert!(is("out", true) && !is("app/out", true), "anchored");
        assert!(is("a.log", false) && is("app/logs/b.LOG", false) && !is("keep.log", false));
        assert!(is("app/data", true) && !is("data", false), "folders only");
        assert!(is("src/gen/x/y.ts", false) && !is("src/gen/x/y.js", false));
        assert!(is("foo1.txt", false) && !is("foo12.txt", false));
        assert!(is("app/secret.env", false) && !is("secret.env", false));
        // Asked for by name: nothing in there is hidden.
        fs::create_dir_all(root.join("out/deep")).unwrap();
        assert!(!Ignore::for_walk(&root.join("out")).ignored(&root.join("out/deep/a.log"), false));
        let _ = fs::remove_dir_all(&root);
    }
}
