//! What a command does to which files: one table for approvals and the owner's
//! rules. Every path a command names gets a [`Role`]. Programs that only read
//! their files (test runners, linters, compilers, servers), the value of
//! `--env-file` and the script of an interpreter are told apart from those that
//! write, delete or move them; for a program nobody here knows, every path may
//! be anything.

use std::path::{Path, PathBuf};

use super::command_risk::{bundled, canonical, expand, is_slash, prints, simple_path, takes_value, Dialect, Segment, Word};
use super::command_runs::{commands_in, script_of_shell, shell, Run};
use super::launchers;

/// What happens to a path.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Role {
    /// Its content is shown, or copied to where it can be read.
    Reads,
    /// A program works with it: its script, its settings, what it tests.
    Uses,
    /// It is made, or has another content afterwards.
    Writes,
    /// Files nobody here can name are put there: an archive, a clone.
    Unpacks,
    Deletes,
    /// It goes to another place.
    Moves,
    /// It is made read-only or not (`chmod`, `attrib`): what it holds stays.
    Rights,
    /// Nobody here knows the program: it may do anything to it.
    #[default]
    Maybe,
}

/// Which of the files below a path are meant.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum Only {
    #[default]
    All,
    /// Files whose names end like this: what a formatter looks after.
    Kinds(&'static [&'static str]),
    /// Those Git names when it is asked with these words, run in that folder.
    Git(PathBuf, Vec<String>),
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Effect {
    pub role: Role,
    /// Made full as far as that can be told. It may hold wildcards: `*` within
    /// a folder, `**` across folders.
    pub path: PathBuf,
    /// Everything below it, too.
    pub below: bool,
    pub only: Only,
    /// Only its folder is certain: `KeToan/$f`, `rm $x`.
    pub some: bool,
    /// A folder is made, no file.
    pub folder: bool,
    /// Nothing is left in it: `> log.txt`, `truncate -s 0`.
    pub emptied: bool,
    /// What stood there is lost: a move onto it.
    pub over: bool,
    /// It is the place something is moved to: a new name, no new file.
    pub moved_here: bool,
    /// It keeps its name in another folder (`cp a.xlsx backup/`).
    pub same_name: bool,
    /// Its wildcards take names that begin with a dot, too.
    pub hidden: bool,
    /// Only given to a script as a word: what that does with it its own text
    /// tells better.
    pub handed: bool,
}

/// What a command prints for the next one in the pipe.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Lists {
    /// Names of files, as patterns: `data/**/*.txt`.
    Paths(Vec<String>),
    /// What it gets itself, or a part of it.
    Passes,
    /// The content of these files.
    Shows(Vec<String>),
    Nothing,
}

const JS: &[&str] = &["js", "jsx", "mjs", "cjs", "ts", "tsx", "mts", "cts", "vue", "svelte", "astro"];
const WEB: &[&str] = &[
    "js", "jsx", "mjs", "cjs", "ts", "tsx", "mts", "cts", "vue", "svelte", "astro", "json", "jsonc", "json5", "css", "scss", "less", "html", "htm", "md", "mdx", "yaml", "yml", "graphql", "gql", "hbs",
];
const STYLE: &[&str] = &["css", "scss", "sass", "less", "vue", "svelte", "html"];
const PY: &[&str] = &["py", "pyi", "ipynb"];
const RS: &[&str] = &["rs"];
const GO: &[&str] = &["go"];
const NET: &[&str] = &["cs", "vb", "fs"];
const C: &[&str] = &["c", "cc", "cpp", "cxx", "h", "hpp", "hh", "m", "mm", "cs", "java", "proto"];
/// Snapshots lie in files of their own or in the tests.
const SNAP: &[&str] = &["snap", "test.js", "test.jsx", "test.ts", "test.tsx", "test.mjs", "test.mts", "spec.js", "spec.jsx", "spec.ts", "spec.tsx", "spec.mjs"];

/// Programs that show what their files hold.
const SHOWS: &[&str] = &[
    "cat", "get-content", "type", "head", "tail", "less", "more", "nl", "tac", "rev", "od", "hexdump", "strings", "base64", "cut", "column", "paste", "comm", "join", "fold", "fmt", "bat", "batcat", "grep", "egrep", "fgrep", "zgrep", "rg", "ag", "ack", "findstr", "select-string", "diff", "cmp", "fc", "compare-object",
    "jq", "yq", "awk", "gawk", "mawk", "sed", "sort", "uniq", "xxd", "import-csv", "import-clixml", "zcat", "xmllint", "convertfrom-json", "convertfrom-csv", "format-hex", "json.tool", "in2csv", "csvcut", "csvstat", "csvlook", "csvgrep", "csvsort", "csvjson", "csvjoin", "csvstack", "csvformat", "xsv", "qsv", "xls2csv", "catdoc", "antiword", "pdfgrep",
];
/// Those whose first word is what they look for or do. (`find` of cmd.exe; the
/// one of Unix is told apart before.)
const PATTERN_FIRST: &[&str] = &["grep", "egrep", "fgrep", "zgrep", "rg", "ag", "ack", "pdfgrep", "findstr", "find", "select-string", "jq", "yq"];

/// The options of a program that shows its files whose next word is their
/// value. One program's value is another one's switch: `head -n 5 a.txt`, but
/// `cat -n a.txt`.
fn valued_by(name: &str) -> &'static [&'static str] {
    match name {
        "grep" | "egrep" | "fgrep" | "zgrep" | "rg" | "ag" | "ack" | "pdfgrep" => GREP_VALUED,
        "head" | "tail" => &["-n", "-c", "-s", "--lines", "--bytes"],
        "cut" => &["-d", "-f", "-c", "-b", "--delimiter", "--fields", "--characters", "--output-delimiter"],
        "column" => &["-s", "-o", "-c", "-N", "-H", "-R"],
        "paste" => &["-d"],
        "join" => &["-1", "-2", "-t", "-o", "-a", "-v", "-e", "-j"],
        "fold" | "fmt" | "base64" => &["-w", "--width", "--wrap"],
        "nl" => &["-b", "-d", "-f", "-h", "-i", "-l", "-n", "-s", "-v", "-w"],
        "od" => &["-A", "-j", "-N", "-S", "-t"],
        "hexdump" => &["-e", "-f", "-n", "-s"],
        "strings" => &["-n", "-t", "-e"],
        "diff" => &["-U", "-C", "-W", "-x", "-X", "-I", "-F", "-L", "--label", "--exclude"],
        "cmp" => &["-i", "-n"],
        "bat" | "batcat" => &["-l", "-r", "-H", "-m", "--language", "--line-range", "--style", "--theme", "--color", "--paging"],
        "jq" | "yq" => &["--arg", "--argjson", "--indent", "-L", "--slurpfile", "--rawfile", "-I", "-o", "-p"],
        "xmllint" => &["--xpath", "--encode", "--schema", "--output", "-o"],
        "xsv" | "qsv" => &["-d", "-s", "-l", "-e", "-o", "--select", "--delimiter", "--output"],
        "catdoc" | "antiword" | "xls2csv" => &["-d", "-s", "-c", "-m"],
        n if n.starts_with("csv") || n == "in2csv" => &["-c", "-C", "-d", "-q", "-e", "-m", "-r", "-f", "-g", "-D", "-k", "--sheet", "--columns", "--format", "--delimiter", "--encoding"],
        _ => &[],
    }
}

/// Programs and cmdlets that only look at their files, build from them, test,
/// serve or open them: none of these is changed.
const USES: &[&str] = &[
    // Looking.
    "ls", "dir", "find", "fd", "fdfind", "tree", "du", "df", "stat", "file", "wc", "md5sum", "sha1sum", "sha224sum", "sha256sum", "sha384sum", "sha512sum", "shasum", "b2sum", "md5", "cksum", "realpath", "readlink", "basename", "dirname", "test", "[", "[[", "which", "where", "whereis", "get-childitem", "get-item", "get-itemproperty", "get-filehash", "get-acl", "test-path",
    "resolve-path", "split-path", "join-path", "convert-path", "measure-object", "cloc", "tokei", "scc", "certutil", "cd", "set-location", "push-location", "pop-location", "pushd", "popd", "ffprobe", "exiftool", "identify", "pdfinfo",
    // Opening for a person.
    "explorer", "invoke-item", "start-process", "start", "open", "xdg-open", "code", "cursor", "notepad", "notepad++", "chrome", "msedge", "firefox", "excel", "winword", "powerpnt", "acrobat", "acrord32", "vlc", "mspaint", "subl",
    // Tests.
    "pytest", "py.test", "tox", "nox", "nose2", "unittest", "behave", "robot", "locust", "vitest", "jest", "mocha", "ava", "jasmine", "karma", "uvu", "tap", "tape", "playwright", "cypress", "testcafe", "cucumber-js", "wdio", "k6", "newman", "phpunit", "pest", "rspec", "minitest", "ctest", "gotestsum", "bats", "busted", "maestro", "detox", "storybook", "invoke-pester", "invoke-scriptanalyzer",
    "coverage", "c8", "nyc",
    // Formatters that are only asked.
    "gofmt", "goimports", "gofumpt", "rustfmt", "clang-format", "clang-tidy", "shfmt", "google-java-format", "stylua", "mdformat", "taplo", "dprint", "autopep8", "yapf", "autoflake", "docformatter", "php-cs-fixer", "phpcbf", "pint", "rector", "standardrb", "swiftformat", "djlint", "csharpier", "oxfmt", "prettierd", "xo", "standard", "ts-standard",
    "eslint_d", "rome", "jscodeshift", "ast-grep", "sg",
    // Checks.
    "eslint", "tslint", "oxlint", "biome", "stylelint", "htmlhint", "tsc", "vue-tsc", "tsgo", "svelte-check", "mypy", "dmypy", "pyright", "basedpyright", "pytype", "pylint", "flake8", "pyflakes", "ruff", "ty", "pyre", "bandit", "vulture", "pydocstyle", "compileall", "py_compile", "black", "isort", "prettier", "shellcheck", "hadolint", "yamllint",
    "jsonlint", "markdownlint", "markdownlint-cli2", "golangci-lint", "staticcheck", "phpstan", "psalm", "phpcs", "rubocop", "ktlint", "detekt", "checkstyle", "swiftlint", "actionlint", "cspell", "commitlint", "sqlfluff", "ansible-lint", "tflint", "semgrep", "knip", "depcheck", "madge", "publint", "attw", "clippy-driver",
    // Building and serving.
    "npm", "pnpm", "yarn", "bun", "npx", "bunx", "pnpx", "cargo", "go", "dotnet", "msbuild", "make", "gmake", "mingw32-make", "nmake", "cmake", "ninja", "meson", "bazel", "bazelisk", "just", "task", "gradle", "gradlew", "mvn", "mvnw", "sbt", "ant", "vite", "webpack", "rollup", "esbuild", "tsup", "swc", "parcel", "turbo", "nx", "lerna", "next", "nuxt",
    "nuxi", "astro", "ng", "react-scripts", "expo", "gatsby", "docusaurus", "vitepress", "serve", "http-server", "live-server", "json-server", "http.server", "uvicorn", "gunicorn", "hypercorn", "daphne", "waitress-serve", "flask", "fastapi", "streamlit", "gradio", "jupyter", "docker", "docker-compose", "podman", "kubectl", "helm", "skaffold", "tilt",
    "netlify", "vercel", "wrangler", "firebase", "flyctl", "heroku", "pip", "pip3", "pipenv", "poetry", "uv", "uvx", "pdm", "hatch", "rye", "conda", "mamba", "composer", "bundle", "gem", "mix", "flutter", "dart", "build", "twine", "mkdocs", "sphinx", "sphinx-build", "pydoc", "timeit", "doctest", "cprofile", "pdb", "trace", "debugpy", "swift", "xcodebuild", "zig", "rails", "rake", "artisan", "pre-commit", "husky", "lint-staged", "nodemon", "pm2", "watchexec", "prisma",
    "drizzle-kit", "knex", "typeorm", "sequelize", "alembic", "flyway", "liquibase", "ansible-playbook", "terraform", "tofu", "pulumi", "dvc", "mlflow", "gh", "glab",
    // With a key or a certificate.
    "ssh", "ssh-add", "ssh-copy-id", "sftp", "wsl", "dotenv", "dotenvx", "env-cmd",
    // Databases reading a script; the database itself is looked at below.
    "psql", "pgcli", "mysql", "mariadb", "mongosh", "redis-cli", "sqlcmd",
];

/// Programs whose words are no files at all.
const NO_FILES: &[&str] = &[
    "echo", "printf", "write-output", "write-host", "kill", "pkill", "killall", "taskkill", "stop-process", "get-process", "net", "netsh", "reg", "setx", "sleep", "start-sleep", "winget", "choco", "scoop", "apt", "apt-get", "brew", "ping", "nslookup", "tracert", "ipconfig", "export", "unset", "alias", "set", "read", "wait", "true", "false", ":", "exit", "return",
    "shift", "break", "continue", "local", "declare", "typeset", "readonly", "umask", "ulimit", "date", "get-date", "expr", "seq", "yes", "id", "whoami", "hostname", "uname", "remove-variable", "remove-itemproperty", "clear-host", "clear", "cls", "history", "jobs", "fg", "bg", "disown", "trap", "shopt", "stty", "tput", "schtasks", "shutdown", "logoff", "remove-module",
    "import-module", "new-object", "add-type", "start-job", "receive-job", "wait-job", "invoke-command", "register-scheduledtask", "new-scheduledtaskaction", "new-scheduledtasktrigger", "new-timespan", "set-strictmode", "out-gridview", "new-guid", "get-random", "get-command", "get-help", "get-service", "start-service", "stop-service", "restart-service", "set-executionpolicy", "get-variable", "set-variable", "new-variable", "sort-object", "select-object", "where-object", "group-object", "format-table", "format-list", "out-null", "out-string", "out-host", "tr", "nproc", "free", "uptime", "ps", "top", "lsof",
    "netstat", "getmac", "systeminfo", "tasklist", "driverquery", "nvm", "fnm", "pyenv", "rustup", "convertto-json", "convertto-csv", "convertto-html", "cygpath", "wslpath",
];

/// The options of a program that copies to a store elsewhere whose next word is
/// their value.
fn valued_by_store(name: &str) -> &'static [&'static str] {
    match name {
        "rclone" => &[
            "--config", "--transfers", "--checkers", "--bwlimit", "--log-file", "--log-level", "--stats", "--exclude", "--include", "--filter", "-f", "--filter-from", "--filters-file", "--exclude-from", "--include-from", "--files-from", "--max-age", "--min-age", "--max-size", "--min-size", "--max-delete", "--max-depth", "--max-transfer",
            "--max-duration", "--backup-dir", "--suffix", "--compare-dest", "--copy-dest", "--retries", "--low-level-retries", "--timeout", "--contimeout", "--tpslimit", "--buffer-size", "--drive-chunk-size", "--conflict-resolve", "--workdir",
            "--multi-thread-streams", "--multi-thread-cutoff", "--retries-sleep", "--max-backlog", "--max-buffer-memory", "--max-connections", "--max-delete-size", "--cutoff-mode", "--tpslimit-burst", "--order-by", "--modify-window", "--partial-suffix", "--exclude-if-present", "--files-from-raw", "--hash-filter", "--track-renames-strategy",
            "--stats-log-level", "--stats-unit", "--log-format", "--user-agent", "--header", "--cache-dir", "--temp-dir", "--password-command", "--s3-chunk-size", "--s3-upload-concurrency", "--onedrive-chunk-size", "--drive-root-folder-id", "--drive-service-account-file", "--compare", "--max-lock", "--conflict-loser", "--conflict-suffix", "--resync-mode",
        ],
        _ => &[
            "--profile", "--region", "--exclude", "--include", "--acl", "--cache-control", "--content-type", "--endpoint-url", "--storage-class", "--content-encoding", "--content-disposition", "--content-language", "--expires", "--metadata", "--metadata-directive", "--copy-props", "--sse", "--sse-kms-key-id", "--source-region", "--page-size",
            "--request-payer", "--checksum-algorithm", "--output", "--query", "--color", "--ca-bundle", "--cli-read-timeout", "--cli-connect-timeout",
        ],
    }
}

/// How many places `rclone` and `aws s3` work on behind one of these.
fn places_of(name: &str, sub: &str) -> Option<usize> {
    match (name, sub) {
        ("rclone", "sync" | "bisync" | "copy" | "copyto" | "move" | "moveto") | ("aws", "sync" | "cp" | "mv") => Some(2),
        ("rclone", "purge" | "delete") | ("aws", "rm") => Some(1),
        _ => None,
    }
}

/// The words of a program that copies to a store elsewhere, without its options.
/// `rclone` and `aws s3` take no more places than they need: what is too many is the
/// value of an option nobody here knows, and counted as a place it would have the
/// source of a backup be what gets deleted.
fn store_words<'a>(name: &str, args: &'a [Word], slashes: bool) -> Vec<&'a Word> {
    let mut words = plain(args, valued_by_store(name), slashes);
    let Some((at, places)) = words.iter().enumerate().find_map(|(i, w)| Some((i, places_of(name, &w.text)?))) else { return words };
    let behind_option = |w: &Word| {
        let i = args.iter().position(|a| std::ptr::eq(a, w)).unwrap_or(0);
        i > 0 && !args[i - 1].quoted && args[i - 1].text.starts_with("--") && !args[i - 1].text.contains('=')
    };
    // (A place may stand behind one, too: `--progress KeToan kho:KeToan --x 4`. So what
    // does not look like a place goes first, and the last of those.)
    let path = |w: &Word| w.text.starts_with('.') || w.text.contains(['/', '\\', ':', '~', '$', '%']);
    while words.len() > at + 1 + places {
        let Some(i) = (at + 1..words.len()).filter(|i| behind_option(words[*i])).max_by_key(|i| !path(words[*i])) else { break };
        words.remove(i);
    }
    // rclone --x 4 sync KeToan kho:KeToan
    if name == "rclone" && at > 0 && words.len() > at + places && behind_option(words[0]) {
        words.drain(..at);
    }
    words
}

/// What goes away when `rclone` or `aws s3` runs, unless it is a trial run: the
/// places of a copy that also deletes what its source does not have (`true`:
/// `rclone sync`, `aws s3 sync --delete`), or those that are only cleared.
pub(super) fn cleared_by<'a>(name: &str, args: &'a [Word]) -> Option<(bool, Vec<&'a Word>)> {
    let says = |options: &[&str]| args.iter().any(|w| options.contains(&w.text.as_str()));
    if !matches!(name, "rclone" | "aws") || says(&["--dry-run", "--dryrun"]) || name == "rclone" && bundled(args, 'n', "") {
        return None;
    }
    let mut words = store_words(name, args, false);
    if name == "aws" {
        let at = words.iter().position(|w| w.text == "s3")?;
        words.drain(..=at);
    }
    let sub = words.first()?.text.clone();
    match (name, sub.as_str()) {
        ("rclone", "sync") => Some((true, vec![*words.get(2)?])),
        ("aws", "sync") if says(&["--delete"]) => Some((true, vec![*words.get(2)?])),
        // Both ways: what was deleted on the one side goes on the other.
        ("rclone", "bisync") => Some((true, words.split_off(1))),
        ("rclone", "purge" | "delete") => Some((false, words.split_off(1))),
        _ => None,
    }
}

