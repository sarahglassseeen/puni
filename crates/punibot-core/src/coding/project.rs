//! What kind of project the agent works in: its root, its instruction files
//! (AGENTS.md, CLAUDE.md, GEMINI.md and friends, so a repo set up for another
//! coding CLI works here as is) and the command that checks it compiles.

use std::fs;
use std::path::{Path, PathBuf};

use crate::rules::Closed;

/// Instruction files read from every directory between the repository root and
/// the working directory, in this order. Several CLIs keep the same text under
/// different names; identical copies are shown once.
pub const INSTRUCTION_FILES: &[&str] = &[
    "AGENTS.md",
    "AGENTS.override.md",
    "CLAUDE.md",
    ".claude/CLAUDE.md",
    "CLAUDE.local.md",
    "GEMINI.md",
    "QWEN.md",
    ".github/copilot-instructions.md",
    ".cursorrules",
    ".windsurfrules",
    "CONVENTIONS.md",
];

/// Characters kept from one instruction file, and from all of them together.
const PER_FILE_CHARS: usize = 12_000;
const TOTAL_CHARS: usize = 24_000;

/// The repository root: the nearest directory at or above `start` holding `.git`
/// (a folder, or a file in a worktree).
pub fn git_root(start: &Path) -> Option<PathBuf> {
    let mut dir = Some(start);
    while let Some(d) = dir {
        // A repository in the home folder itself (dotfiles) is not a project.
        if d.join(".git").exists() && !is_outer(d) {
            return Some(d.to_path_buf());
        }
        dir = d.parent();
    }
    None
}

/// The directories whose instruction files apply to `project`: from the
/// repository root down to `project` itself (just `project` outside a repo).
pub(crate) fn instruction_dirs(project: &Path) -> Vec<PathBuf> {
    let Some(root) = git_root(project) else {
        return vec![project.to_path_buf()];
    };
    let mut dirs = Vec::new();
    let mut cur = Some(project);
    while let Some(d) = cur {
        dirs.push(d.to_path_buf());
        if d == root {
            break;
        }
        cur = d.parent();
    }
    dirs.reverse();
    dirs
}

pub struct InstructionFile {
    /// Path shown to the model, relative to the repository root when there is one.
    pub label: String,
    pub path: PathBuf,
    pub text: String,
}

/// `text` of an instruction file as the owner's rules let it be told.
pub(super) fn told(closed: Option<&Closed>, file: &Path, text: String, project: &Path) -> Option<String> {
    match closed {
        Some(c) => c.told(file, text, project),
        None => Some(text),
    }
}

fn clip(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_string();
    }
    let cut: String = text.chars().take(max).collect();
    format!("{cut}\n\n[... truncated; read the file for the rest]")
}

/// Instruction files that apply to `project`, outermost first. `skip` drops a
/// file (used for punibot's own template copies). `closed`: files the owner's
/// rules keep closed are not told, nor what stands in them.
pub fn instruction_files(project: &Path, closed: Option<&Closed>, skip: impl Fn(&str, &str) -> bool) -> Vec<InstructionFile> {
    let root = git_root(project).unwrap_or_else(|| project.to_path_buf());
    let mut out: Vec<InstructionFile> = Vec::new();
    let mut seen: Vec<String> = Vec::new();
    let mut total = 0usize;
    for dir in instruction_dirs(project) {
        for name in INSTRUCTION_FILES {
            let path = dir.join(name);
            let Ok(raw) = fs::read_to_string(&path) else { continue };
            let text = raw.trim_start_matches('\u{feff}').trim().to_string();
            if text.is_empty() || skip(name, &text) {
                continue;
            }
            let Some(text) = told(closed, &path, text, project) else { continue };
            let key = text.split_whitespace().collect::<Vec<_>>().join(" ");
            if seen.contains(&key) {
                continue;
            }
            // A file that only points at another one ("@AGENTS.md", "See AGENTS.md")
            // adds nothing when that one is loaded too.
            if text.len() < 120 && out.iter().any(|f| text.contains(f.path.file_name().and_then(|n| n.to_str()).unwrap_or("\u{0}"))) {
                continue;
            }
            seen.push(key);
            if total >= TOTAL_CHARS {
                break;
            }
            let text = clip(&text, PER_FILE_CHARS.min(TOTAL_CHARS - total));
            total += text.chars().count();
            let label = path.strip_prefix(&root).map(|p| p.display().to_string()).unwrap_or_else(|_| path.display().to_string()).replace('\\', "/");
            out.push(InstructionFile { label, path, text });
        }
    }
    out
}

