//! Which shell commands check the code: builds, type checks and test runs, also
//! behind wrappers (`npx`, `uv run`, `python -m`, `make`) and package scripts.
//! When the agent ran one itself after its last edit and it passed, the verify
//! gate has nothing left to do for the part it covered.
//!
//! Only a command whose exit code is the check's own counts: after
//! `cargo test; git status` or `npm test || true` nobody knows how it went.

use regex::Regex;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use super::launchers::{self, Place};

/// A check inside a command line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Check {
    /// The build systems it covers (`project::ProjectKind::lang`); empty: all.
    pub langs: &'static [&'static str],
    /// It ran tests, not only a build.
    pub tests: bool,
    /// The Cargo packages it was limited to (`-p`); empty: no limit.
    pub packages: Vec<String>,
    /// Where it ran, relative to the command's own folder (`cd web && npm test`).
    pub dir: PathBuf,
}

const RUST: &[&str] = &["rust"];
const NODE: &[&str] = &["typescript", "javascript"];
const DENO: &[&str] = &["deno"];
const GO: &[&str] = &["go"];
const PYTHON: &[&str] = &["python"];
const DOTNET: &[&str] = &["dotnet"];
/// A language the gate has no check for: it says nothing about the others.
const OTHER: &[&str] = &["other"];
const ALL: &[&str] = &[];

/// Whether a shell command is one of the usual build/check/test commands, so
/// running it successfully counts as verifying the edits.
pub fn is_check_command(cmd: &str) -> bool {
    !checks_in(cmd).is_empty()
}

/// The checks of a command line that all passed when it ended with exit code 0.
pub fn checks_in(cmd: &str) -> Vec<Check> {
    let parts = chain(&crate::tools::shell_pick::joined(cmd));
    let mut out = Vec::new();
    let mut dir = PathBuf::new();
    for (i, (words, _)) in parts.iter().enumerate() {
        match folder_change(words) {
            Some(Some(d)) => {
                dir.push(d);
                continue;
            }
            // Somewhere that only the shell knows: what follows ran there.
            Some(None) => return out,
            None => {}
        }
        // What comes after may only run because it passed, or read its output.
        if parts[i..].iter().all(|(_, op)| matches!(*op, "&&" | "|" | "")) {
            out.extend(check(words).into_iter().map(|c| Check { dir: dir.join(&c.dir), ..c }));
        }
    }
    out
}

/// Whether one command, taken apart into its words, runs tests. Wider than
/// [`check`], which the gate relies on: `python test.py` may be anything, but who
/// ran it may speak of a test.
pub(crate) fn runs_tests(words: &[String]) -> bool {
    static BY_NAME: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)^(?:(?:\S*[/\\])?py(?:thon[\d.]*)?(?:\.exe)? (?:-\S+ )*(?:\S*[/\\])?(?:test_\w*|\w*_tests?|tests?)\.py|make check|zig build test)(?: |$)").expect("regex"));
    check(words).iter().any(|c| c.tests) || BY_NAME.is_match(&words.join(" "))
}

/// For a line in which tests stand plainly: whether all of them have passed when
/// it ends with 0, whether its failing may be that of something behind them, and
/// whether it runs tests more than once.
pub(crate) fn tests_in(cmd: &str) -> Option<(bool, bool, bool)> {
    let parts = chain(&crate::tools::shell_pick::joined(cmd));
    let from: Vec<usize> = (0..parts.len()).filter(|i| runs_tests(&parts[*i].0)).collect();
    let only = |i: usize, ops: &[&str]| parts[i..].iter().all(|(_, op)| ops.contains(op));
    (!from.is_empty()).then(|| (from.iter().all(|i| only(*i, &["&&", "|", ""])), from.iter().any(|i| !only(*i, &["|", ""])), from.len() > 1))
}

/// Whether a line whose tests passed may have failed of a build or a check behind
/// them. `| tail -5` only reads, and of `cargo test && git push` nobody asks that.
pub(crate) fn fails_behind_tests(cmd: &str) -> bool {
    let parts = chain(&crate::tools::shell_pick::joined(cmd));
    let from = parts.iter().position(|(w, _)| runs_tests(w)).map_or(parts.len(), |i| i + 1);
    let builds = |w: &[String]| folder_change(w).is_none() && !matches!(program(&w[0]).as_str(), "git" | "echo");
    (from..parts.len()).any(|i| parts[i - 1].1 != "|" && builds(&parts[i].0))
}