/// PowerShell's places that are no folders.
const PROVIDERS: &[&str] = &["env", "variable", "function", "alias", "cert", "wsman", "hkcu", "hklm", "hkcr", "hku", "hkcc", "registry"];

/// Stands in a word for a part that only shows at run time, in commands put
/// together from the code of another language.
pub const UNKNOWN: char = '…';

/// `raw` as a file of this PC, made full against `base`, and whether only its
/// folder is certain (`KeToan/$f`). `None` for what is no file: a link, the
/// registry, a value nobody here can know. `:stream` behind a name is the same
/// file to Windows.
pub fn file(raw: &str, dialect: Dialect, base: Option<&Path>) -> Option<(PathBuf, bool)> {
    let t = raw.trim();
    if t.is_empty() || t == "-" || t.contains("://") || t.starts_with("/dev/") {
        return None;
    }
    let mut e = expand(t, dialect);
    for p in [r"\\?\UNC\", r"\\?\", r"\\.\"] {
        if let Some(rest) = e.strip_prefix(p) {
            e = if p.contains("UNC") { format!(r"\\{rest}") } else { rest.to_string() };
        }
    }
    if matches!(e.to_ascii_lowercase().as_str(), "nul" | "con" | "$null") {
        return None;
    }
    let drive = e.as_bytes().get(1) == Some(&b':') && e.as_bytes()[0].is_ascii_alphabetic();
    let from = if drive { 2 } else { 0 };
    if let Some(i) = e[from..].find(':').map(|i| i + from).filter(|i| !e[from..*i].contains('$')) {
        let (name, rest) = (&e[from..i], &e[i + 1..]);
        if !drive && (name.is_empty() || PROVIDERS.contains(&name.to_ascii_lowercase().as_str()) || rest.starts_with(['/', '\\'])) {
            return None;
        }
        e.truncate(i);
    }
    // Windows' own form of a path is the same one.
    let base = base.map(crate::workspaces::clean_win_path).map(PathBuf::from);
    let base = base.as_deref();
    let mut some = false;
    // What cannot be known: at least the folder in front of it.
    if let Some(at) = e.find(['$', UNKNOWN]).or_else(|| e.find('%').filter(|_| dialect == Dialect::Cmd)).filter(|_| !Path::new(&e).exists()) {
        let cut = e[..at].rfind(['/', '\\'])?;
        e = format!("{}*", &e[..=cut]);
        some = true;
    }
    simple_path(base, &e).map(|p| (p, some))
}

/// Whether a name fits one with wildcards in it.
pub fn fits(name: &str, glob: &str) -> bool {
    let (n, g): (Vec<char>, Vec<char>) = (name.to_lowercase().chars().collect(), glob.to_lowercase().chars().collect());
    let (mut i, mut k) = (0, 0);
    // Where the last `*` stands, and how far it has reached.
    let mut star: Option<(usize, usize)> = None;
    while i < n.len() {
        if g.get(k) == Some(&'*') {
            star = Some((k, i));
            k += 1;
        } else if g.get(k).is_some_and(|c| *c == '?' || *c == n[i]) {
            i += 1;
            k += 1;
        } else if let Some((at, reach)) = star {
            star = Some((at, reach + 1));
            i = reach + 1;
            k = at + 1;
        } else {
            return false;
        }
    }
    g[k..].iter().all(|c| *c == '*')
}

/// `path` as Windows reaches it, up to its first wildcard: what is found from
/// there on is real already, but for links.
pub fn resolved(path: &Path) -> PathBuf {
    let fixed: PathBuf = path.components().take_while(|c| !c.as_os_str().to_string_lossy().contains(['*', '?'])).collect();
    let rest = path.strip_prefix(&fixed).unwrap_or(Path::new(""));
    let fixed = crate::rules::real_path(&fixed);
    if rest.as_os_str().is_empty() { fixed } else { fixed.join(rest) }
}

/// What a path with wildcards stands for on this disk; a path without any is
/// itself. `dots`: `*` takes names that begin with a dot, too. `made`: `**` goes
/// into what builds made as well (`node_modules`, `target`) and Git's own files.
/// Looks at no more than 20,000 names, for at most [`LOOK`].
pub fn there(path: &Path, dots: bool, made: bool) -> Vec<PathBuf> {
    look_until(path, dots, made, std::time::Instant::now() + LOOK).0.into_iter().map(|(p, _)| p).collect()
}

/// So long folders are looked through for a command, but longer in tests, which
/// run side by side on a busy PC.
pub const LOOK: std::time::Duration = std::time::Duration::from_millis(if cfg!(test) { 20_000 } else { 400 });

/// [`there`] until then, each as Windows reaches it, and whether there was more
/// than could be looked at.
pub fn real_until(path: &Path, dots: bool, made: bool, until: std::time::Instant) -> (Vec<PathBuf>, bool) {
    let path = resolved(path);
    if !path.to_string_lossy().contains(['*', '?']) {
        return (vec![path], false);
    }
    // (Only links are resolved: a folder may hold very many files.)
    let (found, cut) = look_until(&path, dots, made, until);
    (found.into_iter().map(|(p, link)| if link { crate::rules::real_path(&p) } else { p }).collect(), cut)
}

/// What is there, and whether it may be a link to somewhere else.
fn look_until(path: &Path, dots: bool, made: bool, until: std::time::Instant) -> (Vec<(PathBuf, bool)>, bool) {
    struct Look {
        dots: bool,
        made: bool,
        left: usize,
        until: std::time::Instant,
        cut: bool,
        out: Vec<(PathBuf, bool)>,
    }
    impl Look {
        fn go(&mut self, base: PathBuf, rest: &[String]) {
            // (Named behind a wildcard, `*/x`: it may be one.)
            let Some((first, more)) = rest.split_first() else { return self.out.push((base, true)) };
            if !first.contains(['*', '?']) {
                let next = base.join(first);
                if next.exists() {
                    self.go(next, more);
                }
                return;
            }
            let deep = first == "**";
            // `**` stands for no folder at all, too: what comes next, here.
            let next = more.first().filter(|n| deep && n.contains(['*', '?']) && *n != "**");
            if let Some(n) = more.first().filter(|_| deep && next.is_none()) {
                let named = if n == "**" { base.clone() } else { base.join(n) };
                if named.exists() {
                    self.go(named, if n == "**" { more } else { &more[1..] });
                }
            }
            for f in std::fs::read_dir(&base).into_iter().flatten().flatten() {
                if self.left == 0 || std::time::Instant::now() > self.until {
                    self.cut = true;
                    return;
                }
                self.left -= 1;
                let name = f.file_name().to_string_lossy().into_owned();
                let kind = f.file_type();
                let (folder, link) = (kind.as_ref().is_ok_and(|t| t.is_dir()), kind.as_ref().is_ok_and(|t| t.is_symlink()));
                let fit = |glob: &str| fits(&name, glob) && (self.dots || !name.starts_with('.') || glob.starts_with('.'));
                let (own, below) = if deep { (more.is_empty() || next.is_some_and(|n| fit(n)), more.get(1..).unwrap_or(&[])) } else { (fit(first), more) };
                if own && below.is_empty() {
                    self.out.push((f.path(), link));
                } else if own && link {
                    self.go(crate::rules::real_path(&f.path()), below);
                } else if own && folder {
                    self.go(f.path(), below);
                }
                let builds = name == ".git" || super::command_risk::BUILD_DIRS.contains(&name.to_lowercase().as_str());
                if deep && folder && (self.made || !builds) {
                    self.go(f.path(), rest);
                }
            }
        }
    }
    if !path.to_string_lossy().contains(['*', '?']) {
        return (vec![(path.to_path_buf(), true)], false);
    }
    let mut base = PathBuf::new();
    let mut rest = Vec::new();
    for c in path.components() {
        match c {
            std::path::Component::Normal(n) => rest.push(n.to_string_lossy().into_owned()),
            c => base.push(c),
        }
    }
    let mut look = Look { dots, made, left: 20_000, until, cut: false, out: Vec::new() };
    look.go(base, &rest);
    (look.out, look.cut)
}

/// What a command puts into a file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Put {
    Text(String),
    /// What another file holds: `cp a b`.
    Of(PathBuf),
    /// Something that only shows at run time.
    Unknown,
}

/// The files `r` fills anew, or adds to (`true`), with what it puts there.
pub fn written(r: &Run, cwd: Option<&Path>) -> Vec<(PathBuf, Put, bool)> {
    let base = r.cwd.as_deref().or(cwd);
    let name = if r.dialect == Dialect::Posix { canonical(&r.head.text, Dialect::Posix) } else { r.program.clone() };
    let mut out = Vec::new();
    let mut put = |raw: &str, what: Option<String>, adds: bool| out.extend(file(raw, r.dialect, base).filter(|(_, some)| !some).map(|(p, _)| (p, what.map_or(Put::Unknown, Put::Text), adds)));
    let words: Vec<Word> = std::iter::once(&r.head).chain(&r.args).cloned().collect();
    let printed = prints(&words, r.stdin.as_deref(), r.dialect == Dialect::Posix);
    r.writes.iter().for_each(|w| put(w, printed.clone(), r.appends));
    let t = Table { r, name, base, out: Vec::new() };
    match t.name.as_str() {
        "tee" | "tee-object" | "sponge" => {
            let adds = t.flag(&["-a", "--append", "-Append", "-append"]);
            t.cmdlet(&["inputobject", "variable"]).iter().for_each(|f| put(f, r.stdin.clone(), adds));
        }
        "set-content" | "add-content" | "out-file" | "new-item" => {
            let named = [param(r, "path", 2), param(r, "literalpath", 1), param(r, "filepath", 1)].concat();
            let mut plain = t.cmdlet(&["value", "encoding", "inputobject", "delimiter", "width", "stream", "itemtype"]);
            plain.retain(|p| !named.contains(p));
            let value = [param(r, "value", 1), param(r, "inputobject", 2)].concat();
            // Set-Content a.ps1 'text'
            let behind = plain.get(usize::from(named.is_empty())..).unwrap_or(&[]).to_vec();
            let text = if value.is_empty() { behind } else { value };
            let text = if text.is_empty() { r.stdin.clone() } else { Some(text.join("\n")) };
            let adds = t.name == "add-content" || t.flag(&["-Append", "-append"]);
            if let Some(f) = named.first().or(plain.first()) {
                put(f, text, adds);
            }
        }
        "cp" | "copy-item" | "copy" | "mv" | "move-item" | "move" | "install" => {
            let done = effects(r, cwd);
            let from: Vec<&Effect> = done.iter().filter(|e| matches!(e.role, Role::Reads | Role::Moves)).collect();
            let to: Vec<&Effect> = done.iter().filter(|e| e.role == Role::Writes).collect();
            out.extend(from.iter().zip(&to).filter(|_| from.len() == to.len()).map(|(a, b)| (b.path.clone(), Put::Of(a.path.clone()), false)));
        }
        "curl" | "wget" | "invoke-webrequest" | "invoke-restmethod" | "start-bitstransfer" | "aria2c" => out.extend(effects(r, cwd).into_iter().filter(|e| e.role == Role::Writes).map(|e| (e.path, Put::Unknown, false))),
        _ => {}
    }
    out
}

/// The commands of a pipeline as one: what comes out at its end.
pub(super) fn piped_lists(segs: &[&Segment], dialect: Dialect) -> Lists {
    for s in segs.iter().rev() {
        let words = commands_in(&s.words, dialect).into_iter().next().map_or(&[][..], |(_, w)| w);
        // `$(< a.sh)`
        if words.is_empty() && !s.reads.is_empty() {
            return Lists::Shows(s.reads.clone());
        }
        match lists(words, dialect) {
            Lists::Passes if s.piped => {}
            Lists::Passes => return Lists::Nothing,
            l => return l,
        }
    }
    Lists::Nothing
}

/// `dir` and `name` as one path (`.` and `**` are kept as they are).
fn below(dir: &str, name: &str) -> String {
    format!("{}/{name}", dir.trim_end_matches(['/', '\\']))
}

/// What a command prints for the next one: names of files, a file's content.
pub fn lists(words: &[Word], dialect: Dialect) -> Lists {
    let Some((head, args)) = words.split_first() else { return Lists::Nothing };
    let name = canonical(&head.text, if dialect == Dialect::Posix { Dialect::Posix } else { Dialect::PowerShell });
    let texts = |ws: Vec<&Word>| ws.into_iter().map(|w| w.text.clone()).filter(|t| !t.is_empty()).collect::<Vec<_>>();
    let has = |o: &[&str]| args.iter().any(|w| !w.quoted && o.iter().any(|x| w.text.eq_ignore_ascii_case(x)));
    let value = |o: &[&str]| args.iter().enumerate().find(|(_, w)| !w.quoted && o.iter().any(|x| w.text.eq_ignore_ascii_case(x))).and_then(|(i, _)| args.get(i + 1)).map(|w| w.text.clone());
    let spelled = |dirs: Vec<String>, name: &str| -> Lists {
        let dirs = if dirs.is_empty() { vec![".".to_string()] } else { dirs };
        Lists::Paths(dirs.iter().map(|d| if d.contains(['*', '?']) { d.clone() } else { below(d, name) }).collect())
    };
    // 'a.txt', 'b.txt' | Remove-Item
    if head.quoted && dialect == Dialect::PowerShell {
        return if args.iter().all(|w| w.quoted) { Lists::Paths(texts(words.iter().collect())) } else { Lists::Nothing };
    }
    match name.as_str() {
        "find" if dialect == Dialect::Posix => {
            let end = args.iter().position(|w| !w.quoted && w.text.starts_with(['-', '!', '('])).unwrap_or(args.len());
            let roots = texts(args[..end].iter().collect());
            let roots = if roots.is_empty() { vec![".".to_string()] } else { roots };
            let tests = &args[end..];
            let mut names: Vec<String> = Vec::new();
            for (i, w) in tests.iter().enumerate() {
                if matches!(w.text.as_str(), "-exec" | "-execdir" | "-ok" | "-okdir") {
                    break;
                }
                let not = i > 0 && matches!(tests[i - 1].text.as_str(), "!" | "-not");
                let pruned = tests.get(i + 2).is_some_and(|w| w.text == "-prune");
                if let ("-name" | "-iname" | "-path" | "-ipath" | "-wholename", Some(v), false) = (w.text.as_str(), tests.get(i + 1), not || pruned) {
                    names.push(v.text.trim_start_matches("./").to_string());
                }
            }
            let deep = !has(&["-maxdepth"]) || value(&["-maxdepth"]).is_none_or(|n| n != "1" && n != "0");
            let names = if names.is_empty() { vec![if deep { "**".to_string() } else { "*".into() }] } else { names };
            Lists::Paths(roots.iter().flat_map(|r| names.iter().map(move |n| below(r, &if deep && !n.starts_with("**") && !n.contains('/') { format!("**/{n}") } else { n.clone() }))).collect())
        }
        "fd" | "fdfind" => {
            let plain = texts(plain(args, &["-e", "--extension", "-t", "--type", "-d", "--max-depth", "-E", "--exclude", "-x", "-X", "--exec", "-g", "--glob"], false));
            let dirs = plain.get(1..).unwrap_or(&[]).to_vec();
            spelled(dirs, &value(&["-e", "--extension"]).map_or("**".to_string(), |e| format!("**/*.{e}")))
        }
        "ls" | "dir" | "get-childitem" => {
            let deep = has(&["-R", "-Recurse", "-rec", "-r", "/s"]) || args.iter().any(|w| !w.quoted && w.text.len() > 3 && "-recurse".starts_with(&w.text.to_ascii_lowercase()));
            let named = value(&["-Filter", "-Include", "-fi"]).unwrap_or_else(|| "*".into());
            let named = if deep { format!("**/{named}") } else { named };
            let paths = texts(if dialect == Dialect::Posix { plain(args, &["-I", "--ignore"], false) } else { cmdlet(args, &["filter", "include", "exclude", "depth"]) });
            if dialect == Dialect::Posix && has(&["-d"]) { Lists::Paths(paths) } else { spelled(paths, if named == "**/*" { "**" } else { &named }) }
        }
        "get-item" | "resolve-path" => Lists::Paths(texts(cmdlet(args, &["filter", "include", "exclude"]))),
        "readlink" | "realpath" => Lists::Paths(texts(plain(args, &[], false))),
        "grep" | "egrep" | "fgrep" | "rg" | "ag" => {
            let only = args.iter().any(|w| !w.quoted && (matches!(w.text.as_str(), "--files-with-matches" | "--files" | "--files-without-match") || w.text.starts_with('-') && !w.text.starts_with("--") && w.text[1..].contains(['l', 'L']) && w.text[1..].chars().all(|c| c.is_ascii_alphabetic())));
            let mut rest = texts(plain(args, GREP_VALUED, false));
            if !has(&["-e", "-f", "--regexp", "--files"]) && !rest.is_empty() {
                rest.remove(0);
            }
            if !only {
                return if rest.is_empty() { Lists::Passes } else { Lists::Nothing };
            }
            let include = args.iter().find_map(|w| w.text.strip_prefix("--include=")).map_or("**".to_string(), |g| format!("**/{g}"));
            let paths = if rest.is_empty() { vec![".".to_string()] } else { rest };
            // A file stays one; what may be a folder is all in it, too.
            Lists::Paths(paths.iter().flat_map(|p| if p.contains(['*', '?']) || Path::new(p).extension().is_some() { vec![p.clone()] } else { vec![p.clone(), below(p, &include)] }).filter(|p| p != ".").collect())
        }
        "git" => {
            let words = texts(plain(args, &["-C", "-c", "--git-dir", "--work-tree"], false));
            let names = |from: usize| if words.len() > from { words[from..].iter().map(|p| if p.contains(['*', '?', '.']) { p.clone() } else { below(p, "**") }).collect() } else { vec!["./**".to_string()] };
            match words.first().map(String::as_str) {
                Some("ls-files") => Lists::Paths(names(1)),
                Some("diff" | "show" | "log") if has(&["--name-only"]) => Lists::Paths(vec!["./**".into()]),
                _ => Lists::Nothing,
            }
        }
        "echo" | "printf" | "write-output" => {
            let skip = usize::from(name == "printf");
            Lists::Paths(texts(args.iter().filter(|w| w.quoted || !w.text.starts_with('-')).skip(skip).collect()).iter().flat_map(|t| t.split_whitespace().map(str::to_string)).collect())
        }
        "cat" | "get-content" | "type" => {
            let files = texts(if dialect == Dialect::Posix { plain(args, &[], false) } else { cmdlet(args, &["encoding", "totalcount", "tail", "head", "delimiter"]) });
            if files.is_empty() { Lists::Passes } else { Lists::Shows(files) }
        }
        "head" | "tail" | "sort" | "uniq" | "tr" | "tee" | "tee-object" | "sort-object" | "select-object" | "where-object" | "foreach-object" | "get-unique" | "shuf" | "sed" | "awk" | "cut" | "column" | "dos2unix" | "envsubst" => Lists::Passes,
        _ => Lists::Nothing,
    }
}

const GREP_VALUED: &[&str] = &[
    "-e", "-f", "-m", "-A", "-B", "-C", "-g", "-t", "-T", "--glob", "--iglob", "--type", "--include", "--exclude", "--exclude-dir", "--regexp", "--file", "--max-count", "--context", "--color", "-d", "-D", "--max-depth", "-j", "--sort", "--encoding",
];