/// A path as one word of a command that PowerShell and Bash read the same way.
/// PowerShell takes typographic quotes for plain ones.
pub fn quoted(path: &str) -> String {
    let single = |c: char| matches!(c, '\'' | '‘' | '’' | '‚' | '‛');
    // Only PowerShell knows a doubled apostrophe as one: Bash looked for `OBrien`.
    // Between double quotes both leave it alone. (`\\server` would lose one there.)
    if path.contains(single) && !path.contains(['$', '`', '"', '“', '”', '„']) {
        return format!("\"{}\"", path.replace('\\', "/"));
    }
    // One that has both is written for PowerShell; in Bash it names no file.
    let mut out = String::from("'");
    for c in path.chars() {
        if single(c) {
            out.push(c);
        }
        out.push(c);
    }
    out.push('\'');
    out
}

/// A build system the verify gate knows how to check.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProjectKind {
    /// "rust", "typescript", "javascript", "go", "python", "dotnet", "deno".
    pub lang: &'static str,
    /// Human name, e.g. "Rust (Cargo)".
    pub label: &'static str,
    /// Directory the check runs in.
    pub root: PathBuf,
    /// The check command, or `None` when there is nothing quick to run.
    pub check: Option<String>,
    /// File extensions whose edits make the check worth running.
    pub exts: &'static [&'static str],
}

fn read_json(path: &Path) -> Option<serde_json::Value> {
    let raw = fs::read_to_string(path).ok()?;
    serde_json::from_str(raw.trim_start_matches('\u{feff}')).ok()
}

fn has_file_with_ext(dir: &Path, ext: &str) -> bool {
    fs::read_dir(dir)
        .map(|rd| rd.flatten().any(|e| e.path().extension().and_then(|x| x.to_str()).is_some_and(|x| x.eq_ignore_ascii_case(ext))))
        .unwrap_or(false)
}

/// The build systems found at `dir` (one directory, no walking).
fn kinds_at(dir: &Path) -> Vec<ProjectKind> {
    let mut out = Vec::new();
    if dir.join("Cargo.toml").is_file() {
        out.push(ProjectKind {
            lang: "rust",
            label: "Rust (Cargo)",
            root: dir.to_path_buf(),
            // The full messages, not `--message-format short`: they show the
            // code, and name the file a broken function was defined in.
            check: Some("cargo check --all-targets --quiet".into()),
            exts: &["rs", "toml"],
        });
    }
    if dir.join("deno.json").is_file() || dir.join("deno.jsonc").is_file() {
        out.push(ProjectKind { lang: "deno", label: "Deno", root: dir.to_path_buf(), check: Some("deno check .".into()), exts: &["ts", "tsx", "js", "jsx"] });
    } else if dir.join("package.json").is_file() {
        let pkg = read_json(&dir.join("package.json")).unwrap_or_default();
        let script = |name: &str| pkg.pointer(&format!("/scripts/{name}")).and_then(|v| v.as_str()).is_some();
        let runner = if dir.join("pnpm-lock.yaml").is_file() {
            "pnpm"
        } else if dir.join("yarn.lock").is_file() {
            "yarn"
        } else if dir.join("bun.lockb").is_file() || dir.join("bun.lock").is_file() {
            "bun"
        } else {
            "npm"
        };
        let ts = dir.join("tsconfig.json").is_file();
        let check = if script("typecheck") {
            Some(format!("{runner} run typecheck"))
        } else if script("type-check") {
            Some(format!("{runner} run type-check"))
        } else if ts && dir.join("node_modules").join("typescript").is_dir() {
            Some("npx --no-install tsc --noEmit -p .".into())
        } else {
            None
        };
        out.push(ProjectKind {
            lang: if ts { "typescript" } else { "javascript" },
            label: if ts { "TypeScript (Node)" } else { "JavaScript (Node)" },
            root: dir.to_path_buf(),
            check,
            exts: &["ts", "tsx", "js", "jsx", "mjs", "cjs", "vue", "svelte"],
        });
    }
    if dir.join("go.mod").is_file() {
        out.push(ProjectKind { lang: "go", label: "Go", root: dir.to_path_buf(), check: Some("go build ./...".into()), exts: &["go"] });
    }
    if dir.join("pyproject.toml").is_file() || dir.join("setup.py").is_file() || dir.join("requirements.txt").is_file() {
        // Only a syntax check: type checkers are slow and often not set up.
        out.push(ProjectKind { lang: "python", label: "Python", root: dir.to_path_buf(), check: Some("python -m compileall -q {files}".into()), exts: &["py"] });
    }
    if has_file_with_ext(dir, "sln") || has_file_with_ext(dir, "csproj") || has_file_with_ext(dir, "fsproj") {
        out.push(ProjectKind {
            lang: "dotnet",
            label: ".NET",
            root: dir.to_path_buf(),
            check: Some("dotnet build --nologo -v q -clp:ErrorsOnly".into()),
            exts: &["cs", "fs", "csproj", "fsproj", "razor"],
        });
    }
    out
}