/// The commands of a line, each with the operator behind it. Blocks and
/// parentheses stay in one piece.
fn chain(cmd: &str) -> Vec<(Vec<String>, &'static str)> {
    let chars: Vec<char> = cmd.chars().collect();
    let mut out: Vec<(Vec<String>, &'static str)> = Vec::new();
    let mut words: Vec<String> = Vec::new();
    let mut word = String::new();
    let (mut open, mut quote, mut depth) = (false, None::<char>, 0u32);
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        let next = chars.get(i + 1).copied();
        if let Some(q) = quote {
            if c == q {
                quote = None;
            } else {
                word.push(c);
            }
            i += 1;
            continue;
        }
        let op = match c {
            _ if depth > 0 => "",
            '&' if next == Some('&') => "&&",
            '|' if next == Some('|') => "||",
            '|' => "|",
            // "2>&1" and "&>" are redirects.
            '&' if next == Some('>') || (i > 0 && chars[i - 1] == '>') => "",
            // "& program" calls it.
            '&' if !open && words.is_empty() => "",
            '&' => "&",
            ';' | '\n' => ";",
            _ => "",
        };
        if !op.is_empty() {
            if open {
                words.push(std::mem::take(&mut word));
                open = false;
            }
            if !words.is_empty() {
                out.push((std::mem::take(&mut words), op));
            }
            i += op.len();
            continue;
        }
        match c {
            '\'' | '"' => {
                quote = Some(c);
                open = true;
            }
            '(' | '{' => {
                depth += 1;
                word.push(c);
                open = true;
            }
            ')' | '}' => {
                depth = depth.saturating_sub(1);
                word.push(c);
                open = true;
            }
            c if c.is_whitespace() => {
                if open {
                    words.push(std::mem::take(&mut word));
                    open = false;
                }
            }
            c => {
                word.push(c);
                open = true;
            }
        }
        i += 1;
    }
    if open {
        words.push(word);
    }
    if !words.is_empty() {
        out.push((words, ""));
    }
    // "npm test;" ends with the test.
    if let Some((_, op)) = out.last_mut() {
        if *op == ";" {
            *op = "";
        }
    }
    out
}

/// A program's name without folder and extension.
fn program(word: &str) -> String {
    let name = word.rsplit(['/', '\\']).next().unwrap_or("").to_lowercase();
    [".exe", ".cmd", ".bat", ".ps1", ".sh"].iter().find_map(|e| name.strip_suffix(e)).unwrap_or(&name).to_string()
}

/// `cd x`: the folder, or `Some(None)` when it cannot be told.
fn folder_change(words: &[String]) -> Option<Option<PathBuf>> {
    if !matches!(program(words.first()?).as_str(), "cd" | "chdir" | "set-location" | "sl" | "pushd" | "push-location") {
        return None;
    }
    let to = words[1..].iter().rfind(|w| !w.starts_with('-') && !w.eq_ignore_ascii_case("/d"));
    Some(to.filter(|t| !t.contains(['$', '%', '~', '*', '(', '{']) && *t != "-").map(|t| {
        // Git Bash writes C:\x as /c/x.
        let b = t.as_bytes();
        if b.len() > 1 && b[0] == b'/' && b[1].is_ascii_alphabetic() && (b.len() == 2 || b[2] == b'/') {
            PathBuf::from(format!("{}:{}", b[1] as char, if b.len() == 2 { "/" } else { &t[2..] }))
        } else {
            PathBuf::from(t)
        }
    }))
}

fn found(langs: &'static [&'static str], tests: bool) -> Vec<Check> {
    vec![Check { langs, tests, packages: Vec::new(), dir: PathBuf::new() }]
}

