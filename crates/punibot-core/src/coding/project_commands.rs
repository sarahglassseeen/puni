//! What a project can run: whether it has what a command of the owner's rules
//! needs (a script in package.json, a Cargo.toml, the file it names), and how
//! its tests are started. Told by the files in it alone; nothing is started.
//!
//! A rule in the owner's own RULES.md holds in every chat, also in a folder of
//! price lists: `npm run lint` there would fail for ever.

use serde_json::Value;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use super::command_risk::{self, Run};
use super::project::{git_root, is_outer};
use super::{check_commands, code_search};
use crate::workspaces::path_is_within;

/// Folders of a project that are looked at, and entries of one folder.
const MOST_FOLDERS: usize = 400;
const MOST_ENTRIES: usize = 3_000;

/// Names in a folder, lower case.
fn names_in(dir: &Path) -> Vec<String> {
    std::fs::read_dir(dir).into_iter().flatten().flatten().take(MOST_ENTRIES).map(|e| e.file_name().to_string_lossy().to_lowercase()).collect()
}

fn read(path: &Path) -> String {
    std::fs::read(path).map(|b| String::from_utf8_lossy(&b).into_owned()).unwrap_or_default()
}

fn package(dir: &Path) -> Option<Value> {
    serde_json::from_str(read(&dir.join("package.json")).trim_start_matches('\u{feff}')).ok()
}

/// A package script that only says something: npm's "no test specified".
pub fn only_talks(script: &str) -> bool {
    script.split(['&', ';', '|', '\n']).map(str::trim).filter(|p| !p.is_empty()).all(|p| matches!(p.split_whitespace().next(), Some("echo" | "exit" | "true" | ":" | "printf")))
}

fn script_of<'a>(package: &'a Value, name: &str) -> Option<&'a str> {
    package.get("scripts")?.get(name)?.as_str().filter(|s| !only_talks(s))
}

/// The script a package manager is told to run: `run lint`, `test`, `lint`.
/// `None` when it does something else (`ci`, `install`, `audit`).
fn script_name(r: &Run) -> Option<String> {
    let words: Vec<&str> = r.args.iter().map(|a| a.text.as_str()).filter(|t| !t.starts_with('-')).collect();
    match words[..] {
        ["run" | "run-script", n, ..] => Some(n.to_string()),
        ["test" | "t" | "tst", ..] => Some("test".into()),
        ["install" | "i" | "ci" | "add" | "exec" | "x" | "dlx" | "audit" | "outdated" | "update" | "remove" | "list" | "ls" | "why" | "prune" | "dedupe", ..] | [] => None,
        [n, ..] if r.program != "npm" => Some(n.to_string()),
        _ => None,
    }
}

/// The script that runs a package's tests: `test`, else one with such a name.
fn test_script(package: &Value) -> Option<String> {
    if script_of(package, "test").is_some() {
        return Some("test".into());
    }
    package.get("scripts")?.as_object()?.keys().find(|k| check_commands::script(k) == Some(true) && script_of(package, k).is_some()).cloned()
}

/// Whether the text of a package.json has the script `command` runs ("" for
/// tests).
pub fn in_package(text: &str, command: &str) -> bool {
    let Ok(v) = serde_json::from_str::<Value>(text.trim_start_matches('\u{feff}')) else { return false };
    if command.is_empty() {
        return test_script(&v).is_some();
    }
    runs_of(command, Path::new("")).iter().filter(|r| matches!(r.program.as_str(), "npm" | "pnpm" | "yarn" | "bun")).filter_map(script_name).any(|n| script_of(&v, &n).is_some())
}

fn runs_of(command: &str, dir: &Path) -> Vec<Run> {
    let dialect = crate::tools::shell_pick::pick(command, None).map(|p| p.dialect()).unwrap_or(command_risk::Dialect::PowerShell);
    command_risk::runs(command, dialect, Some(dir))
}

/// The folder a command works in: where the line has gone, and `--prefix web`.
fn stands(r: &Run, dir: &Path) -> PathBuf {
    let base = r.cwd.clone().unwrap_or_else(|| dir.to_path_buf());
    let to = r.args.iter().enumerate().find_map(|(i, w)| match w.text.split_once('=') {
        Some(("--prefix" | "--dir" | "--cwd" | "--directory", v)) => Some(v.to_string()),
        None if matches!(w.text.as_str(), "--prefix" | "-C" | "--dir" | "--cwd" | "--directory") => r.args.get(i + 1).map(|v| v.text.clone()),
        _ => None,
    });
    to.map_or(base.clone(), |t| base.join(t))
}