/// The words of a command that are neither options nor the values of those in
/// `valued`. `slashes`: `/x` is an option as well.
fn plain<'a>(args: &'a [Word], valued: &[&str], slashes: bool) -> Vec<&'a Word> {
    let mut out = Vec::new();
    let mut i = 0;
    let mut all = false;
    while let Some(w) = args.get(i) {
        i += 1;
        let option = !w.quoted && (w.text.starts_with('-') && w.text.len() > 1 || slashes && is_slash(&w.text));
        if all || !option {
            out.push(w);
        } else if w.text == "--" {
            all = true;
        } else if valued.contains(&w.text.as_str()) {
            i += 1;
        }
    }
    out
}

/// The same for a cmdlet: `valued` are parameters by their full names, which
/// may be cut short. `-Path x` counts as `x`.
fn cmdlet<'a>(args: &'a [Word], valued: &[&str]) -> Vec<&'a Word> {
    let mut out = Vec::new();
    let mut i = 0;
    while let Some(w) = args.get(i) {
        i += 1;
        if w.quoted || !(w.text.starts_with('-') && w.text.len() > 1 || is_slash(&w.text)) {
            out.push(w);
            continue;
        }
        let name = w.text[1..].split(':').next().unwrap_or("").to_ascii_lowercase();
        let takes = takes_value(&w.text) || name.len() > 1 && valued.iter().any(|v| v.starts_with(&name));
        if takes && !w.text.contains(':') && args.get(i).is_some() {
            i += 1;
            while args.get(i).is_some_and(|v| v.listed) {
                i += 1;
            }
        }
    }
    out
}

/// The value of a cmdlet's parameter, `full` or cut short to at least `least`
/// characters, with what follows behind commas.
fn param(r: &Run, full: &str, least: usize) -> Vec<String> {
    if r.dialect != Dialect::PowerShell {
        return Vec::new();
    }
    let args = &r.args;
    let Some(i) = args.iter().position(|w| {
        let name = w.text.strip_prefix('-').and_then(|t| t.split(':').next()).unwrap_or("").to_ascii_lowercase();
        !w.quoted && name.len() >= least && full.starts_with(&name)
    }) else { return Vec::new() };
    if let Some((_, v)) = args[i].text.split_once(':').filter(|(_, v)| !v.is_empty()) {
        return vec![v.to_string()];
    }
    args.iter().skip(i + 1).enumerate().take_while(|(n, w)| *n == 0 || w.listed).flat_map(|(_, w)| if w.array.is_empty() { vec![w.text.clone()] } else { w.array.clone() }).collect()
}

struct Table<'a> {
    r: &'a Run,
    /// The name its arms know the program by.
    name: String,
    base: Option<&'a Path>,
    out: Vec<Effect>,
}

/// Whether this SQL (with the client's own `.commands`) only looks.
fn only_asks(sql: &str) -> bool {
    const LOOKS: &[&str] = &["select", "explain", "values", "describe", "show", "summarize", "with", "pragma"];
    const OWN: &[&str] = &[".schema", ".fullschema", ".tables", ".indexes", ".indices", ".databases", ".headers", ".header", ".mode", ".width", ".show", ".separator", ".nullvalue", ".dump", ".stats", ".timer", ".help", ".quit", ".exit"];
    static CHANGES: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| regex::Regex::new(r"(?i)\b(?:insert|update|delete|replace|create|drop|alter|attach|detach|vacuum|reindex|truncate|copy|load|outfile|dumpfile)\b|\b(?:writefile|load_extension|edit)\s*\(|^\s*pragma\b[^;]*=").expect("changes"));
    let first = |t: &str| t.split_whitespace().next().unwrap_or("").to_lowercase();
    let (own, rest): (Vec<&str>, Vec<&str>) = sql.lines().partition(|l| l.trim_start().starts_with('.'));
    let rest = rest.join("\n");
    // (A word in quotation marks is a value: `where name = 'delete'`.)
    let bare: String = rest.split('\'').step_by(2).collect::<Vec<_>>().join("''");
    own.iter().all(|l| OWN.contains(&first(l).as_str())) && bare.split(';').map(str::trim).filter(|s| !s.is_empty()).all(|s| LOOKS.contains(&first(s).as_str()) && !CHANGES.is_match(s))
}

/// What `r` does to files. `cwd`: where the line runs, when the run itself
/// does not know.
pub fn effects(r: &Run, cwd: Option<&Path>) -> Vec<Effect> {
    if r.away {
        return Vec::new();
    }
    let name = if r.dialect == Dialect::Posix { canonical(&r.head.text, Dialect::Posix) } else { r.program.clone() };
    let mut t = Table { r, name, base: r.cwd.as_deref().or(cwd), out: Vec::new() };
    for w in &r.writes {
        // `> a.csv`, `echo '' > a.csv`, `cat /dev/null > a.csv`, `type nul > a.csv`
        let blank = |a: &Word| a.text.trim().is_empty() && !a.dynamic && a.fills.is_empty() || matches!(a.text.as_str(), "-n" | "-e");
        let empties = !r.appends
            && match t.name.as_str() {
                "" | ":" | "true" => true,
                "echo" | "printf" | "write-output" => r.args.iter().all(blank),
                "cat" | "type" | "get-content" => r.args.iter().any(|a| a.text == "/dev/null" || a.text.eq_ignore_ascii_case("nul")),
                _ => false,
            };
        if let Some(e) = t.add(Role::Writes, w) {
            e.emptied = empties;
        }
    }
    for w in &r.reads {
        t.add(Role::Reads, w);
    }
    t.arguments();
    t.out
}