/// Folders never taken as a project: the home folder and drive roots (a stray
/// package.json there is not a project).
pub(crate) fn is_outer(dir: &Path) -> bool {
    dir.parent().is_none() || dirs::home_dir().is_some_and(|h| h == dir)
}

/// The folders to search for a build file, from `start` upwards: up to the
/// repository root inside a repository, else `start` alone.
fn search_dirs(start: &Path) -> Vec<&Path> {
    let stop = git_root(start);
    let mut out = Vec::new();
    let mut dir = Some(start);
    while let Some(d) = dir {
        if is_outer(d) {
            break;
        }
        out.push(d);
        if stop.is_none() || stop.as_deref() == Some(d) {
            break;
        }
        dir = d.parent();
    }
    out
}

/// Build systems for `project`: the nearest directory at or above it that has
/// one, stopping at the repository root.
pub fn detect(project: &Path) -> Vec<ProjectKind> {
    for d in search_dirs(project) {
        let found = kinds_at(d);
        if !found.is_empty() {
            return found;
        }
    }
    Vec::new()
}

/// The build system that owns an edited file: the nearest one at or above the
/// file, not above the repository root (outside a repository, only the
/// file's own folder counts).
pub fn kind_for_file(file: &Path) -> Option<ProjectKind> {
    let ext = file.extension().and_then(|e| e.to_str())?.to_ascii_lowercase();
    let parent = file.parent()?;
    search_dirs(parent).into_iter().find_map(|d| kinds_at(d).into_iter().find(|k| k.exts.contains(&ext.as_str())))
}

/// The current branch of the repository at `root`, read from `.git/HEAD`.
pub fn git_branch(root: &Path) -> Option<String> {
    let git = root.join(".git");
    let head_path = if git.is_file() {
        // A worktree: ".git" is "gitdir: <path>".
        let raw = fs::read_to_string(&git).ok()?;
        PathBuf::from(raw.trim().strip_prefix("gitdir:")?.trim()).join("HEAD")
    } else {
        git.join("HEAD")
    };
    let head = fs::read_to_string(head_path).ok()?;
    let head = head.trim();
    Some(match head.strip_prefix("ref: refs/heads/") {
        Some(b) => b.to_string(),
        None => format!("detached at {}", head.chars().take(10).collect::<String>()),
    })
}

/// Entries of a folder a look around it reads at most.
const LOOK: usize = 500;