/// A target of a Makefile, a recipe of a justfile.
fn has_target(text: &str, target: &str) -> bool {
    text.lines().any(|l| !l.starts_with(char::is_whitespace) && l.split_once(':').is_some_and(|(names, rest)| !rest.starts_with('=') && names.split_whitespace().next().map(|n| n.trim_start_matches('@')) == Some(target)))
}

fn first_of(dir: &Path, names: &[&str]) -> Option<PathBuf> {
    names.iter().map(|n| dir.join(n)).find(|p| p.is_file())
}

fn ends(names: &[String], exts: &[&str]) -> bool {
    names.iter().any(|n| exts.iter().any(|e| n.ends_with(e)))
}

const PYTHON_FILES: &[&str] = &["pyproject.toml", "setup.py", "setup.cfg", "requirements.txt", "pytest.ini", "tox.ini", "pipfile"];

fn is_python(dir: &Path, names: &[String]) -> bool {
    names.iter().any(|n| PYTHON_FILES.contains(&n.as_str())) || ends(names, &[".py"]) || ["src", "tests", "test"].iter().any(|d| ends(&names_in(&dir.join(d)), &[".py"]))
}

/// Whether the folder has what this command needs. `None`: nobody can tell
/// from here (a program PUNI does not know).
fn fits(r: &Run, dir: &Path) -> Option<bool> {
    let at = stands(r, dir);
    let any = |names: &[&str]| names.iter().any(|n| at.join(n).is_file());
    let args: Vec<&str> = r.args.iter().map(|a| a.text.as_str()).collect();
    let plain = args.iter().find(|a| !a.starts_with('-')).copied();
    // A file the command names, as the shell finds it.
    let there = |raw: &str| {
        let p = Path::new(raw);
        let full = if p.is_absolute() { p.to_path_buf() } else { at.join(p) };
        full.is_file() || full.extension().is_none() && ["ps1", "bat", "cmd", "sh"].iter().any(|e| full.with_extension(e).is_file())
    };
    let target = |file: Option<PathBuf>| file.is_some_and(|f| plain.is_none_or(|t| has_target(&read(&f), t)));
    Some(match r.program.as_str() {
        "npm" | "pnpm" | "yarn" | "bun" => package(&at).is_some_and(|v| match script_name(r) {
            Some(n) => script_of(&v, &n).is_some() || r.program != "npm" && at.join("node_modules/.bin").join(&n).exists(),
            None => true,
        }),
        "npx" | "pnpx" | "bunx" | "eslint" | "prettier" | "vitest" | "jest" | "biome" | "stylelint" | "playwright" | "cypress" => any(&["package.json"]),
        "tsc" | "vue-tsc" => any(&["tsconfig.json", "package.json"]),
        "deno" => any(&["deno.json", "deno.jsonc"]),
        "cargo" => any(&["Cargo.toml"]),
        "go" | "golangci-lint" | "staticcheck" => any(&["go.mod"]),
        "dotnet" | "msbuild" => ends(&names_in(&at), &[".sln", ".slnx", ".csproj", ".fsproj", ".vbproj"]),
        "mvn" | "mvnw" => any(&["pom.xml"]),
        "gradle" | "gradlew" => any(&["build.gradle", "build.gradle.kts", "settings.gradle", "settings.gradle.kts"]),
        "make" | "gmake" | "nmake" | "mingw32-make" => target(first_of(&at, &["Makefile", "makefile", "GNUmakefile"])),
        "just" => target(first_of(&at, &["justfile", "Justfile", ".justfile"])),
        "task" => any(&["Taskfile.yml", "Taskfile.yaml", "taskfile.yml"]),
        "composer" => any(&["composer.json"]),
        "bundle" | "rake" | "rspec" | "rubocop" => any(&["Gemfile", "Rakefile"]),
        "mix" => any(&["mix.exs"]),
        "flutter" | "dart" => any(&["pubspec.yaml"]),
        "swift" => any(&["Package.swift"]),
        "cmake" | "ctest" => any(&["CMakeLists.txt"]),
        "pytest" | "ruff" | "mypy" | "black" | "flake8" | "pylint" | "pyright" | "isort" | "bandit" | "tox" | "nox" | "uv" | "poetry" => is_python(&at, &names_in(&at)),
        "python" | "python3" | "py" => match args.iter().position(|a| *a == "-m") {
            Some(_) => is_python(&at, &names_in(&at)),
            None => args.contains(&"-c") || plain.is_some_and(there),
        },
        "node" | "tsx" | "ts-node" | "ruby" | "perl" | "php" => match plain {
            Some(f) => there(f),
            None => !args.contains(&"--test") || any(&["package.json"]) || !node_tests(&at).is_empty(),
        },
        "bash" | "sh" | "zsh" | "powershell" | "pwsh" => {
            let script = args.windows(2).find(|w| w[0].eq_ignore_ascii_case("-file") || w[0].eq_ignore_ascii_case("-f")).map(|w| w[1]).or(plain);
            args.iter().any(|a| matches!(a.to_ascii_lowercase().as_str(), "-c" | "-lc" | "-command")) || script.is_some_and(there)
        }
        // The project's own script: `./check.sh`, `.\build.ps1`.
        _ if r.head.text.contains(['/', '\\']) || [".sh", ".ps1", ".bat", ".cmd", ".py"].iter().any(|e| r.head.text.to_ascii_lowercase().ends_with(e)) => there(&r.head.text),
        _ => return None,
    })
}