impl Table<'_> {
    /// One more path; `None` when it is no file.
    fn add(&mut self, role: Role, raw: &str) -> Option<&mut Effect> {
        let (path, some) = file(raw, self.r.dialect, self.base)?;
        self.out.push(Effect { role, path, some, hidden: self.r.dialect != Dialect::Posix, ..Default::default() });
        self.out.last_mut()
    }

    fn all<T: AsRef<str>>(&mut self, role: Role, raw: impl IntoIterator<Item = T>) {
        for t in raw {
            self.add(role, t.as_ref());
        }
    }

    /// Something in the folder it runs in; which, cannot be told.
    fn somewhere(&mut self, role: Role) {
        if let Some(e) = self.add(role, ".") {
            e.some = true;
        }
    }

    fn flag(&self, names: &[&str]) -> bool {
        self.r.args.iter().any(|w| !w.quoted && names.iter().any(|n| w.text == *n))
    }

    /// A letter in a bundle of short options.
    fn letter(&self, letter: char, valued: &str) -> bool {
        !self.whole() && bundled(&self.r.args, letter, valued)
    }

    /// A cmdlet's parameters are whole words: `-OutFile` is no `-O utFile`.
    fn whole(&self) -> bool {
        const LIKE_A_CMDLET: &[&str] = &["-uri", "-outfile", "-usebasicparsing"];
        // (`curl.exe` is the program, `curl` a cmdlet.)
        let program = self.name == "ssh-keygen" || self.r.head.text.to_ascii_lowercase().ends_with(".exe");
        self.r.dialect == Dialect::PowerShell && (self.name.contains('-') && !program || self.r.args.iter().any(|w| LIKE_A_CMDLET.contains(&w.text.to_ascii_lowercase().as_str())))
    }

    /// The values of options: `-o x`, `--output x`, `--output=x`, `-ox`, `-sSLo x`.
    fn values(&self, names: &[&str]) -> Vec<String> {
        self.given(names, true)
    }

    /// The same for programs whose long options have one dash (`-out x`).
    fn exact(&self, names: &[&str]) -> Vec<String> {
        self.given(names, false)
    }

    fn given(&self, names: &[&str], bundles: bool) -> Vec<String> {
        let mut out = Vec::new();
        let bundles = bundles && !self.whole();
        for (i, w) in self.r.args.iter().enumerate() {
            let next = || self.r.args.get(i + 1).map(|v| v.text.clone());
            if !w.text.starts_with('-') {
                continue;
            }
            let (n, v) = w.text.split_once('=').map_or((w.text.as_str(), None), |(n, v)| (n, Some(v)));
            if names.contains(&n) {
                out.extend(v.map(str::to_string).or_else(next));
                continue;
            }
            let short = |name: &&&str| name.len() == 2 && bundles && !w.text.starts_with("--");
            for name in names.iter().filter(short) {
                // The letters in front of it are switches: `-uroot:x` holds no `-o`.
                let letters = &w.text[1..];
                let Some(k) = letters.find(&name[1..]).filter(|k| letters[..*k].bytes().all(|b| (b.is_ascii_alphanumeric() || b == b'#') && !self.takes_more().as_bytes().contains(&b))) else { continue };
                match &letters[k + 1..] {
                    "" => out.extend(next()),
                    rest => out.push(rest.to_string()),
                }
            }
        }
        out
    }

    /// Letters of the program's options that take the rest of their word.
    fn takes_more(&self) -> &'static str {
        match self.name.as_str() {
            "curl" | "invoke-webrequest" => "AbcCdDeEFHKmPQrtTuUwxXyYz",
            "wget" => "aeiloPQtTUwABDIRX",
            "pandoc" => "fFtrwVMHABcLDT",
            "sed" => "il",
            "sort" => "kStT",
            "install" => "mogS",
            _ => "",
        }
    }

    /// `perl -pi -e`, `perl -0777pi -e`, `ruby -i.bak -pe`: it changes its files.
    fn edits_in_place(&self) -> bool {
        let takes = if self.name == "perl" { "eEMmIF" } else { "erI" };
        // Behind a script file the options are the script's.
        let own = script_at(&self.name, &self.r.args).map_or(self.r.args.len(), |(i, code)| if code { self.r.args.len() } else { i });
        self.r.args[..own].iter().filter_map(|w| w.text.strip_prefix('-')).any(|t| t.chars().take_while(|c| c.is_ascii_alphanumeric() && !takes.contains(*c)).any(|c| c == 'i'))
    }

    /// Whether `/x` is an option here: to cmd.exe's own commands always.
    fn slashes(&self) -> bool {
        self.r.dialect != Dialect::Posix || matches!(self.name.as_str(), "rd" | "del" | "erase" | "copy" | "move" | "ren" | "xcopy" | "robocopy" | "attrib" | "icacls" | "takeown" | "findstr" | "find" | "cipher" | "md" | "dir" | "tasklist" | "taskkill" | "where" | "certutil") || self.name == "rmdir" && self.r.args.iter().any(|w| w.text.eq_ignore_ascii_case("/s"))
    }

    fn plain(&self, valued: &[&str]) -> Vec<String> {
        self.each(valued).into_iter().filter(|t| !t.is_empty()).collect()
    }

    /// The same with those that are empty: `grep '' a.txt` shows all of it.
    fn each(&self, valued: &[&str]) -> Vec<String> {
        plain(&self.r.args, valued, self.slashes()).into_iter().flat_map(|w| if w.array.is_empty() { vec![w.text.clone()] } else { w.array.clone() }).collect()
    }

    fn cmdlet(&self, valued: &[&str]) -> Vec<String> {
        cmdlet(&self.r.args, valued).into_iter().flat_map(|w| if w.array.is_empty() { vec![w.text.clone()] } else { w.array.clone() }).filter(|t| !t.is_empty()).collect()
    }

    /// The words that are options, for programs whose switches decide.
    fn sub(&self, valued: &[&str]) -> String {
        self.plain(valued).first().map(|s| s.to_lowercase()).unwrap_or_default()
    }

    fn arguments(&mut self) {
        let r = self.r;
        let name = self.name.clone();
        // The arguments of a .NET method, or a value on its own.
        if r.dialect == Dialect::PowerShell && (r.method.is_some() || r.head.quoted && !r.called) {
            return self.method();
        }
        if let Some(m) = r.head.text.rsplit_once('.').map(|(_, m)| m.to_ascii_lowercase()).filter(|_| !r.head.lists.is_empty()) {
            let files = r.head.lists.clone();
            match m.as_str() {
                "delete" => self.deletes(&files, true),
                "moveto" => self.all(Role::Moves, &files),
                _ => {}
            }
            return;
        }
        if name.is_empty() || NO_FILES.contains(&name.as_str()) || r.head.dynamic && r.head.text.contains(['$', '%']) && !r.dynamic {
            return;
        }
        // What a launcher starts speaks for itself.
        if launchers::start(&r.words()).is_some_and(|s| !s.or_script) && !matches!(name.as_str(), "git") {
            return self.launcher();
        }
        if let Some((kinds, sweeps)) = self.formats() {
            return self.formatted(kinds, sweeps);
        }
        match name.as_str() {
            "remove-item" | "rm" | "rmdir" | "rd" | "del" | "erase" | "unlink" | "shred" | "rimraf" | "trash" | "trash-cli" | "del-cli" | "trash-put" | "clear-recyclebin" => self.removes(),
            "gio" if self.sub(&[]) == "trash" => {
                let files = self.plain(&[]).split_off(1);
                self.deletes(&files, true);
            }
            "move-item" | "mv" | "move" => self.moves(),
            "rename-item" | "ren" | "rename" => {
                let files = self.cmdlet(&["erroraction"]);
                // Get-ChildItem *.txt | Rename-Item -NewName { … }
                if files.len() < 2 {
                    r.listed.iter().for_each(|f| self.moved(f));
                }
                if let [from, to] = &files[..] {
                    let folder = from.rfind(['/', '\\']).map_or("", |i| &from[..=i]);
                    let to = if to.contains(['/', '\\']) { to.clone() } else { format!("{folder}{to}") };
                    self.moved(from);
                    self.arrives(&[to], false, false);
                }
            }
            "copy-item" | "cp" | "copy" | "xcopy" | "robocopy" | "rsync" | "scp" | "install" | "ln" => self.copies(),
            "mklink" => {
                let mut files = self.plain(&[]).into_iter();
                self.all(Role::Writes, files.next());
                // A hard link: whoever writes to the one name changes the other.
                if r.args.iter().any(|w| w.text.eq_ignore_ascii_case("/h")) {
                    self.maybe(files.take(1).collect());
                }
            }
            // fsutil hardlink create <new> <existing>
            "fsutil" if self.sub(&[]) == "hardlink" => {
                let mut files = self.plain(&[]).into_iter().skip(2);
                self.all(Role::Writes, files.next());
                self.maybe(files.take(1).collect());
            }
            "set-content" | "add-content" | "out-file" | "export-csv" | "export-clixml" | "start-transcript" => {
                const VALUED: &[&str] = &["value", "encoding", "inputobject", "delimiter", "width", "stream"];
                let named = [param(r, "path", 2), param(r, "literalpath", 1), param(r, "filepath", 1), param(r, "outputdirectory", 2)].concat();
                let files = if named.is_empty() { self.cmdlet(VALUED).into_iter().take(1).collect() } else { named };
                self.all(Role::Writes, files);
            }
            "clear-content" => {
                for f in self.cmdlet(&[]) {
                    if let Some(e) = self.add(Role::Writes, &f) {
                        e.emptied = true;
                    }
                }
            }
            "new-item" => {
                let kind = param(r, "itemtype", 1).concat().to_lowercase();
                let named = param(r, "path", 1);
                let paths = if named.is_empty() { self.cmdlet(&["itemtype", "value", "name", "target"]) } else { named };
                let paths = match param(r, "name", 1).first() {
                    Some(n) if paths.is_empty() => vec![n.clone()],
                    Some(n) => paths.iter().map(|p| below(p, n)).collect(),
                    None => paths,
                };
                for p in paths {
                    if let Some(e) = self.add(Role::Writes, &p) {
                        e.folder = kind.starts_with("dir");
                    }
                }
                if kind == "hardlink" {
                    self.maybe([param(r, "target", 1), param(r, "value", 1)].concat());
                }
            }
            "mkdir" | "md" => {
                for p in self.plain(&["-m", "--mode"]) {
                    if let Some(e) = self.add(Role::Writes, &p) {
                        e.folder = true;
                    }
                }
            }
            "touch" => {
                let files = self.plain(&["-r", "-d", "-t", "--reference", "--date"]);
                self.all(Role::Writes, files);
            }
            "truncate" => {
                let zero = self.values(&["-s", "--size"]).iter().any(|s| s == "0");
                for f in self.plain(&["-s", "--size", "-r", "--reference"]) {
                    if let Some(e) = self.add(Role::Writes, &f) {
                        e.emptied = zero;
                    }
                }
            }
            "tee" | "sponge" => {
                let files = self.plain(&[]);
                self.all(Role::Writes, files);
            }
            "tee-object" => {
                let files = self.cmdlet(&["inputobject", "variable"]);
                self.all(Role::Writes, files);
            }
            "dd" => {
                for w in &r.args {
                    match w.text.split_once('=') {
                        Some(("of", f)) => _ = self.add(Role::Writes, f),
                        Some(("if", f)) => _ = self.add(Role::Reads, f),
                        _ => {}
                    }
                }
            }
            "chmod" | "chown" | "chgrp" | "attrib" | "icacls" | "takeown" | "cipher" | "set-acl" | "set-itemproperty" | "setfacl" => {
                let skip = usize::from(matches!(name.as_str(), "chmod" | "chown" | "chgrp"));
                let files: Vec<String> = self.plain(&["--reference", "-m", "-x", "/grant", "/deny", "/remove", "/setowner", "/f", "/u"]).into_iter().skip(skip).filter(|t| !t.starts_with('+')).collect();
                let files = if name == "takeown" { self.after_slash("/f") } else if matches!(name.as_str(), "icacls" | "set-itemproperty" | "set-acl") { files.into_iter().take(1).collect() } else { files };
                // Read-only or not, or another owner and others who may open it.
                self.all(if matches!(name.as_str(), "chmod" | "attrib") { Role::Rights } else { Role::Maybe }, files);
            }
            "sed" => {
                let given = self.values(&["-e", "--expression", "-f", "--file"]);
                let mut files = self.each(&["-e", "--expression", "-f", "--file", "-l", "--line-length"]);
                let edits = self.letter('i', "efl") || r.args.iter().any(|w| w.text.starts_with("--in-place"));
                if edits {
                    // `-i ''` of BSD: no script. (`sed '' a.txt` is one.)
                    files.retain(|f| !f.is_empty());
                }
                let script = if given.is_empty() && !files.is_empty() { files.remove(0) } else { given.join("\n") };
                files.retain(|f| !given.contains(f));
                self.all(if edits { Role::Writes } else { Role::Reads }, files);
                // `w out.txt` of a script
                static W: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| regex::Regex::new(r"(?m)(?:^|[;/}\dgpI!])\s*w\s+([^\s;}]+)").expect("w"));
                let found: Vec<String> = W.captures_iter(&script).map(|c| c[1].to_string()).collect();
                self.all(Role::Writes, found);
            }
            "awk" | "gawk" | "mawk" => {
                let mut files = self.plain(&["-F", "-v", "-f", "-i", "--file"]);
                let program = if self.values(&["-f", "--file"]).is_empty() && !files.is_empty() { files.remove(0) } else { String::new() };
                let edits = self.values(&["-i"]).iter().any(|v| v == "inplace");
                self.all(if edits { Role::Writes } else { Role::Reads }, files);
                static TO: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| regex::Regex::new(r#">\s*"([^"]+)""#).expect("print to"));
                let found: Vec<String> = TO.captures_iter(&program).map(|c| c[1].to_string()).collect();
                self.all(Role::Writes, found);
            }
            "sort" => {
                let to = [self.values(&["-o", "--output"]), self.after_slash("/o")].concat();
                self.all(Role::Writes, to);
                let files = self.plain(&["-o", "--output", "-k", "-t", "-T", "-S", "/o", "/O"]);
                self.all(Role::Reads, files);
            }
            // What they make of the first goes into the second, or is shown.
            "uniq" | "xxd" | "json.tool" | "xlsx2csv" | "docx2txt" | "pdftotext" | "certutil" if name != "certutil" || self.flag(&["-decode", "-encode", "-decodehex", "-encodehex"]) => {
                let files = self.plain(match name.as_str() {
                    "uniq" => &["-f", "-s", "-w"],
                    "xxd" => &["-l", "-c", "-s", "-g", "-o", "-n"],
                    "xlsx2csv" => &["-s", "-n", "-d", "-f", "-c", "-l", "-p", "--sheet", "--sheetname", "--delimiter"],
                    "pdftotext" => &["-f", "-l", "-r", "-x", "-y", "-W", "-H", "-enc", "-eol", "-opw", "-upw"],
                    _ => &["--indent"],
                });
                self.all(Role::Reads, files.first());
                self.all(Role::Writes, files.get(1));
            }
            "find" if r.dialect == Dialect::Posix => {
                if let (true, Lists::Paths(found)) = (self.flag(&["-delete"]), lists(&self.words(), r.dialect)) {
                    self.deletes(&found, false);
                }
                let to = self.values(&["-fprint", "-fprintf", "-fls", "-fprint0"]);
                self.all(Role::Writes, to);
            }
            "find" => self.shows(),
            "foreach-object" => {
                let member = self.cmdlet(&["begin", "process", "end", "throttlelimit"]).first().map(|m| m.to_ascii_lowercase()).unwrap_or_default();
                match member.as_str() {
                    "delete" if r.listed.is_empty() => self.somewhere(Role::Deletes),
                    "delete" => self.deletes(&r.listed, true),
                    "moveto" => self.all(Role::Moves, &r.listed),
                    _ => {}
                }
            }
            "curl" | "wget" | "invoke-webrequest" | "invoke-restmethod" | "start-bitstransfer" | "aria2c" => self.fetches(),
            "tar" | "bsdtar" | "unzip" | "7z" | "7za" | "7zz" | "unrar" | "rar" | "zip" | "expand-archive" | "compress-archive" | "gzip" | "gunzip" | "bzip2" | "bunzip2" | "xz" | "unxz" | "zstd" => self.archives(),
            // python -m zipfile -e a.zip out
            "zipfile" | "tarfile" if self.flag(&["-e", "--extract"]) => {
                let files = self.plain(&[]);
                self.all(Role::Reads, files.first());
                self.unpacked(files.get(1).map_or(".", String::as_str));
            }
            "patch" => self.patches(),
            "git" => self.git(),
            "perl" | "ruby" if self.edits_in_place() => {
                // Its code, or the script it is given, is no file it edits.
                let code = script_at(&name, &r.args).map(|(i, _)| i);
                let value = |i: usize| i > 0 && matches!(r.args[i - 1].text.as_str(), "-e" | "-E" | "-I" | "-r");
                let files: Vec<&str> = r.args.iter().enumerate().filter(|(i, w)| Some(*i) != code && !value(*i) && !w.text.starts_with('-')).map(|(_, w)| w.text.as_str()).collect();
                self.all(Role::Writes, files);
            }
            // yq -i '.a = 1' a.yaml, yq eval -i '…' a.yaml
            "yq" if self.letter('i', "") || self.flag(&["--inplace", "--in-place"]) => {
                let mut files = self.each(valued_by("yq"));
                let sub = usize::from(files.first().is_some_and(|f| matches!(f.as_str(), "eval" | "e" | "eval-all" | "ea")));
                self.all(Role::Writes, files.split_off((sub + 1).min(files.len())));
            }
            "exiftool" if r.args.iter().any(|w| w.text.starts_with('-') && w.text.contains('=') || w.text.starts_with("-overwrite_original")) => {
                let files = self.plain(&[]);
                self.all(Role::Writes, files);
            }
            // Between this PC and a store elsewhere: `aws s3 cp a.csv s3://x/`.
            "aws" | "gsutil" | "rclone" | "azcopy" | "s3cmd" => {
                let away = |f: &String| f.contains("://") || name == "rclone" && f.find(':').is_some_and(|i| i > 1);
                let mut files: Vec<String> = store_words(&name, &r.args, self.slashes()).into_iter().flat_map(|w| if w.array.is_empty() { vec![w.text.clone()] } else { w.array.clone() }).filter(|t| !t.is_empty()).collect();
                let cleared = cleared_by(&name, &r.args);
                if !files.iter().any(&away) && cleared.is_none() {
                    return self.unknown();
                }
                if let Some((copies, places)) = cleared {
                    let own: Vec<String> = places.into_iter().map(|w| w.text.clone()).filter(|f| !away(f)).collect();
                    self.deletes(&own, true);
                    if !copies {
                        return;
                    }
                }
                if let Some(to) = files.pop().filter(|f| !away(f)) {
                    self.all(Role::Writes, [to]);
                }
                files.retain(|f| !away(f));
                self.all(Role::Reads, files);
            }
            // Compilers: their sources stay as they are.
            "gcc" | "g++" | "cc" | "c++" | "clang" | "clang++" | "tcc" | "rustc" | "javac" | "kotlinc" | "scalac" | "csc" | "ghc" | "nasm" => {
                let mut to = self.exact(&["-o", "--output"]);
                to.extend(self.program_made(&name).filter(|_| to.is_empty()));
                self.all(Role::Writes, to);
                self.uses();
            }
            "ffmpeg" | "magick" | "convert" | "wkhtmltopdf" | "weasyprint" | "qpdf" | "sass" => {
                let inputs = self.exact(&["-i"]);
                self.all(Role::Reads, inputs);
                let files = self.plain(&["-i", "-f", "-c", "-c:v", "-c:a", "-vf", "-af", "-ss", "-t", "-to", "-r", "-b:v", "-b:a", "-s", "-map", "-preset", "-crf", "-resize", "-quality", "-density"]);
                self.all(Role::Writes, files.last());
            }
            "pandoc" | "ssh-keygen" | "openssl" | "yt-dlp" | "gpg" | "inkscape" | "graphviz" | "dot" | "mmdc" | "iconv" => {
                let to = match name.as_str() {
                    "openssl" => self.exact(&["-out", "-keyout"]),
                    "ssh-keygen" => self.values(&["-f"]),
                    _ => self.values(&["-o", "--output", "--export-filename"]),
                };
                self.all(Role::Writes, to);
                let from = if name == "openssl" { self.exact(&["-in"]) } else if name == "ssh-keygen" { Vec::new() } else { self.plain(&["-o", "--output", "--export-filename"]) };
                self.all(Role::Reads, from);
            }
            "soffice" | "libreoffice" => {
                let to = self.values(&["--convert-to"]).first().map(|t| t.split(':').next().unwrap_or(t).to_string());
                let dir = self.values(&["--outdir"]).first().cloned().unwrap_or_else(|| ".".into());
                let files = self.plain(&["--convert-to", "--outdir", "--infilter"]);
                // What it makes of them can be read; else a person looks at them.
                let role = if to.is_some() { Role::Reads } else { Role::Uses };
                if let Some(ext) = to {
                    let made: Vec<String> = files.iter().map(|f| below(&dir, &format!("{}.{ext}", Path::new(f).file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default()))).collect();
                    self.all(Role::Writes, made);
                }
                self.all(role, files);
            }
            "sqlite3" | "duckdb" | "psql" | "mysql" => {
                let words = self.plain(&["-f", "--file", "-c", "--command", "-h", "-U", "-d", "-p", "-cmd"]);
                let mut sql: Vec<String> = words.iter().skip(1).cloned().chain(self.exact(&["-cmd", "-c", "--command"])).collect();
                sql.extend(r.stdin.clone());
                let given = r.reads.is_empty() && r.feeds.is_empty() && self.values(&["-f", "--file"]).is_empty();
                let looks = r.args.iter().any(|a| matches!(a.text.as_str(), "-readonly" | "--readonly")) || given && !sql.is_empty() && sql.iter().all(|s| only_asks(s));
                let db = words.into_iter().take(1).filter(|_| matches!(name.as_str(), "sqlite3" | "duckdb"));
                self.all(if looks { Role::Reads } else { Role::Maybe }, db.collect::<Vec<_>>());
            }
            // They make folders and files of their own.
            "venv" | "virtualenv" => {
                let dirs = self.plain(&["-p", "--python", "--prompt"]);
                self.all(Role::Unpacks, dirs);
            }
            "cargo" if matches!(self.sub(&[]).as_str(), "new" | "init") => {
                let dirs = self.plain(&["--name", "--edition", "--vcs"]).into_iter().nth(1).unwrap_or_else(|| ".".into());
                self.all(Role::Unpacks, [dirs]);
            }
            "npm" | "pnpm" | "yarn" if self.sub(&[]) == "init" && self.plain(&[]).len() == 1 => _ = self.add(Role::Writes, "package.json"),
            // A new project: `npx create-vite app`, `npm create vite@latest app`.
            n if n.starts_with("create-") || matches!(n, "degit" | "django-admin" | "rails" | "ng" | "npm" | "pnpm" | "yarn" | "bun" | "flutter") && self.scaffold().is_some() => {
                let dir = self.scaffold().or_else(|| self.plain(&["--template", "-t"]).first().cloned()).unwrap_or_else(|| ".".into());
                self.all(Role::Unpacks, [dir]);
            }
            _ if self.manifest().is_some() => {
                let file = self.manifest();
                self.all(Role::Writes, file);
            }
            "source" | "." => {
                let script = r.args.first().map(|w| w.text.clone());
                self.all(Role::Uses, script);
            }
            n if shell(n).is_some() || INTERPRETERS.contains(&n) => self.interprets(),
            n if SHOWS.contains(&n) => self.shows(),
            n if USES.contains(&n) => self.uses(),
            n => {
                // `.\scripts\test.ps1`, `./gradlew test`: a check all the same.
                let words: Vec<String> = std::iter::once(&r.head).chain(&r.args).map(|w| w.text.clone()).collect();
                if super::check_commands::is_check(&words) || looks_only(n) {
                    return self.uses();
                }
                self.unknown();
            }
        }
    }

    fn words(&self) -> Vec<Word> {
        std::iter::once(&self.r.head).chain(&self.r.args).cloned().collect()
    }

    /// The program a compiler makes when it is not told where to put it.
    fn program_made(&self, name: &str) -> Option<String> {
        const NO_PROGRAM: &[&str] = &["-c", "-S", "-E", "-M", "-MM", "-shared", "-fsyntax-only", "--emit", "--out-dir", "--crate-type", "--test", "--print", "-t:library", "/t:library", "/target:library", "-target:library"];
        if self.r.args.iter().any(|w| NO_PROGRAM.contains(&w.text.split('=').next().unwrap_or(""))) {
            return None;
        }
        let source = |endings: &[&str]| self.plain(&["-o", "-L", "-l", "-I", "-D", "-C", "--edition", "--extern", "--cfg"]).into_iter().find(|f| Path::new(f).extension().is_some_and(|e| endings.contains(&e.to_string_lossy().to_lowercase().as_str())));
        let named = |f: String| format!("{}.exe", Path::new(&f).file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default());
        match name {
            "gcc" | "g++" | "cc" | "c++" | "clang" | "clang++" => source(&["c", "cc", "cpp", "cxx", "o", "obj"]).map(|_| "a.exe".to_string()),
            "rustc" => source(&["rs"]).map(named),
            "csc" => match self.r.args.iter().find_map(|w| w.text.get(5..).filter(|_| w.text.to_ascii_lowercase().starts_with(['-', '/']) && w.text[1..].to_ascii_lowercase().starts_with("out:"))) {
                Some(to) => Some(to.to_string()),
                None => source(&["cs"]).map(named),
            },
            _ => None,
        }
    }

    /// The folder a generator puts a new project into.
    fn scaffold(&self) -> Option<String> {
        let w = self.plain(&["--template", "-t", "--org", "--platforms", "--prefix", "-C"]);
        let at = |i: usize| w.get(i).map(String::as_str).unwrap_or("");
        let dir = match (self.name.as_str(), at(0)) {
            ("npm" | "pnpm" | "yarn" | "bun", "create") | ("npm" | "yarn", "init") if w.len() > 1 => w.get(2),
            ("degit", _) if !w.is_empty() => w.get(1),
            ("django-admin", "startproject" | "startapp") => w.get(2).or(w.get(1)),
            ("rails" | "ng", "new") | ("flutter", "create") => w.get(1),
            _ => return None,
        };
        Some(dir.cloned().unwrap_or_else(|| ".".into()))
    }

    /// The manifest a package manager writes when it adds or takes something
    /// out. (`npm install` alone brings what is listed.)
    fn manifest(&self) -> Option<String> {
        const DIRS: &[&str] = &["--prefix", "-C", "--dir", "--cwd", "--directory", "--project"];
        const VALUED: &[&str] = &["--prefix", "-C", "--dir", "--cwd", "--directory", "--project", "--workspace", "--filter", "-F", "--registry", "--loglevel", "--omit", "--group", "--features", "--package", "-p", "--index-url", "--source", "--cache", "--tag", "--include", "--reporter", "--userconfig"];
        if self.flag(&["-g", "--global", "--location=global"]) {
            return None;
        }
        // (`-w web` names a workspace for npm, for pnpm `-w` is the root.)
        let w = self.plain(&[VALUED, if self.name == "npm" { &["-w"] } else { &[] }].concat());
        let at = |i: usize| w.get(i).map(String::as_str).unwrap_or("");
        let named = w.len() > 1;
        let file = match (self.name.as_str(), at(0)) {
            ("npm" | "pnpm" | "yarn" | "bun", "install" | "i" | "add" | "remove" | "rm" | "uninstall" | "un" | "version") if named => "package.json",
            ("npm" | "pnpm", "pkg") if matches!(at(1), "set" | "delete" | "fix") => "package.json",
            ("cargo", "add" | "remove" | "rm") if named => "Cargo.toml",
            ("uv" | "poetry" | "pdm" | "rye", "add" | "remove") if named => "pyproject.toml",
            ("uv" | "poetry" | "pdm" | "rye", "init") if !named => "pyproject.toml",
            ("pipenv", "install" | "uninstall" | "upgrade") if named => "Pipfile",
            ("uv", "version") if named || self.r.args.iter().any(|a| a.text.starts_with("--bump")) => "pyproject.toml",
            ("poetry" | "hatch" | "rye", "version") if named => "pyproject.toml",
            ("pdm", "bump") if named => "pyproject.toml",
            ("cargo", "set-version" | "upgrade") => "Cargo.toml",
            ("npm" | "pnpm" | "yarn", "update" | "up" | "upgrade") if self.flag(&["--save", "-S", "--save-dev", "-D", "--latest", "-L"]) => "package.json",
            ("tsc", _) if self.flag(&["--init"]) => "tsconfig.json",
            ("tailwindcss" | "tailwind", "init") => "tailwind.config.js",
            ("prisma", "init") => "prisma/schema.prisma",
            ("go", "get") if named => "go.mod",
            ("go", "mod") if matches!(at(1), "edit" | "init" | "tidy") => "go.mod",
            ("composer", "require" | "remove") if named => "composer.json",
            ("bundle", "add" | "remove") if named => "Gemfile",
            ("flutter" | "dart", "pub") if matches!(at(1), "add" | "remove") => "pubspec.yaml",
            _ => return None,
        };
        Some(self.values(DIRS).first().map_or(file.to_string(), |d| below(d, file)))
    }

    fn after_slash(&self, name: &str) -> Vec<String> {
        self.r.args.windows(2).filter(|p| p[0].text.eq_ignore_ascii_case(name)).map(|p| p[1].text.clone()).collect()
    }

    fn deletes(&mut self, files: &[String], below: bool) {
        for f in files {
            if let Some(e) = self.add(Role::Deletes, f) {
                e.below = below;
            } else if f.contains(['$', '%', UNKNOWN]) {
                self.somewhere(Role::Deletes);
            }
        }
    }

    fn moved(&mut self, from: &str) {
        if let Some(e) = self.add(Role::Moves, from) {
            e.below = true;
        }
    }

    fn removes(&mut self) {
        let r = self.r;
        let powershell = r.dialect == Dialect::PowerShell && self.name == "remove-item";
        let short_for = |w: &Word, full: &str, least: usize| !w.quoted && w.text.len() >= least && full.starts_with(&w.text.to_ascii_lowercase());
        if powershell && r.args.iter().any(|w| short_for(w, "-whatif", 3)) {
            return;
        }
        let recursive = matches!(self.name.as_str(), "rimraf" | "trash" | "trash-cli" | "del-cli" | "trash-put")
            || !powershell && (self.letter('r', "") || self.letter('R', ""))
            || self.flag(&["--recursive", "-rf", "-fr"])
            || r.args.iter().any(|w| short_for(w, "-recurse", 2) || self.slashes() && is_slash(&w.text) && w.text.to_ascii_lowercase().contains("/s"));
        let mut files = if powershell { self.cmdlet(&["include", "exclude", "filter"]) } else { self.plain(&["-n", "--iterations", "-s"]) };
        // Only some of what is in it.
        let only = [param(r, "include", 1), param(r, "filter", 2)].concat();
        if powershell && !only.is_empty() {
            files = files.iter().flat_map(|f| only.iter().map(|o| below(f.trim_end_matches(['*', '/', '\\']), &if recursive { format!("**/{o}") } else { o.clone() })).collect::<Vec<_>>()).collect();
        }
        files.extend(r.listed.iter().cloned());
        if files.is_empty() && self.flag(&["--help", "--version"]) {
            return;
        }
        if files.is_empty() || r.more {
            self.somewhere(Role::Deletes);
        }
        self.deletes(&files, recursive);
    }

    /// Where `cp`, `mv` and their like put each of `from`: into a folder, or
    /// under another name.
    /// `true`: into a folder.
    fn targets(&self, from: &[String], to: &str, folder: bool) -> (Vec<String>, bool) {
        let is_folder = folder || to.ends_with(['/', '\\']) || matches!(to, "." | "..") || !to.starts_with(r"\\") && file(to, self.r.dialect, self.base).is_some_and(|(p, _)| p.is_dir());
        if !is_folder {
            return (vec![to.to_string()], false);
        }
        let name = |f: &str| f.trim_end_matches(['/', '\\']).rsplit(['/', '\\']).next().unwrap_or("").to_string();
        let named = from.iter().flat_map(|f| match name(f).as_str() {
            // What lies in the folder; when that is not there, only that it
            // goes into this one.
            n @ ("." | ".." | "*" | "**" | "") => {
                let all = f.trim_end_matches(['/', '\\', '*']).to_string() + if n == ".." { "" } else { "/*" };
                let now = file(all.trim_end_matches("/./*").trim_end_matches("/*"), self.r.dialect, self.base).map(|(p, _)| there(&p.join("*"), true, false)).unwrap_or_default();
                if now.is_empty() { vec![to.to_string()] } else { now.iter().take(300).map(|p| below(to, &name(&p.to_string_lossy()))).collect() }
            }
            n => vec![below(to, n)],
        });
        (named.collect(), true)
    }

    fn moves(&mut self) {
        let r = self.r;
        let into = self.values(&["-t", "--target-directory"]);
        let named = param(r, "destination", 1);
        let mut files = if r.dialect == Dialect::PowerShell { self.cmdlet(&["include", "exclude", "filter"]) } else { self.plain(&["-t", "--target-directory", "-S", "--suffix"]) };
        files.splice(0..0, r.listed.iter().cloned());
        let (to, folder) = match into.first().or(named.first()) {
            Some(d) => {
                if let Some(i) = files.iter().rposition(|f| f == d) {
                    files.remove(i);
                }
                (d.clone(), !into.is_empty() || files.len() > 1)
            }
            None if files.len() > 1 => (files.pop().unwrap_or_default(), files.len() > 1),
            None => return self.all(Role::Moves, files),
        };
        for f in &files {
            self.moved(f);
        }
        // Move-Item stops at a file that is there, unless it is told to go on.
        let keeps = self.flag(&["-n", "--no-clobber", "-i"]) || r.dialect == Dialect::PowerShell && !r.args.iter().any(|w| !w.quoted && w.text.len() > 2 && "-force".starts_with(&w.text.to_ascii_lowercase()));
        let (to, into) = self.targets(&files, &to, folder);
        self.arrives(&to, !keeps, into);
    }

    /// The places things are moved to. `over`: onto what is there. `into`: a
    /// folder.
    fn arrives(&mut self, to: &[String], over: bool, into: bool) {
        for t in to {
            if let Some(e) = self.add(Role::Writes, t) {
                (e.moved_here, e.over) = (true, over);
                e.same_name = into && !e.path.is_dir();
            }
        }
    }

    fn copies(&mut self) {
        let r = self.r;
        let name = self.name.clone();
        // `rsync -t` keeps the times, `cp -i` and `rsync -P` take no value.
        let folder = if matches!(name.as_str(), "rsync" | "scp") { Vec::new() } else { self.values(&["-t", "--target-directory"]) };
        let into = [folder.clone(), param(r, "destination", 1)].concat();
        if name == "rsync" && (self.flag(&["--dry-run"]) || self.letter('n', "efBTM")) {
            return;
        }
        let valued: &[&str] = match name.as_str() {
            "scp" => &["-P", "-i", "-l", "-F", "-c", "-o", "-S", "-J", "-D", "-X"],
            "rsync" => &["-e", "--rsh", "-f", "--filter", "-B", "-T", "--temp-dir", "-M", "--exclude", "--include", "--exclude-from", "--include-from", "--files-from", "--port", "--info", "--debug", "--chmod", "--chown", "--log-file", "--bwlimit", "--partial-dir", "--backup-dir", "--suffix", "--max-size", "--min-size", "--timeout", "--link-dest", "--password-file", "--rsync-path"],
            "install" => &["-t", "--target-directory", "-S", "--suffix", "-m", "--mode", "-o", "--owner", "-g", "--group"],
            _ => &["-t", "--target-directory", "-S", "--suffix"],
        };
        let mut files = if r.dialect == Dialect::PowerShell && name == "copy-item" { self.cmdlet(&["include", "exclude", "filter", "tosession", "fromsession"]) } else { self.plain(valued) };
        files.splice(0..0, r.listed.iter().cloned());
        if name == "install" && self.flag(&["-d", "--directory"]) {
            for f in files {
                if let Some(e) = self.add(Role::Writes, &f) {
                    e.folder = true;
                }
            }
            return;
        }
        if name == "robocopy" {
            let (Some(from), Some(to)) = (files.first().cloned(), files.get(1).cloned()) else { return };
            // (`//MIR` in Git Bash, `-mir` works as well.)
            let has = |s: &str| r.args.iter().any(|w| w.text.starts_with(['/', '-']) && w.text.trim_start_matches(['/', '-']).eq_ignore_ascii_case(s));
            if has("mir") || has("purge") {
                self.deletes(std::slice::from_ref(&to), true);
            }
            if has("mov") || has("move") { self.moved(&from) } else { _ = self.add(Role::Reads, &from) }
            self.all(Role::Writes, [to]);
            return;
        }
        let (to, folder) = match into.first() {
            Some(d) => {
                if let Some(i) = files.iter().rposition(|f| f == d) {
                    files.remove(i);
                }
                (d.clone(), folder.len() == 1 || files.len() > 1)
            }
            None if files.len() > 1 => (files.pop().unwrap_or_default(), files.len() > 1),
            // `ln -s a/b`, `copy a\b`: here, under its own name.
            None if matches!(name.as_str(), "ln" | "copy" | "xcopy" | "copy-item") && !files.is_empty() => (".".to_string(), true),
            None => return,
        };
        // Another machine: `scp a.txt me@host:/tmp`.
        let remote = |p: &str| matches!(name.as_str(), "scp" | "rsync") && p.find(':').is_some_and(|i| i > 1);
        if name == "ln" {
            // A hard link: whoever writes to the one name changes the other.
            if !self.flag(&["-s", "--symbolic"]) && !self.letter('s', "tS") {
                self.maybe(files.clone());
            }
        } else {
            // `cp -l` makes hard links, too.
            if name == "cp" && (self.flag(&["--link"]) || self.letter('l', "tS")) {
                self.maybe(files.clone());
            }
            let from: Vec<String> = files.iter().filter(|f| !remote(f)).cloned().collect();
            if self.flag(&["--remove-source-files"]) { from.iter().for_each(|f| self.moved(f)) } else { self.all(Role::Reads, from) }
        }
        if remote(&to) {
            return;
        }
        if r.args.iter().any(|w| w.text.starts_with("--delete")) {
            self.deletes(std::slice::from_ref(&to), true);
        }
        if name == "rsync" {
            // `src/`: what lies in it, not the folder.
            files.iter_mut().filter(|f| f.ends_with('/')).for_each(|f| f.push('.'));
        }
        let empties = name == "cp" && files.iter().any(|f| f == "/dev/null");
        let (to, into) = self.targets(&files, &to, folder);
        for t in to {
            if let Some(e) = self.add(Role::Writes, &t) {
                e.emptied = empties;
                e.same_name = into && !e.path.is_dir();
            }
        }
    }

    /// What is fetched from the web and put into a file.
    fn fetches(&mut self) {
        let named = |u: &str| {
            let path = u.split_once("://").map_or(u, |(_, p)| p).split(['?', '#']).next().unwrap_or("");
            path.split_once('/').and_then(|(_, p)| p.rsplit('/').next()).filter(|n| !n.is_empty()).unwrap_or("index.html").to_string()
        };
        let wget = self.r.head.text.to_ascii_lowercase().contains("wget") && self.r.dialect == Dialect::Posix;
        let mut to = [param(self.r, "outfile", 2), param(self.r, "destination", 2)].concat();
        to.extend(if wget { self.values(&["-O", "--output-document"]) } else { self.values(&["-o", "--output"]) });
        let dir = if wget { self.values(&["-P", "--directory-prefix"]) } else { self.values(&["--output-dir", "-d", "--dir"]).into_iter().filter(|_| self.name == "aria2c" || self.flag(&["--output-dir"])).collect() };
        let urls: Vec<String> = self.r.args.iter().map(|w| w.text.clone()).filter(|t| t.contains("://")).collect();
        let by_name = wget && to.is_empty() && !self.flag(&["--spider"]) || self.letter('O', "oHdXuAebFTx") && !wget || self.flag(&["--remote-name", "--remote-name-all"]);
        if by_name {
            let here = dir.first().cloned().unwrap_or_else(|| ".".into());
            to.extend(urls.iter().map(|u| below(&here, &named(u))));
        } else if let Some(d) = dir.first() {
            to = to.iter().map(|t| below(d, t)).collect();
        }
        if !wget {
            to.extend(self.values(&["-c", "--cookie-jar", "-D", "--dump-header"]));
        }
        self.all(Role::Writes, to);
        // Files that are sent, and those that only prove who asks.
        let sent: Vec<String> = [self.values(&["-T", "--upload-file"]), self.values(&["-d", "--data", "--data-binary", "--data-raw", "-F", "--form", "--post-file"]).iter().filter_map(|v| v.split_once('@').map(|(_, f)| f.split(';').next().unwrap_or(f).to_string())).collect()].concat();
        self.all(Role::Reads, sent);
    }

    fn archives(&mut self) {
        let name = self.name.clone();
        let r = self.r;
        match name.as_str() {
            "tar" | "bsdtar" => {
                // `tar xzf a.tgz`: the letters come first, with or without a dash.
                let bare = r.args.first().map(|w| w.text.as_str()).filter(|t| !t.is_empty() && !t.starts_with('-') && t.chars().all(|c| c.is_ascii_alphabetic()));
                let bundles = || r.args.iter().filter(|w| !w.text.starts_with("--") && w.text != "-C").filter_map(|w| w.text.strip_prefix('-')).filter(|t| t.chars().all(|c| c.is_ascii_alphabetic())).collect::<String>();
                let letters = bare.map_or_else(bundles, str::to_string);
                let mode = |c: char, long: &str| letters.contains(c) || self.flag(&[long]);
                let dir = self.values(&["-C", "--directory"]).first().cloned().unwrap_or_else(|| ".".into());
                let mut files: Vec<String> = self.plain(&["-C", "--directory", "-f", "--file", "--exclude", "-X", "--transform"]);
                if bare.is_some() && !files.is_empty() {
                    files.remove(0);
                }
                let archive = self.values(&["-f", "--file"]).first().cloned().or_else(|| (letters.contains('f') && !files.is_empty()).then(|| files.remove(0)));
                files.retain(|f| Some(f) != archive.as_ref());
                if mode('x', "--extract") || mode('x', "--get") {
                    self.all(Role::Reads, archive);
                    self.unpacked(&dir);
                } else if mode('c', "--create") || letters.contains(['r', 'u', 'A']) {
                    self.all(Role::Writes, archive);
                    let files = self.in_their_folders(&files);
                    self.packed(&files, self.flag(&["--remove-files"]));
                } else {
                    self.all(Role::Reads, archive);
                }
            }
            "unzip" => {
                let archive = self.plain(&["-d", "-x", "-P"]).into_iter().take(1).collect::<Vec<_>>();
                self.all(Role::Reads, archive);
                if !(self.flag(&["-l", "-t", "-p", "-v", "-Z"]) || self.letter('l', "dxP") || self.letter('p', "dxP")) {
                    let dir = self.values(&["-d"]).first().cloned().unwrap_or_else(|| ".".into());
                    self.unpacked(&dir);
                }
            }
            "7z" | "7za" | "7zz" | "rar" | "unrar" => {
                let words = self.plain(&[]);
                let archive = words.get(1).cloned();
                match words.first().map(String::as_str) {
                    Some("x" | "e") => {
                        self.all(Role::Reads, archive);
                        // (`-o+` of unrar writes over what is there; its folder stands
                        // last, with a slash behind it.)
                        let last = words.get(2..).and_then(|w| w.last()).filter(|d| d.ends_with(['/', '\\']));
                        let dir = if name.ends_with("rar") { last.map(String::as_str) } else { r.args.iter().find_map(|w| w.text.strip_prefix("-o")) };
                        self.unpacked(dir.unwrap_or("."));
                    }
                    Some("a" | "u" | "d" | "rn") => {
                        self.all(Role::Writes, archive);
                        self.all(Role::Reads, words.into_iter().skip(2));
                    }
                    _ => self.all(Role::Reads, archive),
                }
            }
            "zip" => {
                let words = self.plain(&["-x", "-i", "-P", "-b"]);
                self.all(Role::Writes, words.first());
                self.packed(words.get(1..).unwrap_or(&[]), self.flag(&["-m", "--move"]));
            }
            "expand-archive" | "compress-archive" => {
                let to = param(r, "destinationpath", 1);
                let mut files = self.cmdlet(&["compressionlevel"]);
                files.retain(|f| !to.contains(f));
                let to = to.first().cloned().or_else(|| (files.len() > 1).then(|| files.pop().unwrap_or_default()));
                self.all(Role::Reads, &files);
                if name == "expand-archive" {
                    self.unpacked(&to.unwrap_or_else(|| files.first().and_then(|f| Path::new(f).file_stem().map(|s| s.to_string_lossy().into_owned())).unwrap_or_else(|| ".".into())));
                } else {
                    self.all(Role::Writes, to);
                }
            }
            // The file itself gives way to its other form.
            _ => {
                let files = self.plain(&["-S", "--suffix", "-T", "-o"]);
                let stays = self.flag(&["-k", "--keep", "-c", "--stdout", "-t", "--test", "-l", "--list"]) || self.letter('c', "S") || self.letter('k', "S") || name == "zstd" && !self.flag(&["--rm"]);
                self.all(if stays { Role::Reads } else { Role::Moves }, files);
            }
        }
    }

    /// The files tar is to pack, as they are seen from here: what stands behind
    /// `-C dir` lies in that folder, and so does the folder of the next `-C`.
    fn in_their_folders(&self, files: &[String]) -> Vec<String> {
        // (What is written whole, or begins with a value nobody knows, stays.)
        let seen = |dir: &Option<String>, name: &str| match dir {
            Some(d) if !name.starts_with(['/', '\\', '~', '$', '%']) && name.as_bytes().get(1) != Some(&b':') => below(d, name),
            _ => name.to_string(),
        };
        let (mut dir, mut out) = (None, Vec::new());
        let mut left = files.iter().peekable();
        let mut args = self.r.args.iter();
        while let Some(w) = args.next() {
            let t = w.text.as_str();
            let to = if matches!(t, "-C" | "--directory") { args.next().map(|v| (v, v.text.as_str())) } else { t.strip_prefix("--directory=").or_else(|| t.strip_prefix("-C")).map(|d| (w, d)) };
            if let Some((w, to)) = to {
                // (Behind a folder nobody knows they are taken for files of this one.)
                dir = Some(seen(&dir, to)).filter(|d| w.value().is_some() && file(d, self.r.dialect, self.base).is_some());
            } else if left.next_if(|f| f.as_str() == t).is_some() {
                out.push(seen(&dir, t));
            }
        }
        out.extend(left.cloned());
        out
    }

    /// Files that go into an archive; `gone`: they are deleted afterwards.
    fn packed(&mut self, files: &[String], gone: bool) {
        if gone { self.deletes(files, true) } else { self.all(Role::Reads, files) }
    }

    fn unpacked(&mut self, dir: &str) {
        self.add(Role::Unpacks, dir);
    }

    /// The files a patch names: `+++ b/src/a.rs`.
    fn patched(&self, patch: Option<&str>, dir: Option<&str>) -> Option<Vec<String>> {
        let text = match patch {
            Some(p) => {
                let (path, _) = file(p, self.r.dialect, self.base)?;
                let size = std::fs::metadata(&path).ok()?.len();
                (size < 4_000_000).then(|| std::fs::read(&path).ok())?.map(|b| String::from_utf8_lossy(&b).into_owned())?
            }
            None => self.r.stdin.clone()?,
        };
        let names = text.lines().filter_map(|l| l.strip_prefix("+++ ").or_else(|| l.strip_prefix("--- "))).map(|l| l.split('\t').next().unwrap_or(l).trim().to_string()).filter(|n| n != "/dev/null" && !n.is_empty());
        let mut out: Vec<String> = names.map(|n| n.strip_prefix("a/").or_else(|| n.strip_prefix("b/")).unwrap_or(&n).to_string()).map(|n| dir.map_or(n.clone(), |d| below(d, &n))).collect();
        out.sort();
        out.dedup();
        Some(out)
    }

    fn patches(&mut self) {
        if self.flag(&["--dry-run"]) {
            return;
        }
        let dir = self.values(&["-d", "--directory"]).first().cloned();
        let files = self.plain(&["-i", "--input", "-d", "--directory", "-p", "-o", "--output", "-F"]);
        if let Some(f) = files.first() {
            return self.all(Role::Writes, [f]);
        }
        let from = self.values(&["-i", "--input"]).first().cloned().or_else(|| self.r.reads.first().cloned());
        match self.patched(from.as_deref(), dir.as_deref()) {
            Some(files) => self.all(Role::Writes, files),
            None => self.somewhere(Role::Writes),
        }
    }

    fn git(&mut self) {
        let r = self.r;
        // `git -C folder`: its paths are seen from there.
        let dir = r.args.windows(2).find(|w| w[0].text == "-C").and_then(|w| file(&w[1].text, r.dialect, self.base)).map(|(p, _)| p);
        let base = dir.clone().or_else(|| self.base.map(Path::to_path_buf));
        let Some(at) = first_word(&r.args) else { return };
        let sub = r.args[at].text.to_lowercase();
        let run = Run { args: r.args[at + 1..].to_vec(), ..r.clone() };
        let mut t = Table { r: &run, name: "git".into(), base: base.as_deref(), out: Vec::new() };
        let here = base.clone().unwrap_or_default();
        let has = |o: &[&str]| run.args.iter().any(|w| !w.quoted && o.contains(&w.text.as_str()));
        let behind = |valued: &[&str]| -> (Vec<String>, Vec<String>) {
            // In front of `--` and behind it.
            let cut = run.args.iter().position(|w| w.text == "--");
            let texts = |ws: Vec<&Word>| ws.into_iter().map(|w| w.text.clone()).collect::<Vec<_>>();
            (texts(plain(&run.args[..cut.unwrap_or(run.args.len())], valued, false)), cut.map_or(Vec::new(), |c| texts(run.args[c + 1..].iter().collect())))
        };
        // Files Git changes by itself: it knows best which those are.
        let ask = |t: &mut Table, role: Role, paths: &[String], words: Vec<String>| {
            for p in if paths.is_empty() { vec![".".to_string()] } else { paths.to_vec() } {
                let folder = p.contains(['*', '?']) || file(&p, r.dialect, base.as_deref()).is_some_and(|(p, _)| p.is_dir());
                let Some(e) = t.add(role, if p.contains(['*', '?']) { "." } else { &p }) else { continue };
                if folder {
                    e.below = true;
                    e.only = Only::Git(here.clone(), words.iter().cloned().chain(["--".to_string(), p.clone()]).collect());
                }
            }
        };
        let words = |w: &[&str]| w.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        match sub.as_str() {
            "rm" => {
                let (a, b) = behind(&["--pathspec-from-file"]);
                if !has(&["--cached", "-n", "--dry-run"]) {
                    let deep = t.letter('r', "");
                    t.deletes(&[a, b].concat(), deep);
                }
            }
            "mv" => {
                let (a, b) = behind(&[]);
                let mut files = [a, b].concat();
                if let Some(to) = files.pop().filter(|_| !has(&["-n", "--dry-run"])) {
                    files.iter().for_each(|f| t.moved(f));
                    let folder = files.len() > 1;
                    let (to, into) = t.targets(&files, &to, folder);
                    t.arrives(&to, has(&["-f", "--force"]), into);
                }
            }
            "clean" if !has(&["-n", "--dry-run"]) && !t.letter('n', "e") => {
                let (a, b) = behind(&["-e", "--exclude"]);
                let options: Vec<String> = run.args.iter().take_while(|w| w.text != "--").filter(|w| w.text.starts_with('-') && !matches!(w.text.as_str(), "-f" | "--force" | "-i" | "-q")).map(|w| w.text.chars().filter(|c| w.text.starts_with("--") || !matches!(c, 'f' | 'i' | 'q')).collect::<String>()).filter(|t| t.len() > 1).collect();
                ask(&mut t, Role::Deletes, &[a, b].concat(), [words(&["clean", "-n"]), options].concat());
            }
            "restore" if !has(&["--staged", "-S"]) || has(&["--worktree", "-W"]) => {
                let from = t.values(&["-s", "--source"]).first().cloned();
                let (a, b) = behind(&["-s", "--source"]);
                ask(&mut t, Role::Writes, &[a, b].concat(), words(&["diff", "--name-only", "-z"]).into_iter().chain(from).collect());
            }
            "checkout" if has(&["-f", "--force"]) => ask(&mut t, Role::Writes, &[], words(&["diff", "--name-only", "-z", "HEAD"])),
            "checkout" => {
                let (mut a, mut b) = behind(&["-b", "-B", "--orphan", "--conflict"]);
                // `git checkout main` changes branches, `git checkout a.txt` a file.
                let divided = run.args.iter().any(|w| w.text == "--");
                let mut from = None;
                if divided {
                    from = a.pop();
                } else if !has(&["-b", "-B", "--orphan"]) {
                    let is_path = |p: &String| p == "." || p.contains(['*', '?']) || file(p, r.dialect, base.as_deref()).is_some_and(|(f, _)| f.exists());
                    if a.len() > 1 && !is_path(&a[0]) {
                        from = Some(a.remove(0));
                    }
                    b = a.into_iter().filter(|p| from.is_some() || is_path(p)).collect();
                }
                if !b.is_empty() {
                    ask(&mut t, Role::Writes, &b, words(&["diff", "--name-only", "-z"]).into_iter().chain(from).collect());
                }
            }
            "stash" => {
                let (a, b) = behind(&["-m", "--message", "--pathspec-from-file"]);
                if matches!(a.first().map(String::as_str), None | Some("push" | "save")) {
                    ask(&mut t, Role::Writes, &b, words(&["diff", "--name-only", "-z", "HEAD"]));
                    if has(&["-u", "--include-untracked", "-a", "--all"]) {
                        ask(&mut t, Role::Moves, &b, words(if has(&["-a", "--all"]) { &["clean", "-n", "-d", "-x"] } else { &["clean", "-n", "-d"] }));
                    }
                }
            }
            // What was not committed is lost; another commit's files come and go
            // as with `git switch`.
            "reset" if has(&["--hard", "--merge"]) => ask(&mut t, Role::Writes, &[], words(&["diff", "--name-only", "-z", "HEAD"])),
            "switch" if has(&["-f", "--force", "--discard-changes"]) => ask(&mut t, Role::Writes, &[], words(&["diff", "--name-only", "-z", "HEAD"])),
            "apply" | "am" if !has(&["--check", "--stat", "--numstat", "--summary", "--abort", "--skip", "--quit", "--cached"]) => {
                let (a, b) = behind(&["--directory", "-p", "-C", "--exclude", "--include"]);
                let files = [a, b].concat();
                let dir = t.values(&["--directory"]).first().cloned();
                let named: Option<Vec<Vec<String>>> = if files.is_empty() { t.patched(run.reads.first().map(String::as_str), dir.as_deref()).map(|n| vec![n]) } else { files.iter().map(|f| t.patched(Some(f), dir.as_deref())).collect() };
                match named {
                    Some(n) => t.all(Role::Writes, n.concat()),
                    None => t.somewhere(Role::Writes),
                }
            }
            // Another tree's files, laid over those that are here.
            "read-tree" if has(&["-u", "--reset"]) => {
                let tree = behind(&["--index-output", "--exclude-per-directory", "--prefix"]).0.pop();
                ask(&mut t, Role::Writes, &[], words(&["diff", "--name-only", "-z", "HEAD"]).into_iter().chain(tree).collect());
            }
            "checkout-index" => {
                let (a, b) = behind(&["--prefix", "--stage"]);
                let files = [a, b].concat();
                if files.is_empty() { ask(&mut t, Role::Writes, &[], words(&["diff", "--name-only", "-z"])) } else { t.all(Role::Writes, files) }
            }
            // Laid into the folder without a commit, a change like any other.
            "cherry-pick" | "revert" if has(&["-n", "--no-commit"]) => {
                for c in behind(&["-m", "--mainline", "-X", "--strategy", "--strategy-option"]).0 {
                    let of = if c.contains("..") { vec![c] } else { vec![format!("{c}^"), c] };
                    ask(&mut t, Role::Writes, &[], words(&["diff", "--name-only", "-z"]).into_iter().chain(of).collect());
                }
            }
            "clone" => {
                let (a, b) = behind(&["-b", "--branch", "--depth", "-o", "--origin", "-c", "--config", "--reference", "-j", "--jobs", "--filter"]);
                let given = [a, b].concat();
                let to = given.get(1).cloned().or_else(|| given.first().map(|u| u.trim_end_matches('/').trim_end_matches(".git").rsplit(['/', ':', '\\']).next().unwrap_or("").to_string()));
                t.all(Role::Unpacks, to);
            }
            "worktree" if run.args.first().is_some_and(|w| w.text == "add") => {
                let to = behind(&["-b", "-B", "--reason"]).0.get(1).cloned();
                t.all(Role::Unpacks, to);
            }
            // What they show of a file: `HEAD:.env`, `-- .env`.
            "show" | "diff" | "blame" | "annotate" | "cat-file" | "grep" | "log" => {
                let grep = sub == "grep";
                let (a, b) = behind(if grep { &["-e", "-f", "-A", "-B", "-C", "-m", "--max-depth"] } else { &["-L", "--format", "-S", "-G", "-O"] });
                let looks_for = usize::from(grep && !has(&["-e", "-f"]));
                let shown = a.iter().skip(looks_for).map(|p| p.split_once(':').filter(|(rev, _)| rev.len() != 1).map_or(p.clone(), |(_, f)| f.to_string())).chain(b);
                let content = sub != "log" || has(&["-p", "--patch", "-u"]);
                t.all(if content { Role::Reads } else { Role::Uses }, shown.collect::<Vec<_>>());
            }
            _ => {}
        }
        let out = std::mem::take(&mut t.out);
        self.out.extend(out);
    }

    /// A program that changes the files it looks after, when its words say so:
    /// which kinds, and whether it takes the whole folder when none is named.
    fn formats(&self) -> Option<(&'static [&'static str], bool)> {
        let has = |o: &[&str]| self.flag(o);
        let starts = |o: &str| self.r.args.iter().any(|w| w.text.starts_with(o));
        let sub = self.sub(&["--config", "-c", "--manifest-path"]);
        let writes: (&'static [&'static str], bool) = match self.name.as_str() {
            "prettier" | "oxfmt" | "prettierd" => return has(&["--write", "-w"]).then_some((WEB, false)),
            "eslint" | "eslint_d" | "tslint" | "oxlint" | "xo" | "standard" | "ts-standard" => return (has(&["--fix"])).then_some((JS, true)),
            "stylelint" => return has(&["--fix"]).then_some((STYLE, false)),
            "biome" | "rome" => return has(&["--write", "--fix", "--apply", "--apply-unsafe"]).then_some((WEB, true)),
            "jest" | "vitest" => return (has(&["-u", "--update", "--updateSnapshot"]) || starts("--update=")).then_some((SNAP, true)),
            "ava" | "playwright" => return (has(&["-u", "--update-snapshots"]) || starts("--update-snapshots=")).then_some((&["snap", "png", "txt", "yml"], true)),
            "pytest" | "py.test" => return (has(&["--snapshot-update", "--force-regen", "--inline-snapshot=fix"]) || starts("--inline-snapshot=")).then_some((&["py", "ambr", "snap", "json", "yml", "txt"], true)),
            "ruff" => return (sub == "format" && !has(&["--check", "--diff"]) || sub == "check" && has(&["--fix", "--fix-only", "--add-noqa"])).then_some((PY, true)),
            "black" | "blue" => return (!has(&["--check", "--diff", "--version", "--help", "-c"])).then_some((PY, false)),
            "isort" => return (!has(&["-c", "--check", "--check-only", "--diff", "--version"])).then_some((PY, false)),
            "pyupgrade" => (PY, false),
            "autopep8" | "yapf" | "autoflake" | "docformatter" => return has(&["-i", "--in-place"]).then_some((PY, false)),
            "gofmt" | "goimports" | "gofumpt" => return has(&["-w"]).then_some((GO, false)),
            "go" => return matches!(sub.as_str(), "fmt" | "fix").then_some((GO, true)),
            "rustfmt" => return (!has(&["--check", "--version"])).then_some((RS, false)),
            "cargo" => return (sub == "fmt" && !has(&["--check"]) || sub == "fix" || sub == "clippy" && has(&["--fix"])).then_some((RS, true)),
            "dotnet" => return (sub == "format" && !has(&["--verify-no-changes"]) || sub == "csharpier" && !has(&["--check"])).then_some((NET, true)),
            "csharpier" => return (!has(&["--check"]) && sub != "check").then_some((NET, false)),
            "clang-format" => return has(&["-i", "--i"]).then_some((C, false)),
            "google-java-format" => return has(&["-i", "-r", "--replace"]).then_some((&["java"], false)),
            "shfmt" => return has(&["-w"]).then_some((&["sh", "bash", "zsh"], false)),
            "terraform" | "tofu" => return (sub == "fmt" && !has(&["-check", "--check"])).then_some((&["tf", "tfvars", "hcl"], true)),
            "deno" => return (sub == "fmt" && !has(&["--check"]) || sub == "lint" && has(&["--fix"])).then_some((WEB, true)),
            "dart" | "flutter" => return (sub == "format" && !starts("--output=none") && !starts("-onone") || sub == "fix" && has(&["--apply"])).then_some((&["dart"], true)),
            "rubocop" | "standardrb" => return has(&["-a", "-A", "--autocorrect", "--auto-correct", "--autocorrect-all", "--fix", "-x"]).then_some((&["rb"], true)),
            "php-cs-fixer" => return (sub == "fix" && !has(&["--dry-run"])).then_some((&["php"], true)),
            "phpcbf" => (&["php"], false),
            "pint" | "rector" => return (!has(&["--test", "--dry-run", "-n"])).then_some((&["php"], true)),
            "sqlfluff" => return matches!(sub.as_str(), "fix" | "format").then_some((&["sql"], false)),
            "djlint" => return has(&["--reformat"]).then_some((&["html", "htm"], false)),
            "markdownlint" | "markdownlint-cli2" => return has(&["--fix", "-f"]).then_some((&["md"], false)),
            "mdformat" => return (!has(&["--check"])).then_some((&["md"], false)),
            "taplo" => return (matches!(sub.as_str(), "fmt" | "format") && !has(&["--check"])).then_some((&["toml"], true)),
            "stylua" => return (!has(&["--check"])).then_some((&["lua"], false)),
            "ktlint" => return has(&["-F", "--format"]).then_some((&["kt", "kts"], true)),
            "swiftformat" => return (!has(&["--lint", "--dryrun"])).then_some((&["swift"], false)),
            "mix" => return (sub == "format" && !has(&["--check-formatted"])).then_some((&["ex", "exs", "heex"], true)),
            "zig" => return (sub == "fmt" && !has(&["--check"])).then_some((&["zig"], false)),
            "jscodeshift" | "codemod" => return (!has(&["-d", "--dry"])).then_some((JS, false)),
            "ast-grep" | "sg" => return has(&["-U", "--update-all"]).then_some((&[], true)),
            "sd" | "fastmod" => (&[], false),
            "dos2unix" | "unix2dos" => (&[], false),
            // What starts another program says nothing of what that one does.
            "npm" | "pnpm" | "yarn" | "bun" | "npx" | "bunx" | "pnpx" | "make" | "gmake" | "just" | "task" | "git" | "gh" | "docker" | "docker-compose" | "podman" | "ssh" | "wsl" => return None,
            n if INTERPRETERS.contains(&n) || shell(n).is_some() => return None,
            "golangci-lint" => return has(&["--fix"]).then_some((GO, true)),
            "clang-tidy" => return has(&["--fix", "-fix", "--fix-errors", "-fix-errors"]).then_some((C, false)),
            "swiftlint" => return has(&["--fix", "--autocorrect"]).then_some((&["swift"], true)),
            "ansible-lint" => return (has(&["--fix"]) || starts("--fix=")).then_some((&["yml", "yaml"], true)),
            "tflint" => return has(&["--fix"]).then_some((&["tf", "tfvars", "hcl"], true)),
            "textlint" => return has(&["--fix"]).then_some((&["md", "txt"], false)),
            "dprint" => return (sub == "fmt").then_some((WEB, true)),
            // (It repairs unless it is told not to.)
            "vue-cli-service" => return (sub == "lint" && !has(&["--no-fix"])).then_some((JS, true)),
            "nx" if sub == "format:write" || sub == "format" && !has(&["--check"]) => return Some((WEB, true)),
            // `next lint --fix`, `nx run-many -t lint --fix`
            _ => return (has(&["--fix"]) && self.words().iter().any(|w| w.text.contains("lint"))).then_some((JS, true)),
        };
        Some(writes)
    }

    fn formatted(&mut self, kinds: &'static [&'static str], sweeps: bool) {
        const VALUED: &[&str] = &[
            "--config", "-c", "--ext", "--ignore-path", "--parser", "--plugin", "--manifest-path", "-p", "--package", "--edition", "--line-length", "-l", "--target-version", "--reporter", "--project", "-t", "--rule", "--select", "--ignore", "-m", "--style", "--dialect", "--exclude", "--extend-exclude", "--force-exclude", "--include",
            "--skip", "--skip-glob", "--extend-skip", "--ignore-pattern", "--config-path", "--rulesdir", "--output-file", "--cache-location",
        ];
        let subs = ["check", "format", "fmt", "fix", "lint", "run", "clippy", "test", "csharpier", "."];
        let mut files: Vec<String> = self.plain(VALUED);
        // (`prettier --write test`: a folder. Only these have subcommands.)
        const WITH_SUBS: &[&str] = &[
            "ruff", "biome", "rome", "cargo", "dotnet", "csharpier", "deno", "dart", "flutter", "terraform", "tofu", "taplo", "mix", "zig", "sqlfluff", "php-cs-fixer", "dprint", "nx", "golangci-lint", "buf", "gleam", "swift", "go", "npm", "pnpm", "yarn", "bun", "rustup", "cmake-format", "xo",
        ];
        if WITH_SUBS.contains(&self.name.as_str()) && files.first().is_some_and(|f| subs.contains(&f.to_lowercase().as_str()) && f != ".") {
            files.remove(0);
        }
        // `sd old new files`
        if matches!(self.name.as_str(), "sd" | "fastmod") {
            files = files.split_off(files.len().min(2));
        }
        // Cargo and dotnet name targets, not files, unless they look like some.
        if matches!(self.name.as_str(), "cargo" | "go") {
            files.retain(|f| f.contains(['/', '\\', '.']) && !f.contains("..."));
        }
        files.extend(self.r.listed.iter().cloned());
        // `--max-warnings 0`, `--profile black`: what is not there is not
        // changed, and what does not look like a file was none.
        let looks = files.iter().any(|f| f.contains(['/', '\\', '.', '*']));
        files.retain(|f| f.contains(['*', '?']) || file(f, self.r.dialect, self.base).is_some_and(|(p, some)| some || p.exists()));
        if files.is_empty() {
            if !sweeps || looks {
                return;
            }
            files.push(".".into());
        }
        for f in files {
            // `eslint "src/**/*.ts"`
            if let Some(e) = self.add(Role::Writes, &f) {
                e.below = true;
                if !kinds.is_empty() {
                    e.only = Only::Kinds(kinds);
                }
            }
        }
    }

    /// `python fix.py KeToan/so.csv`: the script is only run, what it does with
    /// the rest nobody knows.
    fn interprets(&mut self) {
        let r = self.r;
        let name = self.name.clone();
        // `node --test tests`, `python manage.py test tests`, `bash ci.sh tests`
        let words: Vec<String> = std::iter::once(&r.head).chain(&r.args).map(|w| w.text.clone()).collect();
        if super::check_commands::is_check(&words) {
            return self.uses();
        }
        // `bun install`, `deno task x`: no script.
        if matches!(name.as_str(), "deno" | "bun") && script_at(&name, &r.args).is_some_and(|(i, code)| !code && Path::new(&r.args[i].text).extension().is_none()) {
            return self.uses();
        }
        if let Some(w) = shell(&name).and_then(|_| script_of_shell(&name, &r.args)) {
            let at = r.args.iter().position(|x| std::ptr::eq(x, w)).unwrap_or(0);
            self.all(Role::Uses, [&w.text]);
            let rest: Vec<String> = r.args[at + 1..].iter().filter(|w| w.quoted || !w.text.starts_with('-')).map(|w| w.text.clone()).collect();
            return self.handed(rest);
        }
        if shell(&name).is_some() {
            return;
        }
        let Some(at) = script_at(&name, &r.args) else { return };
        if !at.1 {
            let script = r.args[at.0].text.clone();
            self.all(Role::Uses, [&script]);
            // `php vendor/bin/phpunit tests`, `node node_modules/eslint/bin/eslint.js .`
            let tool = launchers::program(&script);
            let tool = [".js", ".mjs", ".cjs", ".py", ".phar", ".rb"].iter().find_map(|e| tool.strip_suffix(e)).unwrap_or(&tool).to_string();
            if USES.contains(&tool.as_str()) {
                let run = Run { program: tool.clone(), head: Word::new(&tool), args: r.args[at.0 + 1..].to_vec(), writes: Vec::new(), reads: Vec::new(), ..r.clone() };
                self.out.extend(effects(&run, self.base));
                return;
            }
        }
        let rest = r.args.iter().skip(at.0 + 1).filter(|w| w.quoted || !w.text.starts_with('-')).map(|w| w.text.clone());
        // python gen.py --output=KeToan/so.csv
        let to = r.args.iter().skip(at.0 + 1).filter_map(|w| w.text.split_once('=')).filter(|(n, _)| matches!(*n, "--output" | "--out" | "--outfile" | "--out-file" | "--output-file" | "-o")).map(|(_, v)| v.to_string());
        self.handed(rest.collect());
        self.maybe(to.collect());
    }

    /// What stands behind a script on its line.
    fn handed(&mut self, words: Vec<String>) {
        let from = self.out.len();
        self.maybe(words);
        self.out[from..].iter_mut().for_each(|e| e.handed = true);
    }

    /// Words that may be files, for a program that may do anything with them.
    fn maybe(&mut self, words: Vec<String>) {
        // Text with blanks is a message, unless it is a path.
        self.all(Role::Maybe, words.into_iter().filter(|t| !t.contains(' ') || t.contains(['\\', '/'])).filter(|t| !t.contains('\n')));
    }

    fn shows(&mut self) {
        let r = self.r;
        let name = self.name.clone();
        let mut files = match name.as_str() {
            "get-content" | "select-string" | "import-csv" | "import-clixml" | "compare-object" | "format-hex" if self.r.dialect == Dialect::PowerShell => self.cmdlet(&["encoding", "totalcount", "tail", "head", "delimiter", "context", "header", "property"]),
            n => self.each(valued_by(n)),
        };
        // What it looks for stands first, unless an option brings it along.
        let given = match name.as_str() {
            "jq" | "yq" => self.flag(&["-f", "--from-file"]),
            "findstr" | "find" => r.args.iter().any(|w| w.text.get(..3).is_some_and(|t| t.eq_ignore_ascii_case("/c:") || t.eq_ignore_ascii_case("/g:"))),
            _ => !self.values(&["-e", "-f", "--regexp", "--file"]).is_empty() || self.flag(&["--files"]),
        };
        if matches!(name.as_str(), "findstr" | "find") {
            // `/c:"a b"` is an option in quotation marks, too.
            files.retain(|f| !is_slash(f));
        }
        if PATTERN_FIRST.contains(&name.as_str()) && !given {
            let (sought, paths) = (param(r, "pattern", 2), [param(r, "path", 2), param(r, "literalpath", 1)].concat());
            if !sought.is_empty() {
                files.retain(|f| !sought.contains(f));
            } else if let Some(i) = files.iter().position(|f| !paths.contains(f)) {
                files.remove(i);
            }
        }
        self.all(Role::Reads, files);
        let to = self.exact(if matches!(name.as_str(), "xsv" | "qsv" | "xmllint") { &["--output", "-o"] } else { &["--output"] });
        self.all(Role::Writes, to);
        // A cmdlet opens what is piped to it; `find … | head` shows only names.
        if self.whole() {
            self.all(Role::Reads, &r.listed);
        }
    }

    /// Its own options for a report still write.
    fn uses(&mut self) {
        let files = self.plain(&[]);
        self.all(Role::Uses, files);
        self.reports();
        self.output();
    }

    /// Where a build is told to put what it makes.
    fn output(&mut self) {
        let short: &[&str] = match self.name.as_str() {
            "go" if self.sub(&[]) == "build" => &["-o"],
            "rollup" => &["-o", "--file", "-d", "--dir"],
            "webpack" | "swc" => &["-o"],
            _ => &[],
        };
        let long: &[&str] = &["--outfile", "--outFile", "--outdir", "--outDir", "--out-dir", "--out-file", "--output-path", "--output-dir", "--dist-dir", "--distpath"];
        let to = self.exact(&[long, short].concat());
        self.all(Role::Writes, to);
    }

    fn reports(&mut self) {
        let to = self.values(&["--output-file", "--outputFile", "--junitxml", "--junit-xml", "--html", "--report", "--log-file", "--result-log"]);
        self.maybe(to);
    }

    fn launcher(&mut self) {
        let files = self.values(&["-e", "--env-file", "-f"]);
        self.all(Role::Uses, files.into_iter().filter(|f| f.contains('.')).collect::<Vec<_>>());
    }

    /// The arguments of a .NET method: `[IO.File]::WriteAllText('a', 'x')`.
    fn method(&mut self) {
        let r = self.r;
        let Some(m) = r.method.as_deref().map(str::to_ascii_lowercase) else { return };
        let args: Vec<String> = std::iter::once(&r.head).chain(&r.args).flat_map(given_to).collect();
        let name = m.rsplit(['.', ':']).next().unwrap_or("").to_string();
        let files = m.contains("file]") || m.contains("directory]") || m.contains("filesystem]");
        let first = args.first().cloned();
        // `Open('a.txt', 'Open', 'Read')`, `…, [IO.FileAccess]::Read)`: without
        // it .NET asks for writing as well.
        let only_reads = args.get(2).is_some_and(|a| a.rsplit(':').next().is_some_and(|w| w.trim().eq_ignore_ascii_case("read")));
        match name.as_str() {
            "delete" | "deletefile" | "deletedirectory" => self.deletes(&first.into_iter().collect::<Vec<_>>(), true),
            "move" | "replace" if files => {
                self.all(Role::Moves, first);
                self.arrives(args.get(1..2).unwrap_or(&[]), name == "replace", false);
            }
            // [IO.Compression.ZipFile]::CreateFromDirectory('data', 'data.zip')
            "copy" | "copyfile" | "createfromdirectory" if files => {
                self.all(Role::Reads, first);
                self.all(Role::Writes, args.get(1));
            }
            n if files && (n.starts_with("write") || n.starts_with("append") || n.starts_with("create") || n.starts_with("openwrite") || n.starts_with("set")) => {
                if let Some(e) = first.and_then(|f| self.add(Role::Writes, &f)) {
                    e.folder = n == "createdirectory";
                }
            }
            n if files && (n.starts_with("read") || n.starts_with("openread") || n.starts_with("opentext")) => self.all(Role::Reads, first),
            "open" if files => self.all(if only_reads { Role::Reads } else { Role::Maybe }, first),
            // $zip.ExtractToDirectory('out'); the static one is given the archive first.
            "extracttodirectory" => {
                let archive = m.contains("]::");
                self.all(Role::Reads, first.filter(|_| archive));
                self.all(Role::Unpacks, args.get(usize::from(archive)));
            }
            // New-Object IO.StreamWriter('a.txt'), [IO.StreamWriter]::new('a.txt')
            _ if m.contains("streamwriter") => self.all(Role::Writes, first),
            _ if m.contains("filestream") => self.all(if only_reads { Role::Reads } else { Role::Maybe }, first),
            "save" | "saveas" | "saveas2" | "savetofile" | "moveto" | "copyto" | "savecopyas" | "exportasfixedformat" | "writetofile" | "downloadfile" => self.all(Role::Writes, args.iter().filter(|a| !a.contains("://")).take(if name == "exportasfixedformat" { 2 } else { 1 })),
            _ => {}
        }
    }

    fn unknown(&mut self) {
        let r = self.r;
        const VALUED: &[&str] = &["-i", "--identity", "--identityfile", "--config", "-f", "-m", "--message", "-t", "--title", "-b", "--body", "--value", "-H", "--header", "-h", "--user-agent", "--data", "-d", "--env-file"];
        let to = [self.exact(&["--output", "--out", "--outfile", "--out-file", "--output-file"]), self.exact(&["-o"]).into_iter().filter(|t| t.contains(['.', '/', '\\'])).collect()].concat();
        self.all(Role::Writes, &to);
        let mut words = if r.dialect == Dialect::PowerShell && self.name.contains('-') && !r.head.text.contains(['.', '/', '\\']) { self.cmdlet(&["value", "encoding", "message", "delimiter", "inputobject", "title", "body"]) } else { self.plain(VALUED) };
        words.retain(|w| !to.contains(w));
        // (`python -m app.cli data.csv`: its text may be at hand, too.)
        self.handed(words);
        self.maybe(r.listed.clone());
        // It may change anything where it runs.
        self.somewhere(Role::Maybe);
    }
}