/// What a script or a target called `name` does: `Some(true)` runs tests,
/// `Some(false)` builds or checks, `None` something else.
pub(crate) fn script(name: &str) -> Option<bool> {
    let name = name.to_lowercase();
    let parts: Vec<&str> = name.split([':', '-', '_', '.', '/', '\\']).filter(|p| !p.is_empty()).collect();
    let any = |list: &[&str]| parts.iter().any(|p| list.contains(p));
    if any(&["watch", "dev", "serve", "start", "clean", "fix", "update", "format", "fmt", "lint", "deploy", "install", "publish", "release", "generate", "gen", "data"]) {
        return None;
    }
    if parts.iter().any(|p| ["test", "spec", "e2e", "unit", "vitest", "jest", "pytest", "integration"].iter().any(|t| p.starts_with(t))) {
        return Some(true);
    }
    any(&["check", "checks", "typecheck", "types", "tsc", "build", "compile", "verify", "validate", "ci", "all"]).then_some(false)
}

/// Words that are not flags, nor the values of the given flags.
fn plain<'a>(args: &'a [String], with_value: &[&str]) -> Vec<&'a str> {
    let mut out = Vec::new();
    let mut skip = false;
    for a in args {
        if std::mem::take(&mut skip) {
            continue;
        }
        if a == "--" {
            break;
        }
        if a.starts_with('-') {
            skip = with_value.contains(&a.as_str());
        } else {
            out.push(a.as_str());
        }
    }
    out
}

/// The value of one of the flags, as `--flag x` or `--flag=x`.
fn values(args: &[String], flags: &[&str]) -> Vec<String> {
    let mut out = Vec::new();
    for (i, a) in args.iter().enumerate() {
        if flags.contains(&a.as_str()) {
            out.extend(args.get(i + 1).cloned());
        } else if let Some((f, v)) = a.split_once('=') {
            if flags.contains(&f) {
                out.push(v.to_string());
            }
        }
    }
    out
}

/// Whether one command, taken apart into its words, is a check.
pub(crate) fn is_check(words: &[String]) -> bool {
    !check(words).is_empty()
}

/// The checks one command (no chain) runs; several only behind `sh -c "…"`.
fn check(words: &[String]) -> Vec<Check> {
    check_behind(words, 0)
}