/// Folders right below `dir`, by name; none for the home folder and drives,
/// which hold everything.
fn child_dirs(dir: &Path) -> Vec<PathBuf> {
    if is_outer(dir) {
        return Vec::new();
    }
    let mut out: Vec<PathBuf> = fs::read_dir(dir).into_iter().flatten().flatten().take(LOOK).filter(|e| e.file_type().is_ok_and(|t| t.is_dir())).map(|e| e.path()).collect();
    out.sort();
    out
}

/// The repositories right below a folder that is in none itself: a folder of
/// projects, or a project with notes beside it.
pub fn child_repos(dir: &Path) -> Vec<PathBuf> {
    if git_root(dir).is_some() {
        return Vec::new();
    }
    child_dirs(dir).into_iter().filter(|d| d.join(".git").exists()).collect()
}

/// Whether work in this folder is likely work on code: it is a project
/// ([`project_note`]), one lies right below it, somebody left instructions for
/// coding agents, or there are programs in it. An empty folder is not (yet).
pub fn looks_like_code(dir: &Path) -> bool {
    if project_note(dir).is_some() {
        return true;
    }
    if is_outer(dir) {
        return false;
    }
    // PUNI's own folder has an AGENTS.md as well; SOUL.md lies beside it there.
    let own = dir.join("SOUL.md").is_file();
    if INSTRUCTION_FILES.iter().any(|f| !(own && *f == "AGENTS.md") && dir.join(f).is_file()) {
        return true;
    }
    let programs = |d: &Path, most: usize| fs::read_dir(d).into_iter().flatten().flatten().take(most).any(|e| super::code_search::is_program(&e.path()) && e.path().is_file());
    if programs(dir, LOOK) {
        return true;
    }
    let below = child_dirs(dir);
    below.iter().filter(|d| !super::code_search::skipped(d)).take(50).any(|d| !kinds_at(d).is_empty() || programs(d, 50))
}