/// Whether the project at `dir` has everything `command` runs. `None`: nobody
/// can tell from here.
pub fn has(dir: &Path, command: &str) -> Option<bool> {
    let runs = runs_of(command, dir);
    // (`cd web && npm run lint`)
    let work: Vec<&Run> = runs.iter().filter(|r| !matches!(r.program.as_str(), "set-location" | "cd" | "pushd" | "push-location")).collect();
    let known: Vec<Option<bool>> = work.iter().map(|r| fits(r, dir)).collect();
    if known.contains(&Some(false)) {
        return Some(false);
    }
    known.iter().any(Option::is_some).then_some(true)
}

/// Where a command of a rule belongs.
#[derive(Debug, Clone, PartialEq)]
pub enum Belongs {
    To(Vec<PathBuf>),
    /// The project has it, but no changed file lies there.
    Untouched,
    Nowhere,
}

/// The folders at or above a file that may be its project's: up to the
/// repository's root, else up to the chat's folder, else its own alone.
fn above(file: &Path, project: &Path) -> Vec<PathBuf> {
    let Some(parent) = file.parent() else { return Vec::new() };
    let stop = git_root(parent).unwrap_or_else(|| if path_is_within(project, parent) { project.to_path_buf() } else { parent.to_path_buf() });
    parent.ancestors().take_while(|d| path_is_within(&stop, d) && !is_outer(d)).map(Path::to_path_buf).collect()
}

/// The repository's root and the chat's folder: what runs there covers what
/// lies below.
fn usual(project: &Path) -> Vec<PathBuf> {
    let mut out: Vec<PathBuf> = git_root(project).into_iter().collect();
    if !out.iter().any(|d| path_is_within(project, d)) {
        out.push(project.to_path_buf());
    }
    out
}

/// Where `command` runs after `files` were changed: where the project has it,
/// at or above one of them. Without files (nobody knows which) anywhere in
/// the chat's project.
pub fn belongs(command: &str, files: &[PathBuf], project: &Path) -> Belongs {
    let mut there = false;
    for d in usual(project) {
        if has(&d, command) != Some(false) {
            if files.is_empty() || files.iter().any(|f| path_is_within(&d, f)) {
                return Belongs::To(vec![d]);
            }
            there = true;
        }
    }
    let mut out: Vec<PathBuf> = Vec::new();
    for f in files {
        if let Some(d) = above(f, project).into_iter().find(|d| has(d, command) == Some(true)) {
            if !out.contains(&d) && out.len() < 4 {
                out.push(d);
            }
        }
    }
    match (out.is_empty(), there) {
        (false, _) => Belongs::To(out),
        (true, true) => Belongs::Untouched,
        (true, false) => Belongs::Nowhere,
    }
}

/// The folders of a project, the root first; `false` when there are more than
/// are looked at.
fn folders(root: &Path) -> (Vec<PathBuf>, bool) {
    let until = Instant::now() + Duration::from_secs(2);
    let mut out = Vec::new();
    let walk = walkdir::WalkDir::new(root).max_depth(5).sort_by_file_name().into_iter().filter_entry(|e| e.file_type().is_dir() && (e.depth() == 0 || !code_search::skipped(e.path())));
    for e in walk.flatten() {
        if out.len() >= MOST_FOLDERS || Instant::now() > until {
            return (out, false);
        }
        out.push(e.into_path());
    }
    (out, true)
}