/// `launchers`: so many stood in front of it.
fn check_behind(words: &[String], launchers: usize) -> Vec<Check> {
    let at = words.iter().position(|w| w != "&" && !launchers::is_assignment(w)).unwrap_or(words.len());
    let words = &words[at..];
    let Some(first) = words.first() else { return Vec::new() };
    let args = &words[1..];
    let has = |list: &[&str]| args.iter().any(|a| list.contains(&a.as_str()));
    if has(&["--version", "--help", "-h", "-V", "--init", "--dry-run", "--list", "--collect-only", "--watch", "--watchAll"]) {
        return Vec::new();
    }
    // `npx x`, `uv run x`, `timeout 60 x`: what it starts, when the launcher
    // ends with its exit code and the files are those of this PC.
    let texts: Vec<&str> = words.iter().map(String::as_str).collect();
    if let Some(s) = launchers::start(&texts).filter(|s| !s.or_script) {
        if !s.waits || s.place == Place::Away || launchers > 12 {
            return Vec::new();
        }
        let dir = s.dir.map(PathBuf::from).unwrap_or_default();
        let rest = &words[s.at..];
        let found = if !s.texts.is_empty() {
            s.texts.iter().flat_map(|t| checks_in(t)).collect()
        } else if s.sure {
            check_behind(rest, launchers + 1)
        } else {
            // Behind an option nobody knows: the first word that is a check.
            let own = |i: &usize| launchers::start(&texts[s.at + i..]).is_none();
            (0..rest.len().min(12)).filter(own).map(|i| check(&rest[i..])).find(|c| !c.is_empty()).unwrap_or_default()
        };
        return found.into_iter().map(|c| Check { dir: dir.join(&c.dir), ..c }).collect();
    }
    let name = program(first);
    let one = |langs, tests| found(langs, tests);
    let none = Vec::new();
    let sub = plain(args, &[]).first().copied().unwrap_or("").to_lowercase();
    match name.as_str() {
        "cargo" => {
            let rest: Vec<String> = args.iter().filter(|a| !a.starts_with('+')).cloned().collect();
            let sub = plain(&rest, &["--manifest-path", "--config", "-C", "-Z", "--color"]).first().copied().unwrap_or("").to_string();
            let tests = match sub.as_str() {
                "check" | "c" | "build" | "b" | "clippy" | "hack" => rest.iter().any(|a| a == "test"),
                "test" | "t" | "nextest" | "llvm-cov" | "tarpaulin" | "miri" => !has(&["--no-run"]),
                _ => return none,
            };
            let dir = values(&rest, &["--manifest-path"]).first().and_then(|m| Path::new(m).parent().map(Path::to_path_buf)).unwrap_or_default();
            vec![Check { langs: RUST, tests, packages: values(&rest, &["-p", "--package"]), dir }]
        }
        "wasm-pack" | "trunk" if matches!(sub.as_str(), "build" | "test") => one(RUST, sub == "test"),
        "tsc" | "vue-tsc" | "tsgo" | "svelte-check" | "webpack" | "rollup" | "esbuild" | "tsup" => one(NODE, false),
        "vitest" | "jest" | "mocha" | "ava" | "jasmine" | "karma" | "uvu" => one(NODE, true),
        "next" | "vite" | "nuxt" | "nuxi" | "astro" | "ng" | "react-scripts" | "parcel" | "playwright" | "cypress" => match sub.as_str() {
            "build" | "check" | "typecheck" => one(NODE, false),
            "test" => one(NODE, true),
            "run" if name == "cypress" => one(NODE, true),
            _ => none,
        },
        "turbo" | "nx" | "lerna" | "moon" => plain(args, &[]).iter().find_map(|w| script(w)).map_or(none, |t| one(NODE, t)),
        "node" => {
            if has(&["--test"]) {
                one(NODE, true)
            } else if has(&["--check", "-c"]) {
                one(NODE, false)
            } else {
                // node node_modules/vitest/vitest.mjs run
                let file = plain(args, &["-r", "--require", "--import", "--loader"]).first().copied().unwrap_or("").replace('\\', "/");
                let tool = ["typescript/bin/tsc", "vitest/vitest", "jest/bin/jest", "mocha/bin"].iter().position(|t| file.contains(&format!("node_modules/{t}")));
                tool.map_or(none, |t| one(NODE, t > 0))
            }
        }
        "npm" | "pnpm" | "yarn" | "bun" => package_manager(&name, args),
        "deno" => match sub.as_str() {
            "check" | "compile" => one(DENO, false),
            "test" => one(DENO, true),
            "task" => plain(args, &[]).get(1).and_then(|w| script(w)).map_or(none, |t| one(DENO, t)),
            _ => none,
        },
        "go" if matches!(sub.as_str(), "build" | "vet" | "test") => one(GO, sub == "test"),
        "gotestsum" => one(GO, true),
        "golangci-lint" | "staticcheck" => one(GO, false),
        "dotnet" if matches!(sub.as_str(), "build" | "publish" | "pack" | "msbuild" | "test") => one(DOTNET, sub == "test"),
        "msbuild" => one(DOTNET, false),
        "pytest" | "py.test" | "tox" | "nox" | "nose2" | "unittest" => one(PYTHON, true),
        "mypy" | "pyright" | "basedpyright" | "pytype" | "pylint" | "flake8" | "pyflakes" | "compileall" | "py_compile" => one(PYTHON, false),
        "ruff" | "ty" | "pyre" if sub == "check" => one(PYTHON, false),
        "python" | "python3" | "py" | "pypy" | "coverage" => {
            let words = plain(args, &["-X", "-W", "-c"]);
            match (words.first().map(|w| program(w)).as_deref(), words.get(1)) {
                (Some("manage.py" | "setup.py"), Some(&"test")) => one(PYTHON, true),
                (Some("manage.py" | "setup.py"), Some(&("check" | "build"))) => one(PYTHON, false),
                (Some("runtests.py" | "run_tests.py"), _) => one(PYTHON, true),
                _ => none,
            }
        }
        "hatch" | "rye" if sub == "test" => one(PYTHON, true),
        "mvn" | "mvnw" => {
            let builds = plain(args, &["-f", "-pl", "-P"]).iter().any(|g| matches!(*g, "compile" | "test-compile" | "test" | "package" | "verify" | "install"));
            let tests = !args.iter().any(|a| a.starts_with("-DskipTests"));
            if builds { one(OTHER, tests) } else { none }
        }
        "gradle" | "gradlew" => {
            // ":app:testDebugUnitTest", "compileJava"
            let tasks = plain(args, &["-p", "-b", "-x"]);
            let tasks = tasks.iter().map(|t| t.rsplit(':').next().unwrap_or(t));
            let builds = |t: &str| script(t).or((t.starts_with("compile") || t.starts_with("assemble") || t == "classes").then_some(false));
            tasks.filter_map(builds).max().map_or(none, |t| one(OTHER, t))
        }
        "make" | "gmake" | "mingw32-make" | "nmake" | "ninja" | "just" | "task" | "rake" | "invoke" | "inv" | "mage" => {
            let targets: Vec<&str> = plain(args, &["-C", "-f", "-j", "--file", "--directory", "--justfile", "-d"]).into_iter().filter(|t| !t.contains('=')).collect();
            let dir = values(args, &["-C", "--directory", "-d"]).first().map(PathBuf::from).unwrap_or_default();
            // Without a target make and ninja build everything; the others list their tasks.
            let kind = if targets.is_empty() { matches!(name.as_str(), "make" | "gmake" | "mingw32-make" | "nmake" | "ninja").then_some(false) } else { targets.iter().filter_map(|t| script(t)).max() };
            kind.map_or(none, |tests| vec![Check { langs: ALL, tests, packages: Vec::new(), dir }])
        }
        "bazel" | "bazelisk" | "buck2" if matches!(sub.as_str(), "build" | "test") => one(ALL, sub == "test"),
        "cmake" if has(&["--build"]) => one(OTHER, false),
        "ctest" | "phpunit" | "pest" | "rspec" => one(OTHER, true),
        "phpstan" | "psalm" => one(OTHER, false),
        "php" if has(&["-l"]) => one(OTHER, false),
        "composer" => plain(args, &["-d"]).iter().find_map(|w| script(w)).map_or(none, |t| one(OTHER, t)),
        "swift" | "zig" | "dart" | "flutter" | "mix" | "sbt" | "stack" | "cabal" | "lein" | "gleam" | "dune" | "meson" if matches!(sub.as_str(), "build" | "test" | "check" | "analyze" | "compile") => one(OTHER, sub == "test"),
        "bash" | "sh" | "zsh" | "cmd" | "powershell" | "pwsh" => {
            let inner = args.iter().position(|a| matches!(a.to_lowercase().as_str(), "-c" | "-lc" | "-ic" | "/c" | "-command"));
            match inner {
                Some(i) => checks_in(&args[i + 1..].join(" ")),
                None => plain(args, &["-ExecutionPolicy", "-ep", "-Version"]).first().and_then(|f| script(&program(f))).map_or(none, |t| one(ALL, t)),
            }
        }
        // The project's own script: .\build.ps1, ./scripts/test.sh
        _ if first.contains(['/', '\\']) && program(first) != first.rsplit(['/', '\\']).next().unwrap_or("").to_lowercase() && !first.to_lowercase().ends_with(".exe") => script(&name).map_or(none, |t| one(ALL, t)),
        _ => none,
    }
}