/// An argument of a method, as far as it can be told, without its type:
/// `[ref]"a.pdf"`.
fn given_to(w: &Word) -> Vec<String> {
    let bare = |t: String| t.strip_prefix('[').and_then(|r| r.split_once(']')).filter(|(n, r)| !r.is_empty() && n.chars().all(|c| c.is_ascii_alphanumeric() || c == '.')).map_or(t.clone(), |(_, r)| r.to_string());
    w.found().map_or_else(|| w.value().map(bare).into_iter().collect(), <[String]>::to_vec)
}

/// Files that stay open in a variable and are saved without their name:
/// `$wb = $excel.Workbooks.Open('gia.xlsx'); …; $wb.Save()`.
pub fn saved(runs: &[Run], cwd: Option<&Path>) -> Vec<Effect> {
    let last = |t: &str| t.rsplit('.').next().unwrap_or("").to_ascii_lowercase();
    let method = |r: &Run, names: &[&str]| r.method.as_deref().is_some_and(|m| m.starts_with('$') && names.contains(&last(m).as_str()));
    let saves = |r: &Run| r.head.text.starts_with('$') && r.head.text.contains('.') && last(&r.head.text) == "save" || method(r, &["close"]) && r.head.text.eq_ignore_ascii_case("$true");
    if !runs.iter().any(|r| r.dialect == Dialect::PowerShell && saves(r)) {
        return Vec::new();
    }
    let opened = runs.iter().filter(|r| method(r, &["open", "opennoreadonly"])).flat_map(|r| given_to(&r.head).into_iter().filter_map(|p| file(&p, r.dialect, r.cwd.as_deref().or(cwd))));
    opened.map(|(path, some)| Effect { role: Role::Writes, path, some, hidden: true, ..Default::default() }).collect()
}