/// Whether the project at `root` has what `command` runs, there or in a
/// folder below. When that cannot be told, it counts as there.
pub fn has_below(root: &Path, command: &str) -> bool {
    let (list, whole) = folders(root);
    !whole || list.iter().any(|d| has(d, command) != Some(false))
}

/// The command that runs the tests of the project at `root`, there or in a
/// folder below. `Some("")` when it is too large to tell.
pub fn tests_below(root: &Path) -> Option<String> {
    let (list, whole) = folders(root);
    list.iter().find_map(|d| {
        let command = tests(d)?;
        let below = d.strip_prefix(root).ok().map(|r| r.to_string_lossy().replace('\\', "/")).filter(|r| !r.is_empty());
        Some(below.map_or(command.clone(), |b| format!("cd {b} && {command}")))
    })
    .or_else(|| (!whole).then(String::new))
}

/// Files of node's own test runner.
fn node_tests(dir: &Path) -> Vec<String> {
    let is_test = |n: &String| ["js", "mjs", "cjs", "ts", "mts"].iter().any(|e| n.ends_with(&format!(".test.{e}")) || n.ends_with(&format!(".spec.{e}")) || n.ends_with(&format!("-test.{e}")) || n.starts_with("test-") && n.ends_with(&format!(".{e}")));
    ["", "test", "tests", "__tests__", "src"].iter().flat_map(|d| names_in(&dir.join(d))).filter(is_test).collect()
}

/// `test_x.py`, `x_test.py`.
fn python_tests(names: &[String]) -> bool {
    names.iter().any(|n| n.strip_suffix(".py").is_some_and(|s| s.starts_with("test_") || s.ends_with("_test")))
}

/// How the tests of the project in this very folder are run; `None` when it
/// has none that PUNI can find.
pub fn tests(dir: &Path) -> Option<String> {
    let names = names_in(dir);
    let has = |n: &str| names.iter().any(|x| x == n);
    let installed = |p: &str| dir.ancestors().take(4).any(|d| d.join("node_modules").join(p).join("package.json").is_file());
    if let Some(v) = has("package.json").then(|| package(dir)).flatten() {
        let runner = if has("pnpm-lock.yaml") { "pnpm" } else if has("yarn.lock") { "yarn" } else if has("bun.lockb") || has("bun.lock") { "bun" } else { "npm" };
        if let Some(name) = test_script(&v) {
            return Some(if name == "test" && runner != "bun" { format!("{runner} test") } else { format!("{runner} run {name}") });
        }
        if !node_tests(dir).is_empty() {
            return Some(if installed("vitest") { "npx vitest run" } else if installed("jest") { "npx jest" } else if installed("mocha") { "npx mocha" } else { "node --test" }.into());
        }
    }
    if has("cargo.toml") {
        return Some("cargo test".into());
    }
    if has("go.mod") {
        return Some("go test ./...".into());
    }
    if has("deno.json") || has("deno.jsonc") {
        return Some("deno test".into());
    }
    if ends(&names, &[".sln", ".slnx", ".csproj", ".fsproj"]) {
        let projects = walkdir::WalkDir::new(dir).max_depth(3).into_iter().filter_entry(|e| e.depth() == 0 || !code_search::skipped(e.path())).flatten().take(2_000).filter(|e| e.path().extension().is_some_and(|x| x == "csproj" || x == "fsproj"));
        if projects.take(50).any(|e| read(e.path()).contains("Test.Sdk")) {
            return Some("dotnet test".into());
        }
    }
    let in_folder = ["tests", "test"].iter().any(|d| {
        let below = dir.join(d);
        python_tests(&names_in(&below)) || std::fs::read_dir(&below).into_iter().flatten().flatten().take(100).any(|e| e.path().is_dir() && python_tests(&names_in(&e.path())))
    });
    if has("manage.py") && (in_folder || std::fs::read_dir(dir).into_iter().flatten().flatten().take(200).any(|e| e.path().is_dir() && names_in(&e.path()).iter().any(|n| n == "tests.py" || n == "tests"))) {
        return Some("python manage.py test".into());
    }
    if has("pytest.ini") || in_folder || python_tests(&names) || has("pyproject.toml") && read(&dir.join("pyproject.toml")).contains("[tool.pytest") {
        return Some("python -m pytest -q".into());
    }
    if has("tox.ini") {
        return Some("tox".into());
    }
    if let Some(f) = first_of(dir, &["Makefile", "makefile", "GNUmakefile"]) {
        let text = read(&f);
        if let Some(t) = ["test", "tests", "check"].iter().find(|t| has_target(&text, t)) {
            return Some(format!("make {t}"));
        }
    }
    if first_of(dir, &["justfile", "Justfile", ".justfile"]).is_some_and(|f| has_target(&read(&f), "test")) {
        return Some("just test".into());
    }
    if first_of(dir, &["Taskfile.yml", "Taskfile.yaml", "taskfile.yml"]).is_some_and(|f| read(&f).lines().any(|l| l.trim() == "test:")) {
        return Some("task test".into());
    }
    if has("pom.xml") {
        return Some("mvn -q test".into());
    }
    if has("build.gradle") || has("build.gradle.kts") {
        return Some(if has("gradlew") || has("gradlew.bat") { "./gradlew test" } else { "gradle test" }.into());
    }
    if has("composer.json") && serde_json::from_str::<Value>(&read(&dir.join("composer.json"))).is_ok_and(|v| v.pointer("/scripts/test").is_some()) {
        return Some("composer test".into());
    }
    if has("phpunit.xml") || has("phpunit.xml.dist") {
        return Some("vendor/bin/phpunit".into());
    }
    if has("gemfile") && has("spec") {
        return Some("bundle exec rspec".into());
    }
    if has("pubspec.yaml") && has("test") {
        return Some(if read(&dir.join("pubspec.yaml")).contains("flutter:") { "flutter test" } else { "dart test" }.into());
    }
    if has("mix.exs") {
        return Some("mix test".into());
    }
    if has("package.swift") {
        return Some("swift test".into());
    }
    if has("cmakelists.txt") && read(&dir.join("CMakeLists.txt")).contains("enable_testing") {
        return Some("ctest --test-dir build".into());
    }
    // A script of the project's own.
    let own = [("test.sh", "bash test.sh"), ("run_tests.sh", "bash run_tests.sh"), ("run-tests.sh", "bash run-tests.sh"), ("test.ps1", "./test.ps1"), ("test.cmd", "./test.cmd"), ("test.bat", "./test.bat"), ("run_tests.py", "python run_tests.py"), ("runtests.py", "python runtests.py"), ("tests.py", "python tests.py"), ("test.py", "python test.py"), ("test.js", "node test.js")];
    if let Some((_, command)) = own.iter().find(|(n, _)| has(n)) {
        return Some((*command).into());
    }
    // Without a manifest: node's own runner needs none.
    (!node_tests(dir).is_empty()).then(|| "node --test".into())
}