/// `npm run test:unit`, `pnpm --filter web test`, `yarn tsc`, `bun test`.
fn package_manager(name: &str, args: &[String]) -> Vec<Check> {
    const VALUE: &[&str] = &["--prefix", "--filter", "-F", "-C", "--dir", "-w", "--workspace", "--cwd", "--loglevel"];
    let dir = values(args, &["--prefix", "-C", "--dir", "--cwd"]).first().map(PathBuf::from).unwrap_or_default();
    let words = plain(args, if name == "pnpm" { &["--prefix", "--filter", "-F", "-C", "--dir", "--loglevel"] } else { VALUE });
    let mut words = &words[..];
    if words.first() == Some(&"workspace") {
        words = words.get(2..).unwrap_or(&[]);
    }
    let Some(first) = words.first() else { return Vec::new() };
    let tests = match *first {
        "run" | "run-script" => words.get(1).and_then(|s| script(s)),
        "test" | "t" | "tst" => Some(true),
        "exec" | "x" | "dlx" => {
            let i = args.iter().position(|a| a.as_str() == *first).unwrap_or(0);
            let rest: Vec<String> = args[i + 1..].iter().skip_while(|a| *a == "--").cloned().collect();
            return check(&rest).into_iter().map(|c| Check { dir: dir.join(&c.dir), ..c }).collect();
        }
        // npm has no shorthand for its other scripts; elsewhere "ci" and "install" fetch packages.
        "ci" | "install" | "i" | "add" | "remove" | "up" | "update" | "create" | "init" => None,
        _ if name == "npm" => None,
        "workspaces" => words.iter().position(|w| *w == "run").and_then(|i| words.get(i + 1)).and_then(|s| script(s)),
        other => {
            let direct = check(&args[args.iter().position(|a| a == other).unwrap_or(0)..]);
            if !direct.is_empty() {
                return direct.into_iter().map(|c| Check { dir: dir.join(&c.dir), ..c }).collect();
            }
            script(other)
        }
    };
    tests.map(|tests| vec![Check { langs: NODE, tests, packages: Vec::new(), dir }]).unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_commands_people_use() {
        for c in [
            "cargo check", "cargo +nightly test -p a", "cargo clippy --all-targets -- -D warnings", "cargo nextest run", "cargo build --release", "cargo test 2>&1 | Select-Object -Last 30", "cargo test &> out.txt",
            "npx tsc --noEmit", "npx --no-install tsc -p .", "yarn tsc", "pnpm exec vue-tsc --noEmit", "npm test", "npm t", "npm run test:unit", "npm run typecheck", "npm run type-check", "npm run build", "npm --prefix web run build", "npm run test -- --run",
            "pnpm --filter web test", "pnpm -r test", "yarn workspace api test", "bun test", "bun run check", "bunx vitest run", "npx vitest run src/a.test.ts", "npx jest --ci", "npx playwright test", "npx next build", "vite build", "npx turbo run test", "node --test",
            "node node_modules/vitest/vitest.mjs run", "deno check .", "deno test", "go build ./...", "go vet ./...", "go test ./util", "golangci-lint run", "dotnet build", "dotnet test --nologo", "pytest -q", "python -m pytest tests/test_a.py", "py -3 -m pytest",
            "uv run pytest", "uv run --with pytest pytest -q", "uv run python -m pytest", "poetry run pytest", "pipenv run mypy .", "uvx mypy src", "hatch test", "tox", "python -m unittest", "python -m compileall -q src", "python -m py_compile a.py", "mypy .", "pyright", "ruff check .",
            "coverage run -m pytest", "python manage.py test shop", r".venv\Scripts\python.exe -m pytest", r"& 'C:\My Py\python.exe' -m pytest", "just test", "make check", "make", "make -j8 all", "make -C lib test", "task build", r".\gradlew test", r".\gradlew.bat :app:compileDebugKotlin", "./gradlew build -x lint",
            "mvn -q test", "./mvnw verify", "cmake --build build", "ctest", "composer test", "vendor/bin/phpunit", "php -l index.php", "bundle exec rspec", "flutter analyze", "swift build", "bash -lc 'cd web && npm test'", "cmd /c npm test", "powershell -Command \"cargo check\"",
            r".\build.ps1 -Release", "./scripts/test.sh", "bash scripts/ci.sh", "cd web; npm test", "cd web && npm ci && npm run build", "RUST_BACKTRACE=1 cargo test", "$env:CI='1'; cargo test", "cross-env CI=1 jest", "cargo test;",
            "timeout 60 cargo test", "timeout -k 5 60s npm test", "env CI=1 npm test", "nice -n 10 cargo check", "time cargo test", "npx dotenv -e .env -- npm test", "xvfb-run -a npx playwright test", "poetry run python -m pytest", "command cargo test", "uv run -m pytest", "corepack pnpm test",
        ] {
            assert!(is_check_command(c), "{c}");
        }
        for c in [
            "git status", "cargo run", "cargo fmt --check", "cargo add serde", "cargo --version", "cargo test -- --list", "cargo help test", "npm install", "npm ci", "npm run dev", "npm start", "npm run test:watch", "npm run lint", "npm run clean", "npx prettier --write .", "npx create-vite app", "yarn add jest", "npm init",
            "tsc --init", "tsc --watch", "npx vitest --watch", "python app.py", "python test.py", "pip install pytest", "uv pip install mypy", "uv sync", "uv add --dev pytest", "make clean", "make install", "just", "just --list", "go run .", "go mod tidy", "go get example.com/test", "dotnet run", "dotnet restore", "echo cargo test", "grep -rn 'cargo test' .", "cat build.sh",
            "Get-Content test.ps1", "docker compose run app pytest", "docker exec web npm test", "ssh h cargo test", "kubectl exec p -- pytest", "watch -n 5 cargo test", "trap 'cargo test' EXIT", "tmux new -d 'cargo test'", "command -v pytest", "gradle tasks", "mvn dependency:tree", "ls tests", "", "\"", "cargo",
        ] {
            assert!(!is_check_command(c), "{c}");
        }
    }

    #[test]
    fn only_the_checks_own_exit_code_counts() {
        for c in ["cargo test; git status", "cargo test || true", "npm test || echo failed", "cargo check & ", "pytest\necho done", "go build ./... ; echo $?", "cd $dir; cargo test", "if ($?) { cargo test }", "cargo check; if ($LASTEXITCODE -eq 0) { git commit }"] {
            assert!(!is_check_command(c), "{c}");
        }
        for c in ["cargo check && git commit -m 'x; y'", "cargo test | tee log.txt", "git pull; cargo check"] {
            assert!(is_check_command(c), "{c}");
        }
    }

    #[test]
    fn whose_exit_code_a_line_of_tests_has() {
        for (c, want) in [
            ("cargo test", Some((true, false, false))),
            ("cd web; npm test 2>&1 | tail -5", Some((true, false, false))),
            ("cargo test && git push", Some((true, true, false))),
            ("cargo test; echo $?", Some((false, true, false))),
            ("npm test || true", Some((false, true, false))),
            ("pytest a; pytest b", Some((false, true, true))),
            ("npm run test:unit && npm run test:e2e", Some((true, true, true))),
            ("python tests/test_a.py", Some((true, false, false))),
            ("cargo build; echo done", None),
            ("pip install pytest", None),
        ] {
            assert_eq!(tests_in(c), want, "{c}");
        }
        for (c, want) in [
            ("npm test && npm run build", true),
            ("cargo test 2>&1 | tail -5 && cargo clippy", true),
            ("pytest && cd web && node build.js", true),
            ("npm run build && npm test", false),
            ("cargo test 2>&1 | tail -5 && cd .. && git push; echo done", false),
            ("cargo build", false),
        ] {
            assert_eq!(fails_behind_tests(c), want, "{c}");
        }
    }

    #[test]
    fn what_a_check_covers() {
        let one = |c: &str| {
            let v = checks_in(c);
            assert_eq!(v.len(), 1, "{c}: {v:?}");
            v.into_iter().next().unwrap()
        };
        let c = one("cargo check -p core --package=app");
        assert_eq!((c.langs, c.tests, c.packages), (RUST, false, vec!["core".to_string(), "app".to_string()]));
        assert!(one("cargo test").tests && !one("cargo test --no-run").tests);
        assert_eq!(one("cargo check --manifest-path crates/a/Cargo.toml").dir, PathBuf::from("crates/a"));
        let c = one("cd web && npm --prefix admin run test:unit");
        assert_eq!((c.langs, c.tests, c.dir), (NODE, true, PathBuf::from("web").join("admin")));
        assert_eq!(one("cd /c/Users/me/app && pytest").dir, PathBuf::from("c:/Users/me/app"));
        assert_eq!(one("make test").langs, ALL);
        assert_eq!(one("mvn test").langs, OTHER);
        let both = checks_in("cargo check && npm test");
        assert_eq!(both.iter().map(|c| (c.langs, c.tests)).collect::<Vec<_>>(), [(RUST, false), (NODE, true)]);
        assert_eq!(checks_in("bash -c 'cargo check && cargo test'").len(), 2);
        assert_eq!(one("bash -c 'cd web; npm run build'").dir, PathBuf::from("web"));
    }
}