/// Languages whose programs are run from their source.
pub const INTERPRETERS: &[&str] = &["python", "python3", "py", "pythonw", "pypy", "pypy3", "node", "nodejs", "deno", "bun", "ruby", "perl", "php", "tsx", "ts-node", "lua", "luajit", "rscript", "julia", "groovy", "cscript", "wscript", "osascript", "elixir", "jshell"];

/// The first word of a Git command line that is not an option of Git itself.
pub fn first_word(args: &[Word]) -> Option<usize> {
    let mut i = 0;
    while let Some(w) = args.get(i) {
        if !w.text.starts_with('-') {
            return Some(i);
        }
        i += if matches!(w.text.as_str(), "-C" | "-c" | "--git-dir" | "--work-tree" | "--namespace" | "--config-env") { 2 } else { 1 };
    }
    None
}

/// Where the script of an interpreter stands in its words, or its code (then
/// `true`): `-c`, `-e`. `None` when it reads its input, or a module runs.
pub fn script_at(name: &str, args: &[Word]) -> Option<(usize, bool)> {
    let python = name.starts_with("py");
    let mut i = usize::from(name == "tsx" && args.first().is_some_and(|w| w.text == "watch"));
    // deno run -A x.ts, bun run x.ts
    if matches!(name, "deno" | "bun") && args.first().is_some_and(|w| matches!(w.text.as_str(), "run" | "eval" | "serve")) {
        if args[0].text == "eval" {
            return (args.len() > 1).then_some((1, true));
        }
        i = 1;
    }
    while let Some(w) = args.get(i) {
        let t = w.text.as_str();
        if t == "-" || python && t == "-m" {
            return None;
        }
        if w.quoted && !t.starts_with('-') || !t.starts_with('-') {
            return Some((i, false));
        }
        let code = match name {
            _ if python => t == "-c" || !t.starts_with("--") && t.ends_with('c') && t.len() <= 4,
            "node" | "nodejs" | "bun" | "tsx" | "ts-node" => matches!(t, "-e" | "--eval" | "-p" | "--print" | "-pe"),
            "php" => t == "-r",
            "ruby" | "lua" | "luajit" | "rscript" | "julia" | "elixir" | "osascript" | "groovy" => matches!(t, "-e" | "-E" | "--eval"),
            // perl -pi -e '…' file
            "perl" => !t.starts_with("--") && t[1..].chars().take_while(|c| !matches!(c, 'M' | 'I' | 'm' | 'F')).any(|c| matches!(c, 'e' | 'E')),
            _ => false,
        };
        if code {
            return (i + 1 < args.len()).then_some((i + 1, true));
        }
        let valued = match name {
            _ if python => matches!(t, "-X" | "-W" | "--check-hash-based-pycs"),
            "node" | "nodejs" | "tsx" | "ts-node" | "bun" => matches!(t, "-r" | "--require" | "--import" | "--loader" | "--experimental-loader" | "--env-file" | "--env-file-if-exists" | "--conditions" | "-C" | "--project" | "-P" | "--tsconfig" | "--cwd" | "--input-type" | "--stack-trace-limit" | "--preload" | "-O"),
            "deno" => matches!(t, "--config" | "-c" | "--import-map" | "--env-file" | "--cert" | "--lock"),
            "php" => matches!(t, "-d" | "-c" | "-z" | "-S" | "-t"),
            "ruby" => matches!(t, "-I" | "-r"),
            "perl" => matches!(t, "-I"),
            _ => false,
        };
        i += if valued { 2 } else { 1 };
    }
    None
}

