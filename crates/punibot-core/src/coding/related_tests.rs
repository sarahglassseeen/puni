//! The tests that belong to edited files, found by looking at paths and files
//! only: nothing is started to find them. What cannot be told cheaply
//! contributes nothing.
//!
//! The commands are built from names found in the project, so those are
//! checked or quoted: a file called `a;calc.py` must not become a command.

use regex::Regex;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use super::project::{git_root, quoted, ProjectKind};

/// Test files given to one command.
const MAX_FILES: usize = 12;

static RUST_TEST: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"#\[\s*(?:\w+::)*(?:test|rstest|test_case|quickcheck|wasm_bindgen_test)\b[^\]]*\]\s*(?:#\[[^\]]*\]\s*)*(?:pub\s+)?(?:async\s+)?fn\s+(\w+)").expect("pattern"));
static RUST_TEST_FILE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"#\[cfg\(test\)\]\s*(?:#\[[^\]]*\]\s*)*mod\s+\w+\s*;").expect("pattern"));

/// Commands (to run in `kind.root`) for the tests of `files`, quickest first.
pub fn commands(kind: &ProjectKind, files: &[PathBuf]) -> Vec<String> {
    let files: Vec<(&PathBuf, String)> = files.iter().filter(|f| f.is_file()).filter_map(|f| Some((f, relative(&kind.root, f)?))).collect();
    if files.is_empty() {
        return Vec::new();
    }
    match kind.lang {
        "rust" => rust(&kind.root, &files),
        "python" => python(&kind.root, &files),
        "go" => go(&kind.root, &files),
        "typescript" | "javascript" => node(&kind.root, &files),
        _ => Vec::new(),
    }
}

/// `file` below `root`, with forward slashes.
pub(super) fn relative(root: &Path, file: &Path) -> Option<String> {
    let clean = |p: &Path| PathBuf::from(crate::workspaces::clean_win_path(p));
    let (root, file) = (clean(root), clean(file));
    if !crate::workspaces::path_is_within(&root, &file) {
        return None;
    }
    let rest: PathBuf = file.components().skip(root.components().count()).collect();
    Some(rest.to_string_lossy().replace('\\', "/"))
}

fn stem(path: &str) -> &str {
    let name = path.rsplit('/').next().unwrap_or(path);
    name.rsplit_once('.').map_or(name, |(s, _)| s)
}

fn add(list: &mut Vec<String>, item: String) {
    if list.len() < MAX_FILES && !list.contains(&item) {
        list.push(item);
    }
}

fn plain_name(s: &str) -> bool {
    !s.is_empty() && s.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-'))
}

fn read(path: &Path) -> String {
    fs::read(path).map(|b| String::from_utf8_lossy(&b).into_owned()).unwrap_or_default()
}

// -------------------------------------------------------------------- Rust

/// `name` of the `[package]` in a Cargo.toml.
pub fn cargo_package(root: &Path) -> Option<String> {
    let mut inside = false;
    for line in read(&root.join("Cargo.toml")).lines().map(str::trim) {
        if line.starts_with('[') {
            inside = line.trim_end_matches(|c: char| c != ']') == "[package]";
        } else if let Some(v) = line.strip_prefix("name").filter(|_| inside).and_then(|r| r.trim_start().strip_prefix('=')) {
            let name = v.trim().trim_start_matches(['"', '\'']).split(['"', '\'']).next().unwrap_or("");
            return plain_name(name).then(|| name.to_string());
        }
    }
    None
}