/// A short "## Project" note for the system prompt: repository root, branch,
/// build system and its check command, and repositories right below the folder.
pub fn project_note(project: &Path) -> Option<String> {
    let root = git_root(project);
    let kinds = detect(project);
    let below = child_repos(project);
    if root.is_none() && kinds.is_empty() && below.is_empty() {
        return None;
    }
    let mut lines = vec!["# Project".to_string()];
    if let Some(r) = &root {
        // Without the branch: the prompt would change with it, and with the
        // prompt what the provider has cached of the whole chat.
        lines.push(format!("- Git repository: `{}`", r.display()));
    }
    for r in below.iter().take(8) {
        let kind = kinds_at(r).first().map(|k| format!(", {}", k.label)).unwrap_or_default();
        lines.push(format!("- Git repository in a subfolder: `{}`{kind}", r.file_name().unwrap_or_default().to_string_lossy()));
    }
    if below.len() > 8 {
        lines.push(format!("- … and {} more repositories below this folder", below.len() - 8));
    }
    for k in &kinds {
        match &k.check {
            Some(c) => lines.push(format!("- {} at `{}`; quick check: `{}`", k.label, k.root.display(), c.replace(" {files}", " <files>"))),
            None => lines.push(format!("- {} at `{}`", k.label, k.root.display())),
        }
    }
    Some(lines.join("\n"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("punibot-project-{name}-{}", uuid::Uuid::new_v4().simple()));
        fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn instructions_from_root_down_and_deduped() {
        let root = tmp("instr");
        fs::create_dir_all(root.join(".git")).unwrap();
        fs::create_dir_all(root.join("app/src")).unwrap();
        fs::write(root.join("AGENTS.md"), "Use tabs.").unwrap();
        fs::write(root.join("CLAUDE.md"), "@AGENTS.md").unwrap();
        fs::write(root.join("app/GEMINI.md"), "Use tabs.").unwrap();
        fs::write(root.join("app/CLAUDE.md"), "App: run npm test.").unwrap();
        let files = instruction_files(&root.join("app/src"), None, |_, _| false);
        let labels: Vec<_> = files.iter().map(|f| f.label.as_str()).collect();
        assert_eq!(labels, ["AGENTS.md", "app/CLAUDE.md"]);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn detects_build_systems() {
        let root = tmp("kinds");
        fs::create_dir_all(root.join(".git")).unwrap();
        fs::create_dir_all(root.join("crates/a/src")).unwrap();
        fs::write(root.join("Cargo.toml"), "[workspace]").unwrap();
        fs::write(root.join("crates/a/Cargo.toml"), "[package]").unwrap();
        fs::create_dir_all(root.join("web")).unwrap();
        fs::write(root.join("web/package.json"), r#"{"scripts":{"typecheck":"tsc"}}"#).unwrap();
        fs::write(root.join("web/tsconfig.json"), "{}").unwrap();
        fs::write(root.join("web/pnpm-lock.yaml"), "").unwrap();

        let k = kind_for_file(&root.join("crates/a/src/lib.rs")).unwrap();
        assert_eq!((k.lang, k.root.clone()), ("rust", root.join("crates/a")));
        let k = kind_for_file(&root.join("web/src/x.tsx")).unwrap();
        assert_eq!(k.check.as_deref(), Some("pnpm run typecheck"));
        assert!(kind_for_file(&root.join("README.md")).is_none());
        assert_eq!(detect(&root.join("crates/a/src"))[0].root, root.join("crates/a"));
        fs::write(root.join(".git/HEAD"), "ref: refs/heads/main\n").unwrap();
        assert!(!project_note(&root).unwrap().contains("main"), "the branch would change the prompt");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn folders_that_are_no_repository_may_still_be_code() {
        let root = tmp("code");
        let put = |p: &str| {
            fs::create_dir_all(root.join(p).parent().unwrap()).unwrap();
            fs::write(root.join(p), "x").unwrap();
        };
        for (folder, file, code) in [
            ("a", "app/.git/HEAD", true),
            ("b", "web/package.json", true),
            ("c", "script.py", true),
            ("d", "tools/run.ps1", true),
            ("e", "CLAUDE.md", true),
            ("f", "index.html", true),
            ("g", "photos/a.jpg", false),
            ("h", "notes.md", false),
            ("i", "data.json", false),
            ("j", "node_modules/x.js", false),
            ("k", "a/b/deep.py", false),
        ] {
            put(&format!("{folder}/{file}"));
            assert_eq!(looks_like_code(&root.join(folder)), code, "{file}");
        }
        fs::create_dir_all(root.join("empty")).unwrap();
        assert!(!looks_like_code(&root.join("empty")) && !looks_like_code(&root.join("not there")));
        assert!(!looks_like_code(&dirs::home_dir().unwrap()) && !looks_like_code(root.ancestors().last().unwrap()));
        // PUNI's own folder: its AGENTS.md is no sign of a project.
        put("own/AGENTS.md");
        put("own/SOUL.md");
        assert!(!looks_like_code(&root.join("own")));
        // The repositories of a folder of projects are named.
        fs::write(root.join("a/app/.git/HEAD"), "ref: refs/heads/main\n").unwrap();
        fs::write(root.join("a/app/Cargo.toml"), "[package]").unwrap();
        let note = project_note(&root.join("a")).unwrap();
        assert!(note.contains("in a subfolder: `app`, Rust (Cargo)"), "{note}");
        assert!(child_repos(&root.join("a/app")).is_empty() && project_note(&root.join("c")).is_none());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn a_path_cannot_end_its_quotes() {
        assert_eq!(quoted(r"C:\Dự án\a b.py"), r"'C:\Dự án\a b.py'");
        assert_eq!(quoted("it's ’; calc ‘.py"), "\"it's ’; calc ‘.py\"");
        assert_eq!(quoted(r"C:\Users\O'Brien\Dự án\a.py"), "\"C:/Users/O'Brien/Dự án/a.py\"");
        assert_eq!(quoted("$(calc) `calc`.py"), "'$(calc) `calc`.py'");
        assert_eq!(quoted("it's $(calc)”.py"), "'it''s $(calc)”.py'");
    }
}