/// Whether an interpreter only looks if its script can be read, and runs
/// nothing of it: `bash -n a.sh`, `node --check a.js`, `php -l a.php`.
pub fn only_checks(name: &str, args: &[Word]) -> bool {
    args.iter().take_while(|w| !w.quoted && w.text.starts_with('-')).any(|w| match name {
        "bash" | "sh" | "zsh" | "dash" | "ksh" | "ash" => !w.text.starts_with("--") && w.text.contains('n'),
        "node" | "nodejs" => matches!(w.text.as_str(), "-c" | "--check"),
        "ruby" | "perl" => w.text == "-c",
        "php" => matches!(w.text.as_str(), "-l" | "--syntax-check"),
        _ => false,
    })
}

/// Whether what this program does with its words is known here: `retry git
/// push` runs them, for all that is known, `man git push` does not.
pub fn knows(name: &str) -> bool {
    const TELL: &[&str] = &["man", "tldr", "help", "info", "whatis", "apropos", "cheat", "hub", "git", "gcc", "clang"];
    [SHOWS, USES, NO_FILES, INTERPRETERS, TELL].iter().any(|l| l.contains(&name)) || looks_only(name) || shell(name).is_some()
}

/// Cmdlets that only look, by their verb.
fn looks_only(name: &str) -> bool {
    name.split_once('-').is_some_and(|(verb, noun)| noun.chars().all(|c| c.is_ascii_alphanumeric()) && matches!(verb, "get" | "test" | "measure" | "select" | "sort" | "where" | "format" | "compare" | "find" | "show" | "write" | "convertto" | "convertfrom" | "resolve" | "wait" | "group" | "read" | "ping"))
}

#[cfg(test)]
mod tests {
    use super::super::command_runs::runs;
    use super::*;

    /// A folder with next to nothing in it: formatters change what is there.
    fn here() -> PathBuf {
        let top = std::env::temp_dir().join("puni-table");
        std::fs::create_dir_all(top.join("src")).unwrap();
        for f in ["a.ts", "a.go"] {
            std::fs::write(top.join(f), "").unwrap();
        }
        top
    }

    /// What a line does to files, one word each: `W a.txt`. What it only uses
    /// and what is not certain are left out.
    fn done(cmd: &str, d: Dialect) -> Vec<String> {
        let top = here();
        let here = top.as_path();
        let all = runs(cmd, d, Some(here));
        let mut out: Vec<String> = all
            .iter()
            .flat_map(|r| effects(r, Some(here)))
            .filter(|e| e.role != Role::Uses && !(e.some && e.path == here && e.role == Role::Maybe))
            .map(|e| {
                let letter = match e.role {
                    Role::Reads => "R",
                    Role::Uses => "U",
                    Role::Writes => "W",
                    Role::Unpacks => "X",
                    Role::Deletes => "D",
                    Role::Moves => "M",
                    Role::Rights => "r",
                    Role::Maybe => "?",
                };
                let p = e.path.strip_prefix(here).unwrap_or(&e.path).to_string_lossy().replace('\\', "/");
                format!("{letter} {}", if p.is_empty() { "." } else { &p })
            })
            .collect();
        out.sort();
        out.dedup();
        out
    }

    #[track_caller]
    fn is(d: Dialect, table: &[(&str, &str)]) {
        let wrong: Vec<String> = table.iter().filter(|(c, want)| done(c, d).join(", ") != *want).map(|(c, want)| format!("{c:?}\n   is {:?}\n  not {want:?}", done(c, d).join(", "))).collect();
        assert!(wrong.is_empty(), "{}", wrong.join("\n"));
    }