fn rust(root: &Path, files: &[(&PathBuf, String)]) -> Vec<String> {
    let Some(package) = cargo_package(root) else { return Vec::new() };
    let (mut lib, mut bins, mut targets) = (Vec::new(), Vec::new(), Vec::new());
    let declares = |file: &str, module: &str| Regex::new(&format!(r"\bmod\s+{}\b", regex::escape(module))).is_ok_and(|re| re.is_match(&read(&root.join("src").join(file))));
    for (file, rel) in files.iter().filter(|(_, r)| r.ends_with(".rs")) {
        let parts: Vec<&str> = rel.split('/').collect();
        match parts[..] {
            // An integration test, or a file of one that has a folder.
            ["tests", one] => add(&mut targets, stem(one).to_string()),
            ["tests", folder, ..] if root.join("tests").join(folder).join("main.rs").is_file() => add(&mut targets, folder.to_string()),
            ["src", ref inner @ ..] if inner.first() != Some(&"bin") => {
                let name = stem(rel);
                let top = inner.len() == 1 && matches!(name, "lib" | "main");
                let mut module: Vec<&str> = inner[..inner.len() - 1].to_vec();
                if !top && name != "mod" {
                    module.push(name);
                }
                if !module.iter().all(|m| plain_name(m)) {
                    continue;
                }
                if let Some(last) = module.last().filter(|m| root.join("tests").join(format!("{m}.rs")).is_file()) {
                    add(&mut targets, last.to_string());
                }
                let text = read(file);
                let own: Vec<String> = RUST_TEST.captures_iter(&text).map(|c| c[1].to_string()).collect();
                if own.is_empty() && !RUST_TEST_FILE.is_match(&text) {
                    continue;
                }
                let in_lib = root.join("src/lib.rs").is_file() && if top { name == "lib" } else { declares("lib.rs", module[0]) || !declares("main.rs", module[0]) };
                let filters = if in_lib { &mut lib } else { &mut bins };
                if top {
                    // The crate's own tests have no module in front to ask for.
                    own.into_iter().for_each(|t| add(filters, t));
                } else {
                    add(filters, format!("{}::", module.join("::")));
                }
            }
            _ => {}
        }
    }
    targets.retain(|t| plain_name(t));
    let mut out = Vec::new();
    for (filters, which) in [(lib, "--lib"), (bins, "--bins")] {
        if !filters.is_empty() {
            out.push(format!("cargo test -q -p {package} {which} -- {}", filters.join(" ")));
        }
    }
    if !targets.is_empty() {
        out.push(format!("cargo test -q -p {package} --test {}", targets.join(" --test ")));
    }
    out
}

// ------------------------------------------------------------------ Python

/// The project's own Python when it has an environment, else the one on PATH.
/// With forward slashes: Git Bash takes a backslash for an escape and would
/// not find it, PowerShell reads both.
fn python_program(root: &Path) -> &'static str {
    [".venv/Scripts/python.exe", "venv/Scripts/python.exe", ".venv/bin/python", "venv/bin/python"].into_iter().find(|p| root.join(p).is_file()).unwrap_or("python")
}

fn is_python_test(stem: &str) -> bool {
    stem.starts_with("test_") || stem.ends_with("_test")
}

/// `test_<name>.py` or `<name>_test.py`: beside the file, in a tests folder
/// near it, or anywhere in the project's tests.
fn python_test_for(root: &Path, file: &Path, name: &str) -> Option<PathBuf> {
    let names = [format!("test_{name}.py"), format!("{name}_test.py")];
    let folder = file.parent()?;
    let near = [Some(folder), folder.parent().filter(|p| crate::workspaces::path_is_within(root, p))];
    for f in near.into_iter().flatten().chain([root]) {
        for sub in ["", "tests", "test"] {
            if let Some(hit) = names.iter().map(|n| f.join(sub).join(n)).find(|p| p.is_file()) {
                return Some(hit);
            }
        }
    }
    ["tests", "test"].iter().flat_map(|d| walkdir::WalkDir::new(root.join(d)).max_depth(6).into_iter().flatten().take(3_000)).find(|e| e.file_name().to_str().is_some_and(|n| names.iter().any(|x| x == n))).map(|e| e.into_path())
}