/// Tests for changed programs that have none of their own: those of the
/// project around them. The folder and the command.
pub fn tests_around(files: &[PathBuf], project: &Path) -> Option<(PathBuf, String)> {
    let programs: Vec<&PathBuf> = files.iter().filter(|f| code_search::is_program(f)).collect();
    let near = programs.iter().flat_map(|f| above(f, project));
    let around = usual(project).into_iter().filter(|d| programs.iter().any(|f| path_is_within(d, f)));
    near.chain(around).find_map(|d| tests(&d).map(|c| (d, c)))
}

/// Whether some of the files are programs: only those are missed by tests
/// that are not there.
pub fn has_programs(files: &[PathBuf]) -> bool {
    files.iter().any(|f| code_search::is_program(f))
}

#[cfg(test)]
mod tests_of_this {
    use super::*;

    struct Project(PathBuf);

    impl Project {
        fn new(files: &[(&str, &str)]) -> Self {
            let p = Project(std::env::temp_dir().join(format!("puni-has-{}", uuid::Uuid::new_v4().simple())));
            std::fs::create_dir_all(&p.0).unwrap();
            files.iter().for_each(|(f, t)| p.put(f, t));
            p
        }
        fn put(&self, f: &str, t: &str) {
            let path = self.0.join(f);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, t).unwrap();
        }
        fn at(&self, f: &str) -> PathBuf {
            self.0.join(f)
        }
    }

    impl Drop for Project {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn a_command_belongs_where_the_project_has_it() {
        let p = Project::new(&[("bao-gia.md", "# Giá"), ("web/package.json", r#"{"scripts":{"lint":"eslint .","test":"echo \"Error: no test specified\" && exit 1"}}"#), ("web/src/a.ts", ""), ("tools/check.py", ""), ("Makefile", "CC := gcc\nall: a.o\ncheck:\n\ttrue\n")]);
        std::fs::create_dir_all(p.at(".git")).unwrap();
        let of = |c: &str, files: &[&str]| belongs(c, &files.iter().map(|f| p.at(f)).collect::<Vec<_>>(), &p.0);
        assert_eq!(of("npm run lint", &["bao-gia.md"]), Belongs::Nowhere, "a price list needs no lint");
        assert_eq!(of("npm run lint", &["bao-gia.md", "web/src/a.ts"]), Belongs::To(vec![p.at("web")]));
        assert_eq!(of("npm run build", &["web/src/a.ts"]), Belongs::Nowhere);
        assert_eq!(of("npm test", &["web/src/a.ts"]), Belongs::Nowhere, "npm's placeholder is no test");
        assert_eq!(of("cd web && npm run lint", &["bao-gia.md"]), Belongs::To(vec![p.0.clone()]), "the root has it, one folder down");
        assert_eq!(of("npm --prefix web run lint", &["bao-gia.md"]), Belongs::To(vec![p.0.clone()]));
        assert_eq!(of("python tools/check.py", &["bao-gia.md"]), Belongs::To(vec![p.0.clone()]));
        assert_eq!(of("python check.py", &["bao-gia.md"]), Belongs::Nowhere);
        assert_eq!(of("make check", &["bao-gia.md"]), Belongs::To(vec![p.0.clone()]));
        assert_eq!((of("make lint", &["bao-gia.md"]), of("cargo clippy", &["bao-gia.md"])), (Belongs::Nowhere, Belongs::Nowhere));
        // A program nobody here knows runs in the project, but never elsewhere.
        assert_eq!(of("my-check --all", &["bao-gia.md"]), Belongs::To(vec![p.0.clone()]));
        let elsewhere = std::env::temp_dir().join("puni-elsewhere.txt");
        assert_eq!(belongs("my-check --all", std::slice::from_ref(&elsewhere), &p.0), Belongs::Untouched);
        assert_eq!(belongs("make check", &[elsewhere], &p.0), Belongs::Untouched);
        assert_eq!(belongs("make check", &[], &p.0), Belongs::To(vec![p.0.clone()]), "nobody knows what was changed");
        assert!(has_below(&p.0, "npm run lint") && has_below(&p.0, "python check.py") && !has_below(&p.0, "npm run build"));
    }

    #[test]
    fn tests_are_found_or_not() {
        let t = |files: &[(&str, &str)]| tests_below(&Project::new(files).0);
        assert_eq!(t(&[("package.json", r#"{"scripts":{"test":"echo \"Error: no test specified\" && exit 1"}}"#), ("a.js", "")]), None);
        assert_eq!(t(&[("bao-gia.md", "")]), None);
        assert_eq!(t(&[("package.json", r#"{"scripts":{"test":"node --test"}}"#)]).as_deref(), Some("npm test"));
        assert_eq!(t(&[("package.json", r#"{"scripts":{"test":"exit 0","test:unit":"vitest run"}}"#), ("pnpm-lock.yaml", "")]).as_deref(), Some("pnpm run test:unit"));
        assert_eq!(t(&[("package.json", "{}"), ("t.test.js", "")]).as_deref(), Some("node --test"));
        assert_eq!(t(&[("calc.py", ""), ("test_calc.py", "")]).as_deref(), Some("python -m pytest -q"));
        assert_eq!(t(&[("api/Cargo.toml", "")]).as_deref(), Some("cd api && cargo test"));
        assert_eq!(t(&[("a.cs", ""), ("a.csproj", "<Project/>")]), None);
        assert_eq!(t(&[("Makefile", "test: build\n\tgo\n")]).as_deref(), Some("make test"));
        assert_eq!(t(&[("calc.py", "")]), None);
    }

    #[test]
    fn a_changed_program_gets_the_tests_around_it() {
        let p = Project::new(&[("package.json", r#"{"scripts":{"test":"node --test"}}"#), ("src/a.js", ""), ("docs/a.md", "")]);
        std::fs::create_dir_all(p.at(".git")).unwrap();
        assert_eq!(tests_around(&[p.at("docs/a.md"), p.at("src/a.js")], &p.0), Some((p.0.clone(), "npm test".into())));
        assert_eq!(tests_around(&[p.at("docs/a.md")], &p.0), None);
        assert!(in_package(r#"{"scripts":{"lint":"eslint ."}}"#, "npm run lint") && !in_package(r#"{"scripts":{"lint":"eslint ."}}"#, "") && in_package(r#"{"scripts":{"test":"jest"}}"#, ""));
    }
}