    #[test]
    fn who_writes_what() {
        is(
            Dialect::Posix,
            &[
                ("sed -i s/a/b/ a.txt b.txt", "W a.txt, W b.txt"), ("sed -n 1,5p a.txt", "R a.txt"), ("sed -i.bak -e s/a/b/ a.txt", "W a.txt"), ("sed -i -E 's/a/b/' a.txt", "W a.txt"), ("sed -E 's/a/b/' a.txt", "R a.txt"), ("sed -i -re 's/a/b/' a.txt", "W a.txt"), ("sed -ie 's/a/b/' a.txt", "W a.txt"), ("sed -i '' 's/a/b/' a.txt", "W a.txt"), ("sed '' a.txt", "R a.txt"),
                ("perl -pi -e 's/a/b/' a.txt", "W a.txt"), ("perl -0777pi -e 's/a/b/' a.txt", "W a.txt"), ("perl -i -lpe 's/a/b/' a.txt", "W a.txt"), ("perl -i fix.pl a.txt", "W a.txt"), ("perl -ne 'print if /i/' a.txt", "? a.txt"), ("echo x | tee -a a.txt b.txt", "W a.txt, W b.txt"), ("truncate -s 0 a.txt", "W a.txt"), ("dd if=a.txt of=b.txt bs=1", "R a.txt, W b.txt"),
                ("cp a.txt b.txt", "R a.txt, W b.txt"), ("cp -t out a.txt b.txt", "R a.txt, R b.txt, W out/a.txt, W out/b.txt"), ("cp -i a.txt b.txt", "R a.txt, W b.txt"), ("cp -l a.txt b.txt", "? a.txt, R a.txt, W b.txt"), ("ln a.txt b.txt", "? a.txt, W b.txt"), ("ln -sf a.txt b.txt", "W b.txt"), ("robocopy src out //MIR //NFL", "D out, R src, W out"), ("robocopy src out //E", "R src, W out"), ("rsync -t -P a.txt b.txt", "R a.txt, W b.txt"), ("rsync -avn a.txt b.txt", ""), ("scp -P 22 a.txt me@h:/x", "R a.txt"), ("install -m644 -oroot a.txt b.txt", "R a.txt, W b.txt"), ("cp -r src/ backup/", "R src, W backup/src"), ("mv a.txt b.txt", "M a.txt, W b.txt"), ("install -m 644 a.txt b.txt", "R a.txt, W b.txt"), ("ln -s a.txt b.txt", "W b.txt"),
                ("rm -rf data x.txt", "D data, D x.txt"), ("rmdir data", "D data"), ("npx rimraf dist", "D dist"), ("touch a.txt", "W a.txt"), ("mkdir -p a/b", "W a/b"), ("curl -sSLo a.zip https://x.y/z", "W a.zip"), ("curl -O https://x.y/z.zip?a=1", "W z.zip"), ("curl https://x.y/z", ""), ("curl -#Lo a.zip https://x.y/z", "W a.zip"), ("curl -HContent-Type:application/json -uroot:x -XPOST https://x.y/z", ""), ("curl -c a.txt -D b.txt https://x.y/z", "W a.txt, W b.txt"), ("wget https://x.y/z.zip", "W z.zip"), ("wget -qO- https://x.y", ""),
                ("curl -F file=@a.txt https://x.y", "R a.txt"), ("tar xzf a.tgz -C out", "R a.tgz, X out"), ("tar -czf a.tgz src", "R src, W a.tgz"), ("tar tf a.tgz", "R a.tgz"), ("tar czf a.tgz src --remove-files", "D src, W a.tgz"), ("tar czf a.tgz -C web .", "R web, W a.tgz"), ("tar -C web -czf a.tgz src b.txt", "R web/b.txt, R web/src, W a.tgz"), ("tar -czf a.tgz x.txt -C web src -C ../lib b.txt", "R lib/b.txt, R web/src, R x.txt, W a.tgz"), ("tar --directory=web -czf a.tgz ./src", "R web/src, W a.tgz"), ("tar czf a.tgz -C \"$(x)\" src", "R src, W a.tgz"), ("tar czf a.tgz -C $X src", "R src, W a.tgz"), ("tar $(cat a.txt)", "R a.txt"), ("zip -m a.zip b.txt", "D b.txt, W a.zip"), ("xlsx2csv a.xlsx", "R a.xlsx"), ("xlsx2csv a.xlsx b.csv", "R a.xlsx, W b.csv"), ("npx tsc --init", "W tsconfig.json"), ("npx tsc --noEmit", ""), ("rm --help", ""), ("unzip -o a.zip -d out", "R a.zip, X out"), ("unzip -l a.zip", "R a.zip"), ("zip -r a.zip src", "R src, W a.zip"), ("7z x a.7z -oout", "R a.7z, X out"), ("gzip a.txt", "M a.txt"),
                ("tar -C out -xf a.tgz", "R a.tgz, X out"), ("tar --extract --file=a.tgz --directory=out", "R a.tgz, X out"), ("curl -s https://x.y/a.tgz | tar -xz -C out", "X out"), ("unzip a.zip", "R a.zip, X ."), ("7z e -y -oout a.zip", "R a.zip, X out"), ("7z x a.7z", "R a.7z, X ."), ("unrar x -o+ a.rar out/", "R a.rar, X out"), ("unrar x a.rar", "R a.rar, X ."), ("python -m zipfile -e a.zip out", "R a.zip, X out"), ("python3 -m tarfile -e a.tar", "R a.tar, X ."),
                ("gzip -k a.txt", "R a.txt"),
                ("git rm a.txt", "D a.txt"), ("git rm --cached a.txt", ""), ("git mv a.txt b.txt", "M a.txt, W b.txt"), ("git -C web rm a.txt", "D web/a.txt"), ("git add a.txt && git commit -m a.txt", ""), ("git checkout main", ""), ("git checkout HEAD~1 -- a.txt", "W a.txt"), ("git show HEAD:a.txt", "R a.txt"), ("git grep -n x a.txt", "R a.txt"), ("git grep -e x a.txt", "R a.txt"), ("git blame -e a.txt", "R a.txt"), ("git clone https://x.y/repo.git", "X repo"), ("git checkout-index -f a.txt", "W a.txt"), ("git checkout-index -f -a", "W ."), ("git read-tree -u -m HEAD~1", "W ."), ("git read-tree HEAD", ""), ("git cherry-pick -n HEAD~1", "W ."), ("git cherry-pick HEAD~1", ""), ("git revert -n HEAD", "W ."),
                ("sort -o a.txt a.txt", "R a.txt, W a.txt"), ("uniq a.txt b.txt", "R a.txt, W b.txt"), ("uniq -c a.txt b.txt", "R a.txt, W b.txt"), ("pdftotext -enc UTF-8 a.pdf b.txt", "R a.pdf, W b.txt"), ("certutil -decode a.txt b.txt", "R a.txt, W b.txt"), ("certutil -hashfile a.txt SHA256", ""), ("pandoc a.md -o a.docx", "R a.md, W a.docx"), ("pandoc -s a.md -tdocx -o a.docx", "R a.md, W a.docx"), ("iconv -f utf-16 -t utf-8 a.txt > b.txt", "R a.txt, R utf-16, R utf-8, W b.txt"), ("ffmpeg -i a.mp4 -vf scale=1 b.mp4", "R a.mp4, W b.mp4"), ("soffice --headless --convert-to pdf a.docx", "R a.docx, W a.pdf"), ("soffice a.docx", ""), ("ssh-keygen -t rsa -f key", "W key"), ("openssl req -x509 -newkey rsa -keyout a.pem -out b.pem", "W a.pem, W b.pem"),
                ("awk '{print > \"b.txt\"}' a.txt", "R a.txt, W b.txt"), ("yq '.a' a.yaml", "R a.yaml"), ("yq -i '.a = 1' a.yaml", "W a.yaml"), ("yq eval -i '.a = 1' a.yaml", "W a.yaml"), ("jq . a.json | sponge a.json", "R a.json, W a.json"), ("exiftool a.jpg", ""), ("exiftool -all= a.jpg", "W a.jpg"),
                ("cat -n a.txt", "R a.txt"), ("head -n 5 a.txt", "R a.txt"), ("tail -f a.txt", "R a.txt"), ("grep '' a.txt", "R a.txt"), ("grep -n x a.txt", "R a.txt"), ("grep -ne x a.txt", "R a.txt, R x"), ("grep -c \"$X\" a.txt", "R a.txt"), ("grep $(x) a.txt", "R a.txt"), ("jq '' a.json", "R a.json"), ("od -c a.txt", "R a.txt"), ("diff -w a.txt b.txt", "R a.txt, R b.txt"), ("cut -d= -f2 -s a.txt", "R a.txt"), ("ls | tail -n 5 | cut -d ' ' -f 1 | grep -v x", ""),
                ("aws s3 cp a.csv s3://b/x", "R a.csv, R cp, R s3"), ("aws s3 sync s3://b/x a", "R s3, R sync, W a"), ("aws lambda invoke --function-name f a.json", "? a.json, ? f, ? invoke, ? lambda"), ("rclone copy a kho:c", "R a, R copy"), ("aws s3 sync s3://b/x a --delete", "D a, R s3, R sync, W a"), ("aws s3 sync a s3://b/x --delete", "R a, R s3, R sync"), ("rclone sync --transfers 8 a kho:c", "R a, R sync"), ("rclone sync kho:c a -P", "D a, R sync, W a"), ("rclone sync a b", "D b, R a, R sync, W b"), ("rclone bisync a kho:c", "D a, R a, R bisync"), ("rclone purge a", "D a"), ("rclone delete kho:c", ""), ("rclone purge a --dry-run", "? a, ? purge"),
                // The values of options, also of those that are in no list.
                ("rclone sync --retries-sleep 10s a kho:c", "R a, R sync"), ("rclone bisync a kho:c --compare size,modtime", "D a, R a, R bisync"), ("rclone sync --x-y 8 a kho:c", "R a, R sync"), ("rclone sync --progress a kho:c --x-y 8", "R a, R sync"), ("rclone sync --x-y 8 kho:c a -P", "D a, R sync, W a"), ("rclone --x-y b.json sync a kho:c", "R a, R sync"), ("rclone copy kho:c a --x-y 8", "R copy, W a"),
                ("rclone copy purge kho:c", "R copy, R purge"), ("aws s3 sync --content-encoding gzip a s3://b/x --delete", "R a, R s3, R sync"), ("aws s3 sync --delete a s3://b/x --x-y gzip", "R a, R s3, R sync"), ("gsutil -m cp --x-y a b c.csv gs://x", "R a, R b, R c.csv, R cp"),
                ("gcc -Ifoo a.c -o a.exe", "W a.exe"), ("cc -c a.c", ""), ("gcc a.c", "W a.exe"), ("gcc --version", ""), ("rustc src/main.rs", "W main.exe"), ("rustc --explain E0502", ""), ("rustc --crate-type lib a.rs", ""), ("rustc -C opt-level=3 a.rs -o b.exe", "W b.exe"), ("golangci-lint run --fix", "W ."), ("npx vue-cli-service lint", "W ."), ("npx vue-cli-service lint --no-fix", "? lint"), ("npx nx format:write", "W ."), ("npx nx format:check", ""), ("go build -o a.exe ./cmd", "W a.exe"), ("go build ./...", ""), ("go test -o x ./...", ""), ("npx esbuild a.ts --bundle --outfile=b.js", "W b.js"), ("npx tsc -p a.json --outDir out", "W out"), ("npx vite build --outDir out", "W out"), ("next lint --fix", "W ."), ("npx nx run-many -t lint --fix", "W ."), ("npm run lint --fix", ""), ("parallel rm ::: a.txt", "D a.txt"), ("python -m json.tool a.json", "R a.json"), ("python -m json.tool a.json b.json", "R a.json, W b.json"), ("cat a.txt > b.txt 2> err.txt", "R a.txt, W b.txt, W err.txt"), ("grep x a.txt < b.txt", "R a.txt, R b.txt"), ("find data -name '*.log' -delete", "D data/**/*.log"), ("find data -name '*.log' | xargs rm", "D data/**/*.log"), ("rsync -a --delete src/ out/", "D out, R src, W out"), ("scp a.txt me@h:/x", "R a.txt"), ("scp me@h:/x/a.txt .", "W a.txt"),
                ("chmod +x a.sh", "r a.sh"), ("icacls a.txt /grant Everyone:F", "? a.txt"), ("chown me a.txt", "? a.txt"), ("npm install lodash", "W package.json"), ("npm install", ""), ("npm --prefix web i lodash", "W web/package.json"), ("cargo add serde", "W Cargo.toml"), ("pipenv install --dev pytest", "W Pipfile"), ("pipenv install", ""), ("pipenv run pytest", ""), ("npx create-vite app", "X app"), ("npm create vite@latest app -- --template react", "X app"), ("mytool a.txt --out b.txt", "? a.txt, W b.txt"), ("python fix.py a.csv", "? a.csv"), ("./gen.sh a.csv", "? a.csv"), ("rm $X", "D ."), ("rm data/$X", "D data/*"),
            ],
        );
        is(
            Dialect::PowerShell,
            &[
                ("Set-Content -Path a.txt -Value 'b.txt'", "W a.txt"), ("'x' | Out-File -FilePath a.txt -Append", "W a.txt"), ("Get-Content a.txt | Set-Content b.txt", "R a.txt, W b.txt"), ("Copy-Item a.txt -Destination out\\b.txt -Force", "R a.txt, W out/b.txt"), ("Move-Item -Path a.txt -Destination b.txt", "M a.txt, W b.txt"), ("Rename-Item a.txt b.txt", "M a.txt, W b.txt"),
                ("New-Item -ItemType File -Path a.txt -Force", "W a.txt"), ("New-Item -Path web -Name a.txt", "W web/a.txt"), ("Remove-Item a.txt, b.txt -Force -ErrorAction SilentlyContinue", "D a.txt, D b.txt"), ("Remove-Item data -Recurse -WhatIf", ""), ("Remove-Item Env:X", ""), ("Get-ChildItem data -Filter *.log | Remove-Item", "D data/*.log"), ("gci data -r | % { ri $_.FullName }", "D data/**"),
                ("Invoke-WebRequest https://x.y/a -OutFile a.zip", "W a.zip"), ("curl https://x.y/a -OutFile a.zip", "W a.zip"), ("iwr -Uri https://x.y/a -o a.zip", "W a.zip"), ("curl.exe -sSLo a.zip https://x.y/z", "W a.zip"), ("Expand-Archive a.zip -DestinationPath out", "R a.zip, X out"), ("Expand-Archive -Path a.zip out -Force", "R a.zip, X out"), ("7z.exe x a.7z -oout -y", "R a.7z, X out"), ("[IO.Compression.ZipFile]::ExtractToDirectory('a.zip', 'out')", "R a.zip, X out"), ("$z.ExtractToDirectory('out')", "X out"), ("Compress-Archive src -DestinationPath a.zip", "R src, W a.zip"), ("[IO.File]::WriteAllText('a.txt', 'b.txt')", "W a.txt"), ("[System.IO.File]::Move('a.txt','b.txt')", "M a.txt, W b.txt"),
                ("[IO.File]::Open('a.txt', 'Open', 'Read')", "R a.txt"), ("[IO.File]::Open('a.txt', 'Open')", "? a.txt"), ("[System.IO.File]::Open('a.txt', [IO.FileMode]::Open, [IO.FileAccess]::Read, [IO.FileShare]::ReadWrite)", "R a.txt"), ("[IO.File]::Open('a.txt', 'Open', 'ReadWrite')", "? a.txt"),
                ("[IO.Compression.ZipFile]::CreateFromDirectory('src', 'b.zip')", "R src, W b.zip"), ("Import-Csv a.csv | Export-Csv b.csv -NoTypeInformation", "R a.csv, W b.csv"), ("Clear-Content a.txt", "W a.txt"),
                ("Start-Process notepad a.txt", ""), ("Get-ChildItem | Where-Object { $_.Length -gt 1 }", ""), ("$x.Count; (Get-Item a.txt).Length", ""), ("Tee-Object -FilePath a.txt", "W a.txt"), ("gci *.txt | Rename-Item -NewName { $_.Name -replace 'a','b' }", "M *.txt"), ("$w = New-Object System.IO.StreamWriter('a.txt'); $w.WriteLine('x')", "W a.txt"), ("$w = [IO.StreamWriter]::new('a.txt')", "W a.txt"), ("$d.SaveAs([ref]'a.pdf', [ref]17)", "W a.pdf"), ("robocopy src out /MIR", "D out, R src, W out"),
            ],
        );
        is(Dialect::Cmd, &[("del /q a.txt", "D a.txt"), ("copy a.txt b.txt", "R a.txt, W b.txt"), ("move /y a.txt b.txt", "M a.txt, W b.txt"), ("ren a.txt b.txt", "M a.txt, W b.txt"), ("rd /s /q data", "D data"), ("echo x> a.txt", "W a.txt"), ("type a.txt > b.txt", "R a.txt, W b.txt"), ("echo x > a.txt::$DATA", "W a.txt"), ("for %f in (*.log a.txt) do del \"%f\"", "D *.log, D a.txt"), ("for %%f in (*.xlsx) do (\r\n  copy a.txt %%~nf.csv\r\n  del %%~ff\r\n)", "D *.xlsx, R a.txt, W *.xlsx.csv"), ("for /r data %f in (*.tmp) do @del /q %f", "D data/**/*.tmp"), ("forfiles /p data /s /m *.log /d -30 /c \"cmd /c del @path\"", "D data/**/*.log"), ("takeown /f data /r", "? data")]);
    }

    #[test]
    fn what_is_saved_without_its_name() {
        let saves = |c: &str| saved(&runs(c, Dialect::PowerShell, None), Some(Path::new(r"C:\p"))).iter().map(|e| e.path.display().to_string()).collect::<Vec<_>>();
        assert_eq!(saves(r"$x = New-Object -ComObject Excel.Application; $wb = $x.Workbooks.Open('C:\p\gia.xlsx'); $wb.Sheets.Item(1).Cells.Item(1,1).Value2 = 5; $wb.Save(); $wb.Close()"), [r"C:\p\gia.xlsx"]);
        assert_eq!(saves(r"$p = 'gia.xlsx'; $wb = $x.Workbooks.Open($p); $wb.Close($true)"), [r"C:\p\gia.xlsx"]);
        assert!(saves(r"$wb = $x.Workbooks.Open('gia.xlsx'); $wb.Sheets.Item(1).Name; $wb.Close($false)").is_empty() && saves("$form.Save()").is_empty());
    }

    #[test]
    fn who_only_works_with_its_files() {
        for c in [
            "pytest tests/a.py -q", "npx vitest run src/a.test.ts", "node --test tests/a.js", "mypy src", "npx eslint src", "npx prettier --check .", "black --check src", "gofmt -l .", "rustfmt --check a.rs", "npx tsc -p a.json", "cargo build --manifest-path a/Cargo.toml", "docker compose --env-file .env up", "uvicorn app:app --env-file .env", "source .env",
            "node server.js", "python app.py", "bash run.sh", "npm run build -- --mode x", "make -C web build", "explorer .", "code a.txt", "notepad a.txt", "ls -la a.txt", "test -f a.txt", "wc -l a.txt"  , "psql -f a.sql db", "ssh -i key me@h", "npx serve dist", "docker build -t x .", "echo a.txt > /dev/null", "php vendor/bin/phpunit tests", "./gradlew test", "docker run --rm -v a:/b x rm -rf /b", "ssh h rm a.txt", "tsx watch src/a.ts",
        ] {
            assert_eq!(done(c, Dialect::Posix), Vec::<String>::new(), "{c}");
        }
        // The same programs, told to write.
        for (c, want) in [("npx eslint --fix src", "W src"), ("npx prettier --write a.ts", "W a.ts"), ("black src", "W src"), ("ruff check --fix", "W ."), ("ruff format src", "W src"), ("gofmt -w a.go", "W a.go"), ("cargo fmt", "W ."), ("npx vitest -u", "W ."), ("npx biome check --write src", "W src"), ("terraform fmt", "W ."), ("dotnet format", "W ."), ("npx eslint --fix src --max-warnings 0", "W src"), ("npx eslint --fix --max-warnings 0", "W ."), ("isort --profile black src", "W src"), ("black src --exclude tests", "W src")] {
            assert_eq!(done(c, Dialect::Posix), [want], "{c}");
        }
        assert_eq!(done("npx prettier --write gone.ts", Dialect::Posix), Vec::<String>::new());
    }

    #[test]
    fn what_goes_into_a_file_is_known() {
        let put = |c: &str, d: Dialect| runs(c, d, Some(Path::new(r"C:\p"))).iter().flat_map(|r| written(r, None)).map(|(p, t, a)| (p.file_name().unwrap().to_string_lossy().into_owned(), t, a)).collect::<Vec<_>>();
        let text = |f: &str, t: &str, a: bool| vec![(f.to_string(), Put::Text(t.into()), a)];
        let (x, p) = (Dialect::Posix, Dialect::PowerShell);
        assert_eq!(put("cat > a.sh <<'EOF'\ngit push\nls\nEOF", x), text("a.sh", "git push\nls", false));
        assert_eq!(put("echo 'git push' >> a.sh", x), text("a.sh", "git push", true));
        assert_eq!(put("printf '%s\\n' '#!/bin/sh' ls > a.sh", x), text("a.sh", "#!/bin/sh\nls\n", false));
        assert_eq!(put("echo ls | tee a.sh", x), text("a.sh", "ls", false));
        assert_eq!(put("Set-Content a.ps1 'git push'", p), text("a.ps1", "git push", false));
        assert_eq!(put("@'\ngit push\n'@ | Out-File -FilePath a.ps1", p), text("a.ps1", "git push", false));
        assert_eq!(put("Add-Content -Path a.ps1 -Value 'ls'", p), text("a.ps1", "ls", true));
        assert_eq!(put("cp a.txt b.sh", x), [("b.sh".to_string(), Put::Of(PathBuf::from(r"C:\p\a.txt")), false)]);
        assert_eq!(put("curl -o a.sh https://x.y/a; date > b.sh", x), [("a.sh".to_string(), Put::Unknown, false), ("b.sh".into(), Put::Unknown, false)]);
    }

    #[test]
    fn names_with_wildcards() {
        for (name, glob, want) in [("a.txt", "*.txt", true), ("a.txt", "A.TXT", true), ("abc", "a?c", true), ("abc", "a*", true), ("abc", "*c*", true), ("abc", "a?", false), ("", "*", true), ("x", "", false), ("ngân.csv", "ng?n.csv", true)] {
            assert_eq!(fits(name, glob), want, "{name} {glob}");
        }
        let top = std::env::temp_dir().join(format!("puni-there-{}", uuid::Uuid::new_v4().simple()));
        for f in ["a/x.txt", "a/b/y.txt", "a/b/z.md", ".h.txt", "node_modules/m/n.txt", "r.txt"] {
            std::fs::create_dir_all(top.join(f).parent().unwrap()).unwrap();
            std::fs::write(top.join(f), "").unwrap();
        }
        let at = |p: &str, dots: bool, made: bool| {
            let mut l: Vec<String> = there(&top.join(p), dots, made).iter().map(|f| f.strip_prefix(&top).unwrap().to_string_lossy().replace('\\', "/")).collect();
            l.sort();
            l
        };
        assert_eq!(at("*.txt", false, false), ["r.txt"]);
        assert_eq!(at("*.txt", true, false), [".h.txt", "r.txt"]);
        assert_eq!(at("**/*.txt", false, false), ["a/b/y.txt", "a/x.txt", "r.txt"]);
        assert_eq!(at("**/*.txt", false, true).len(), 4);
        assert_eq!(at("a/**", false, false), ["a/b", "a/b/y.txt", "a/b/z.md", "a/x.txt"]);
        assert_eq!(at("**/b/*.md", false, false), ["a/b/z.md"]);
        assert_eq!(at("*/x.txt", false, false), ["a/x.txt"]);
        assert_eq!(at("gone/*", false, false), Vec::<String>::new());
        std::fs::remove_dir_all(top).unwrap();
    }
}