fn python(root: &Path, files: &[(&PathBuf, String)]) -> Vec<String> {
    let says = |file: &str, what: &str| read(&root.join(file)).contains(what);
    // Django's tests need its own runner unless pytest was set up for them.
    if root.join("manage.py").is_file() && !["pytest.ini", "pyproject.toml", "setup.cfg", "tox.ini", "conftest.py"].iter().any(|f| says(f, "DJANGO_SETTINGS_MODULE")) {
        return Vec::new();
    }
    let mut tests = Vec::new();
    for (file, rel) in files.iter().filter(|(_, r)| r.ends_with(".py")) {
        let name = stem(rel);
        let test = if is_python_test(name) {
            Some(file.to_path_buf())
        } else {
            // A package is tested under its folder's name.
            let name = if name == "__init__" { rel.rsplit('/').nth(1).unwrap_or("") } else { name };
            (!name.is_empty() && name != "conftest").then(|| python_test_for(root, file, name)).flatten()
        };
        if let Some(t) = test.as_deref().and_then(|t| relative(root, t)) {
            add(&mut tests, quoted(&t));
        }
    }
    if tests.is_empty() {
        return Vec::new();
    }
    vec![format!("{} -m pytest -q --tb=short -p no:cacheprovider {}", python_program(root), tests.join(" "))]
}

/// Tests of Python files that belong to no project PUNI knows (nothing but
/// `calc.py` and `test_calc.py` in a folder): where, and the command. A test
/// file that uses only `unittest` runs with that, which comes with Python.
pub fn loose(files: &[PathBuf], project: &Path) -> Vec<(PathBuf, String)> {
    let mut out: Vec<(PathBuf, Vec<String>, bool)> = Vec::new();
    for file in files.iter().filter(|f| f.is_file() && f.extension().is_some_and(|e| e.eq_ignore_ascii_case("py"))) {
        if super::project::kind_for_file(file).is_some() {
            continue;
        }
        let Some(parent) = file.parent() else { continue };
        let root = git_root(parent).unwrap_or_else(|| if crate::workspaces::path_is_within(project, file) { project.to_path_buf() } else { parent.to_path_buf() });
        let name = file.file_stem().and_then(|s| s.to_str()).unwrap_or("");
        let test = if is_python_test(name) { Some(file.clone()) } else { python_test_for(&root, file, name) };
        let Some((test, rel)) = test.and_then(|t| relative(&root, &t).map(|r| (t, r))) else { continue };
        let text = read(&test);
        let plain = text.contains("unittest") && !text.contains("pytest");
        match out.iter_mut().find(|(r, ..)| *r == root) {
            Some((_, tests, all_plain)) => {
                add(tests, quoted(&rel));
                *all_plain &= plain;
            }
            None => out.push((root, vec![quoted(&rel)], plain)),
        }
    }
    out.into_iter()
        .map(|(root, tests, plain)| {
            let (python, tests) = (python_program(&root), tests.join(" "));
            let command = if plain { format!("{python} -m unittest -q {tests}") } else { format!("{python} -m pytest -q --tb=short -p no:cacheprovider {tests}") };
            (root, command)
        })
        .collect()
}

// ---------------------------------------------------------------------- Go

fn go(root: &Path, files: &[(&PathBuf, String)]) -> Vec<String> {
    let mut packages = Vec::new();
    for (file, rel) in files.iter().filter(|(_, r)| r.ends_with(".go")) {
        let has_tests = file.parent().and_then(|d| fs::read_dir(d).ok()).is_some_and(|rd| rd.flatten().any(|e| e.file_name().to_string_lossy().ends_with("_test.go")));
        // A module of its own further down is not part of this one.
        let nested = file.ancestors().skip(1).take_while(|d| relative(root, d).is_some_and(|r| !r.is_empty())).any(|d| d.join("go.mod").is_file());
        if has_tests && !nested {
            let folder = rel.rsplit_once('/').map_or(String::new(), |(d, _)| d.to_string());
            let path = format!("./{folder}");
            add(&mut packages, if path.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.' | '/')) { path } else { quoted(&path) });
        }
    }
    if packages.is_empty() {
        return Vec::new();
    }
    vec![format!("go test {}", packages.join(" "))]
}

// ------------------------------------------------------------- JavaScript

/// The folder that holds an installed package: the project's, or one above it
/// in the same repository (workspaces install at their root).
fn installed(root: &Path, package: &str) -> bool {
    let stop = git_root(root).unwrap_or_else(|| root.to_path_buf());
    root.ancestors().take_while(|d| crate::workspaces::path_is_within(&stop, d)).any(|d| d.join("node_modules").join(package).join("package.json").is_file())
}

fn node(root: &Path, files: &[(&PathBuf, String)]) -> Vec<String> {
    let mut sources = Vec::new();
    for (_, rel) in files {
        let ext = rel.rsplit('.').next().unwrap_or("").to_lowercase();
        if matches!(ext.as_str(), "ts" | "tsx" | "js" | "jsx" | "mjs" | "cjs" | "mts" | "cts" | "vue" | "svelte") && !rel.ends_with(".d.ts") && !rel.contains("node_modules/") {
            add(&mut sources, quoted(rel));
        }
    }
    if sources.is_empty() {
        return Vec::new();
    }
    if installed(root, "vitest") {
        return vec![format!("npx --no-install vitest related --run --passWithNoTests {}", sources.join(" "))];
    }
    // Jest alone says little: `react-scripts test` brings it along but sets it
    // up itself. The project has to use it directly.
    let package: serde_json::Value = serde_json::from_str(read(&root.join("package.json")).trim_start_matches('\u{feff}')).unwrap_or_default();
    let in_script = package.get("scripts").and_then(|s| s.as_object()).is_some_and(|s| s.values().filter_map(|v| v.as_str()).any(|c| c.split_whitespace().any(|w| w == "jest")));
    let configured = in_script || ["js", "ts", "mjs", "cjs", "json"].iter().any(|e| root.join(format!("jest.config.{e}")).is_file());
    if configured && installed(root, "jest") {
        return vec![format!("npx --no-install jest --findRelatedTests --passWithNoTests {}", sources.join(" "))];
    }
    Vec::new()
}

/// What a failed run says when not the code but the environment is at fault:
/// the Python that ran the tests lacks a package that is not the project's own.
pub fn missing_package(root: &Path, output: &str) -> Option<String> {
    static IMPORT: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"ModuleNotFoundError: No module named '([A-Za-z_]\w*)").expect("pattern"));
    let own = |m: &str| ["", "src", "lib", "tests", "test"].iter().any(|d| root.join(d).join(m).is_dir() || root.join(d).join(format!("{m}.py")).is_file());
    IMPORT.captures_iter(output).map(|c| c[1].to_string()).find(|m| !own(m))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::coding::project::kind_for_file;

    struct Project(PathBuf);

    impl Project {
        fn new(files: &[(&str, &str)]) -> Self {
            let dir = std::env::temp_dir().join(format!("punibot related-{}", uuid::Uuid::new_v4().simple()));
            let p = Project(dir);
            fs::create_dir_all(p.0.join(".git")).unwrap();
            for (f, t) in files {
                p.put(f, t);
            }
            p
        }
        fn put(&self, f: &str, t: &str) {
            let path = self.0.join(f);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, t).unwrap();
        }
        /// The commands for edits to `files`, all of the first one's project.
        fn run(&self, files: &[&str]) -> Vec<String> {
            let paths: Vec<PathBuf> = files.iter().map(|f| self.0.join(f)).collect();
            commands(&kind_for_file(&paths[0]).unwrap(), &paths)
        }
    }

    impl Drop for Project {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    const TESTED: &str = "fn a() {}\n#[cfg(test)]\nmod tests {\n    #[test]\n    fn works() {}\n}\n";

    #[test]
    fn rust_modules_and_integration_tests() {
        let p = Project::new(&[
            ("Cargo.toml", "[workspace]\nmembers = [\"crates/*\"]\n"),
            ("crates/a/Cargo.toml", "# the crate\n[package] # name below\nversion = \"1.0.0\"\nname = \"my-crate\"\n[dependencies]\nname = \"other\"\n"),
            ("crates/a/src/lib.rs", "pub mod goals;\npub mod coding;\n"),
            ("crates/a/src/goals.rs", TESTED),
            ("crates/a/src/coding/mod.rs", TESTED),
            ("crates/a/src/coding/verify.rs", "#[tokio::test(flavor = \"multi_thread\")]\nasync fn x() {}"),
            ("crates/a/src/plain.rs", "fn test() {}"),
            ("crates/a/src/split.rs", "#[cfg(test)]\nmod tests;\n"),
            ("crates/a/tests/plain.rs", ""),
            ("crates/a/tests/flow/main.rs", "mod part;"),
            ("crates/a/tests/flow/part.rs", ""),
            ("crates/a/tests/common/mod.rs", ""),
        ]);
        assert_eq!(p.run(&["crates/a/src/goals.rs", "crates/a/src/coding/verify.rs", "crates/a/src/coding/mod.rs"]), ["cargo test -q -p my-crate --lib -- goals:: coding::verify:: coding::"]);
        assert_eq!(p.run(&["crates/a/src/plain.rs"]), ["cargo test -q -p my-crate --test plain"]);
        assert_eq!(p.run(&["crates/a/src/split.rs"]), ["cargo test -q -p my-crate --lib -- split::"]);
        assert_eq!(p.run(&["crates/a/tests/flow/part.rs", "crates/a/tests/plain.rs", "crates/a/tests/common/mod.rs"]), ["cargo test -q -p my-crate --test flow --test plain"]);
        assert_eq!(p.run(&["crates/a/src/lib.rs"]), Vec::<String>::new());
        assert_eq!(p.run(&["crates/a/src/gone.rs"]), Vec::<String>::new());
        // A program without a library: the names of its own tests.
        let p = Project::new(&[("Cargo.toml", "[package]\nname = 'tool'\n"), ("src/main.rs", TESTED), ("src/util.rs", TESTED)]);
        assert_eq!(p.run(&["src/main.rs", "src/util.rs"]), ["cargo test -q -p tool --bins -- works util::"]);
        // Both: the module belongs to the one that declares it.
        let p = Project::new(&[("Cargo.toml", "[package]\nname = \"tool\"\n"), ("src/lib.rs", "mod core;"), ("src/main.rs", "mod cli;"), ("src/cli.rs", TESTED), ("src/core.rs", TESTED)]);
        assert_eq!(p.run(&["src/cli.rs", "src/core.rs"]), ["cargo test -q -p tool --lib -- core::", "cargo test -q -p tool --bins -- cli::"]);
        // Nothing from a manifest reaches the shell unchecked.
        let p = Project::new(&[("Cargo.toml", "[package]\nname = \"x; calc\"\n"), ("src/lib.rs", TESTED)]);
        assert_eq!(p.run(&["src/lib.rs"]), Vec::<String>::new());
    }

    #[test]
    fn python_tests_by_name() {
        let p = Project::new(&[
            ("pyproject.toml", "[project]\nname = \"demo\"\n"),
            ("shop/__init__.py", ""),
            ("shop/cart.py", ""),
            ("shop/price.py", ""),
            ("shop/tax.py", ""),
            ("shop/price_test.py", ""),
            ("tests/unit/shop/test_cart.py", ""),
            ("tests/test_shop.py", ""),
            ("tests/conftest.py", ""),
        ]);
        let run = |t: &str| vec![format!("python -m pytest -q --tb=short -p no:cacheprovider {t}")];
        assert_eq!(p.run(&["shop/cart.py"]), run("'tests/unit/shop/test_cart.py'"));
        assert_eq!(p.run(&["shop/price.py", "shop/__init__.py", "tests/test_shop.py"]), run("'shop/price_test.py' 'tests/test_shop.py'"));
        assert_eq!(p.run(&["shop/tax.py", "tests/conftest.py"]), Vec::<String>::new());
        p.put(".venv/Scripts/python.exe", "");
        assert!(p.run(&["shop/price.py"])[0].starts_with(".venv/Scripts/python.exe -m pytest"));
        p.put("manage.py", "");
        assert_eq!(p.run(&["shop/price.py"]), Vec::<String>::new(), "Django's tests need its runner");
        p.put("pytest.ini", "[pytest]\nDJANGO_SETTINGS_MODULE = shop.settings\n");
        assert_eq!(p.run(&["shop/price.py"]).len(), 1);
        // A package the PC does not have is no fault of the code; a module of the project is.
        assert_eq!(missing_package(&p.0, "E   ModuleNotFoundError: No module named 'numpy.linalg'").as_deref(), Some("numpy"));
        assert_eq!(missing_package(&p.0, "E   ModuleNotFoundError: No module named 'shop.basket'"), None);
    }

    #[test]
    fn python_without_a_project() {
        let p = Project::new(&[("calc.py", ""), ("test_calc.py", "import calc\ndef test_a(): pass\n"), ("tools/money.py", ""), ("tests/test_money.py", "import unittest\n"), ("bare.py", "")]);
        let at = |f: &[&str]| loose(&f.iter().map(|f| p.0.join(f)).collect::<Vec<_>>(), &p.0);
        assert_eq!(at(&["calc.py", "test_calc.py"]), [(p.0.clone(), "python -m pytest -q --tb=short -p no:cacheprovider 'test_calc.py'".to_string())]);
        assert_eq!(at(&["tools/money.py"]), [(p.0.clone(), "python -m unittest -q 'tests/test_money.py'".to_string())]);
        assert!(at(&["bare.py"]).is_empty());
        // With a manifest it is an ordinary project.
        p.put("pyproject.toml", "");
        assert!(at(&["calc.py"]).is_empty());
    }

    #[test]
    fn go_packages_with_tests() {
        let p = Project::new(&[("go.mod", "module x\n"), ("main.go", ""), ("main_test.go", ""), ("util/util.go", ""), ("util/util_test.go", ""), ("bare/bare.go", ""), ("my pkg/a.go", ""), ("my pkg/a_test.go", "")]);
        assert_eq!(p.run(&["util/util.go", "main.go", "bare/bare.go", "util/util_test.go"]), ["go test ./util ./"]);
        assert_eq!(p.run(&["my pkg/a.go"]), ["go test './my pkg'"]);
        assert_eq!(p.run(&["bare/bare.go"]), Vec::<String>::new());
    }

    #[test]
    fn javascript_only_with_a_runner_of_its_own() {
        let p = Project::new(&[("package.json", r#"{"scripts":{"test":"react-scripts test"}}"#), ("node_modules/jest/package.json", "{}"), ("src/a.js", ""), ("src/it's.js", "")]);
        assert_eq!(p.run(&["src/a.js"]), Vec::<String>::new(), "create-react-app sets Jest up itself");
        p.put("package.json", r#"{"scripts":{"test":"CI=1 jest --silent"}}"#);
        assert_eq!(p.run(&["src/a.js", "src/it's.js"]), ["npx --no-install jest --findRelatedTests --passWithNoTests 'src/a.js' \"src/it's.js\""]);
        // Vitest installed at the root of a workspace.
        let p = Project::new(&[("package.json", "{}"), ("node_modules/vitest/package.json", "{}"), ("packages/web/package.json", "{}"), ("packages/web/src/App.vue", ""), ("packages/web/src/types.d.ts", "")]);
        assert_eq!(p.run(&["packages/web/src/App.vue", "packages/web/src/types.d.ts"]), ["npx --no-install vitest related --run --passWithNoTests 'src/App.vue'"]);
    }
}
