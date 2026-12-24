//! Programs that start the command they are given: `sudo x`, `timeout 5 x`,
//! `npx x`, `uv run x`, `docker exec c x`. The one list for everything that has
//! to know what really runs: approvals and the owner's rules
//! ([`super::command_risk`]) and the checks of a command line
//! ([`super::check_commands`]).

/// Where a started command runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Place {
    /// As if it had been typed itself.
    Here,
    /// With other rights (`sudo`), or in WSL: the same files all the same.
    Other,
    /// In a container or on another machine: its paths are not ours.
    Away,
}

/// What a launcher starts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Start {
    /// Its words begin here; at the end of the words when there are none.
    pub at: usize,
    /// It is given as text for a shell instead: `npx -c "a && b"`, `watch "x"`.
    pub texts: Vec<String>,
    pub place: Place,
    /// Every option in front of it is known: it begins exactly there.
    pub sure: bool,
    /// It may as well be a script of package.json (`yarn build`).
    pub or_script: bool,
    /// The launcher ends when it ends, with its exit code.
    pub waits: bool,
    /// The folder it is started in (`pnpm -C web exec x`).
    pub dir: Option<String>,
}

/// How a launcher reads its words.
struct Spec {
    /// One of these comes first (`run` of `uv run x`); empty: none.
    sub: &'static [&'static str],
    /// Options whose next word is their value.
    valued: &'static [&'static str],
    /// Options that stand alone.
    flags: &'static [&'static str],
    /// Options whose value is a command line for a shell.
    text: &'static [&'static str],
    /// Words of its own in front of the command: a time, a host, an image.
    own: usize,
    /// `NAME=value` may stand in front of the command.
    sets: bool,
    /// What follows is one command line for a shell, whatever its quotes.
    joined: bool,
    place: Place,
    waits: bool,
}

const PLAIN: Spec = Spec { sub: &[], valued: &[], flags: &[], text: &[], own: 0, sets: false, joined: false, place: Place::Here, waits: true };

/// Folders a package manager is sent to.
const DIRS: &[&str] = &["-C", "--dir", "--cwd", "--prefix", "--directory", "--chdir"];

const NODE_FLAGS: &[&str] = &["-y", "--yes", "--no", "--no-install", "-q", "--quiet", "-s", "--silent", "--ignore-existing", "--bun", "--prefer-offline", "--prefer-online", "--offline", "-r", "--recursive", "-w", "--workspace-root", "--if-present", "--parallel", "--stream", "--no-bail"];
const NODE_VALUED: &[&str] = &["-p", "--package", "--filter", "-F", "-C", "--dir", "--cwd", "--prefix", "--workspace", "--loglevel", "--reporter", "--registry", "--cache"];
const UV_FLAGS: &[&str] = &[
    "--isolated", "--no-project", "--no-sync", "--frozen", "--locked", "--all-extras", "--dev", "--no-dev", "--active", "-q", "--quiet", "-v", "--verbose", "--offline", "--script", "-s", "--exact", "--all-packages", "--all-groups", "--no-env-file", "--managed-python", "-U", "--upgrade", "--reinstall", "-n", "--no-cache", "--native-tls",
];
const UV_VALUED: &[&str] = &[
    "--with", "--with-requirements", "--with-editable", "--python", "-p", "--project", "--directory", "--extra", "--group", "--only-group", "--no-group", "--env-file", "--index", "--index-url", "-i", "--default-index", "--package", "--from", "--refresh-package", "-P", "--upgrade-package", "--find-links", "-f", "--color",
    "--cache-dir", "--config-file",
];
const DOCKER_VALUED: &[&str] = &[
    "-v", "--volume", "-w", "--workdir", "-e", "--env", "--env-file", "--name", "-p", "--publish", "--network", "--net", "-u", "--user", "--entrypoint", "--platform", "-m", "--memory", "--cpus", "--mount", "-l", "--label", "-h", "--hostname", "--add-host", "--gpus", "--restart", "--shm-size", "--ulimit", "--tmpfs",
    "--device", "--cap-add", "--cap-drop", "--security-opt", "--pull", "--ipc", "--pid", "--runtime", "--log-driver", "--log-opt", "--dns", "--link", "--expose", "-a", "--attach", "--cidfile", "--stop-signal", "-f", "--file", "--project-name", "--project-directory", "--profile", "--index", "--detach-keys", "-H", "--host", "--context",
    "--namespace", "-n", "-c", "--container",
];
const DOCKER_FLAGS: &[&str] = &["-d", "--detach", "-i", "--interactive", "-t", "--tty", "-it", "-ti", "-itd", "-dit", "--rm", "--privileged", "--init", "-P", "--publish-all", "-q", "--quiet", "--read-only", "-T", "--no-TTY", "--no-deps", "--build", "--service-ports", "--no-healthcheck"];

fn spec(name: &str) -> Option<Spec> {
    Some(match name {
        "env" => Spec { valued: &["-u", "--unset", "-C", "--chdir"], flags: &["-i", "-", "--ignore-environment", "-0", "--null", "-v", "--debug"], text: &["-S", "--split-string"], sets: true, ..PLAIN },
        "command" | "builtin" => Spec { flags: &["-p"], ..PLAIN },
        "exec" => Spec { valued: &["-a"], flags: &["-c", "-l", "-cl"], ..PLAIN },
        "time" | "gtime" => Spec { valued: &["-f", "--format", "-o", "--output"], flags: &["-p", "-v", "--verbose", "-a", "--append", "--portability"], ..PLAIN },
        "nohup" | "chronic" | "catchsegv" | "busybox" | "call" | "unbuffer" | "caffeinate" | "dbus-run-session" => Spec { flags: &["-p", "-i", "-d", "-s", "-m"], ..PLAIN },
        "winpty" => Spec { flags: &["-Xallow-non-tty", "-Xplain", "-Xcolor", "--mouse"], ..PLAIN },
        "nice" => Spec { valued: &["-n", "--adjustment"], ..PLAIN },
        "ionice" => Spec { valued: &["-c", "--class", "-n", "--classdata"], flags: &["-t"], ..PLAIN },
        "stdbuf" => Spec { valued: &["-i", "-o", "-e", "--input", "--output", "--error"], ..PLAIN },
        "setsid" => Spec { flags: &["-c", "--ctty", "-w", "--wait"], ..PLAIN },
        "chrt" | "taskset" | "faketime" => Spec { flags: &["-c", "-f", "-r"], own: 1, ..PLAIN },
        "timeout" | "gtimeout" => Spec { valued: &["-k", "--kill-after", "-s", "--signal"], flags: &["--foreground", "--preserve-status", "-v", "--verbose"], own: 1, ..PLAIN },
        "xvfb-run" => Spec { valued: &["-s", "--server-args", "-n", "--server-num", "-e", "-f", "-w", "-p"], flags: &["-a", "--auto-servernum", "-l"], ..PLAIN },
        "strace" | "ltrace" => Spec { valued: &["-o", "-e", "-s", "-u", "-P", "-a"], flags: &["-f", "-ff", "-c", "-t", "-tt", "-T", "-y", "-q", "-v"], ..PLAIN },
        "valgrind" => Spec { flags: &["-v", "-q"], ..PLAIN },
        "proxychains" | "proxychains4" | "torsocks" => Spec { valued: &["-f"], flags: &["-q"], ..PLAIN },
        "flock" => Spec { valued: &["-w", "--timeout", "-E"], flags: &["-n", "--nonblock", "-x", "-s", "-o", "-e", "-u", "-F"], text: &["-c", "--command"], own: 1, ..PLAIN },
        "coproc" => Spec { waits: false, ..PLAIN },
        "sudo" | "doas" => Spec { valued: &["-u", "--user", "-g", "--group", "-U", "-C", "-D", "--chdir", "-h", "--host", "-p", "--prompt", "-r", "-t", "-T"], flags: &["-E", "-n", "-S", "-H", "-i", "-s", "-k", "-b", "-A", "-P", "--preserve-env", "--non-interactive"], sets: true, place: Place::Other, ..PLAIN },
        "su" | "runuser" => Spec { valued: &["-u", "--user", "-g", "-s", "--shell"], flags: &["-", "-l", "--login", "-m", "-p"], text: &["-c", "--command"], own: 1, place: Place::Other, ..PLAIN },
        "script" => Spec { flags: &["-q", "-e", "-a", "-f", "--quiet", "--return"], text: &["-c", "--command"], own: 1, ..PLAIN },
        "watch" => Spec { valued: &["-n", "--interval"], flags: &["-d", "--differences", "-t", "--no-title", "-c", "--color", "-b", "-e", "-g", "-x"], joined: true, waits: false, ..PLAIN },
        "parallel" => Spec { valued: &["-j", "--jobs", "-a", "--arg-file", "-I", "--colsep", "-n", "-N", "--delay", "--timeout"], flags: &["-k", "--keep-order", "--bar", "--progress", "--halt", "-u", "--ungroup", "--line-buffer", "-0", "--null", "-m", "-X"], ..PLAIN },
        "xargs" => Spec {
            valued: &["-I", "-n", "--max-args", "-P", "--max-procs", "-L", "--max-lines", "-s", "--max-chars", "-d", "--delimiter", "-E", "-a", "--arg-file", "--replace"],
            flags: &["-0", "--null", "-r", "--no-run-if-empty", "-t", "--verbose", "-p", "--interactive", "-x", "--exit", "-i", "-o", "--open-tty", "-0r", "-r0", "-rt"],
            ..PLAIN
        },
        // JavaScript.
        "npx" | "pnpx" | "bunx" => Spec { valued: NODE_VALUED, flags: NODE_FLAGS, text: &["-c", "--call"], ..PLAIN },
        "npm" => Spec { sub: &["exec", "x"], valued: NODE_VALUED, flags: NODE_FLAGS, text: &["-c", "--call"], ..PLAIN },
        "pnpm" => Spec { sub: &["exec", "dlx", "x"], valued: NODE_VALUED, flags: NODE_FLAGS, text: &["-c", "--shell-mode"], ..PLAIN },
        "yarn" => Spec { sub: &["exec", "dlx", "run"], valued: NODE_VALUED, flags: NODE_FLAGS, ..PLAIN },
        "bun" => Spec { sub: &["x", "run"], valued: NODE_VALUED, flags: NODE_FLAGS, ..PLAIN },
        "cross-env" => Spec { sets: true, ..PLAIN },
        "cross-env-shell" => Spec { sets: true, joined: true, ..PLAIN },
        "dotenv" | "dotenv-cli" => Spec { valued: &["-e", "-f", "--file", "-v", "-p", "-c"], flags: &["-o", "--override", "run"], ..PLAIN },
        "dotenvx" => Spec { sub: &["run"], valued: &["-f", "--env-file", "-e", "--env", "-fk"], flags: &["--overload", "-q", "--quiet"], ..PLAIN },
        "env-cmd" => Spec { valued: &["-f", "--file", "-e", "--environments", "-r", "--rc-file"], flags: &["--silent", "--no-override", "-x"], ..PLAIN },
        "c8" | "nyc" => Spec { valued: &["-r", "--reporter", "-n", "--include", "-x", "--exclude", "--report-dir", "-o", "--temp-directory", "--cwd"], flags: &["--all", "--check-coverage", "--silent", "--clean"], ..PLAIN },
        "nodemon" => Spec { text: &["-x", "--exec"], valued: &["-w", "--watch", "-e", "--ext", "-i", "--ignore", "-d", "--delay"], waits: false, ..PLAIN },
        // Python.
        "uv" => Spec { sub: &["run"], valued: UV_VALUED, flags: UV_FLAGS, ..PLAIN },
        "uvx" => Spec { valued: UV_VALUED, flags: UV_FLAGS, ..PLAIN },
        "poetry" | "pipenv" | "pdm" | "rye" | "hatch" => Spec { sub: &["run"], valued: &["-C", "--directory", "-P", "--project", "-p", "-e", "--env"], flags: &["-q", "--quiet", "-v", "-n", "--no-interaction", "-s", "--site-packages"], ..PLAIN },
        "pixi" => Spec { sub: &["run"], valued: &["-e", "--environment", "--manifest-path"], flags: &["-q", "-v", "--frozen", "--locked"], ..PLAIN },
        "conda" | "mamba" | "micromamba" => Spec { sub: &["run"], valued: &["-n", "--name", "-p", "--prefix", "--cwd"], flags: &["-v", "--no-capture-output", "--live-stream", "--dev"], ..PLAIN },
        "pipx" => Spec { sub: &["run"], valued: &["--spec", "--python", "--index-url", "-i", "--pip-args"], flags: &["--no-cache", "--quiet", "-q"], ..PLAIN },
        // Other worlds.
        "bundle" | "rbenv" | "pyenv" | "nodenv" => Spec { sub: &["exec"], ..PLAIN },
        "direnv" | "nvm" => Spec { sub: &["exec"], own: 1, ..PLAIN },
        "volta" => Spec { sub: &["run"], valued: &["--node", "--npm", "--yarn", "--pnpm"], ..PLAIN },
        "fnm" => Spec { sub: &["exec"], valued: &["--using"], ..PLAIN },
        "nix-shell" => Spec { valued: &["-p", "--packages", "-A", "-I"], flags: &["--pure"], text: &["--run", "--command"], ..PLAIN },
        // Elsewhere.
        "wsl" => Spec { valued: &["-d", "--distribution", "-u", "--user", "--cd", "--shell-type"], flags: &["-e", "--exec"], place: Place::Other, ..PLAIN },
        "docker" | "podman" | "nerdctl" => Spec { sub: &["run", "exec"], valued: DOCKER_VALUED, flags: DOCKER_FLAGS, own: 1, place: Place::Away, ..PLAIN },
        "docker-compose" => Spec { sub: &["run", "exec"], valued: DOCKER_VALUED, flags: DOCKER_FLAGS, own: 1, place: Place::Away, ..PLAIN },
        "kubectl" | "oc" => Spec { sub: &["exec"], valued: DOCKER_VALUED, flags: DOCKER_FLAGS, own: 1, place: Place::Away, ..PLAIN },
        "ssh" => Spec {
            valued: &["-i", "-p", "-l", "-o", "-F", "-J", "-L", "-R", "-D", "-b", "-c", "-E", "-m", "-S", "-W", "-w", "-B", "-I", "-e", "-Q"],
            flags: &["-t", "-tt", "-T", "-A", "-a", "-v", "-vv", "-vvv", "-q", "-N", "-f", "-C", "-X", "-Y", "-4", "-6", "-n", "-g", "-k", "-K"],
            own: 1,
            joined: true,
            place: Place::Away,
            ..PLAIN
        },
        "psexec" | "psexec64" => Spec { valued: &["-u", "-p", "-w"], flags: &["-s", "-h", "-i", "-d", "-accepteula"], own: 1, place: Place::Away, ..PLAIN },
        "adb" => Spec { sub: &["shell"], valued: &["-s"], joined: true, place: Place::Away, ..PLAIN },
        "tmux" => Spec { sub: &["new", "new-session", "new-window", "neww", "split-window", "splitw"], valued: &["-s", "-n", "-c", "-t", "-x", "-y", "-F", "-e"], flags: &["-d", "-A", "-P", "-h", "-v"], joined: true, waits: false, ..PLAIN },
        "screen" => Spec { valued: &["-S", "-dmS", "-t", "-h", "-Logfile"], flags: &["-d", "-m", "-dm", "-D", "-R", "-L"], waits: false, ..PLAIN },
        _ => return None,
    })
}

/// Commands of the package managers themselves: `yarn add x` starts nothing
/// called `add`.
const OF_NODE: &[&str] = &[
    "add", "install", "i", "ci", "remove", "rm", "un", "uninstall", "update", "up", "upgrade", "upgrade-interactive", "test", "t", "start", "stop", "restart", "publish", "pack", "link", "unlink", "list", "ls", "la", "ll", "why", "outdated", "audit", "config", "create", "init", "import", "prune", "store", "dedupe", "rebuild", "rb", "root", "bin", "setup",
    "env", "patch", "patch-commit", "patch-remove", "deploy", "fetch", "licenses", "cache", "workspaces", "version", "info", "view", "login", "logout", "whoami", "owner", "tag", "team", "global", "help", "self-update", "approve-builds", "ignored-builds", "check", "constraints", "plugin", "plugins", "set", "get", "search", "npm", "pm", "completion",
    "install-test", "it", "doctor", "server", "cat-file", "cat-index", "find-hash", "recursive", "multi", "m", "clean", "build", "sbom", "policies", "autoclean", "generate-lock-entry",
];

/// A program's name as people say it: no folder, no `.exe`, no `@version`, and
/// the command an npm package is known for.
pub fn program(word: &str) -> String {
    let low = word.to_ascii_lowercase();
    let base = low.rsplit(['/', '\\']).next().unwrap_or("");
    let base = [".exe", ".cmd", ".bat", ".com", ".ps1"].iter().find_map(|e| base.strip_suffix(e)).unwrap_or(base);
    let base = base.char_indices().skip(1).find(|(_, c)| *c == '@').map_or(base, |(i, _)| &base[..i]);
    match base {
        "claude-code" => "claude",
        "gemini-cli" => "gemini",
        "qwen-code" => "qwen",
        "opencode-ai" => "opencode",
        "dotenv-cli" => "dotenv",
        b => b,
    }
    .to_string()
}

/// `NAME=value` in front of a command.
pub fn is_assignment(word: &str) -> bool {
    word.split_once('=').is_some_and(|(n, _)| !n.is_empty() && !n.starts_with(|c: char| c.is_ascii_digit()) && n.trim_end_matches('+').chars().all(|c| c.is_ascii_alphanumeric() || c == '_'))
}

/// What `words` starts when its first word is a launcher; `None` when it is
/// none, or starts nothing (`sudo -v`, `command -v git`, `uv sync`).
pub fn start(words: &[&str]) -> Option<Start> {
    let name = program(words.first()?);
    let at = |at: usize| Start { at, texts: Vec::new(), place: Place::Here, sure: true, or_script: false, waits: true, dir: None };
    let text = |texts: Vec<String>, place: Place| Start { texts, place, ..at(words.len()) };
    match name.as_str() {
        "command" if words.get(1).is_some_and(|w| matches!(*w, "-v" | "-V")) => return None,
        // python -m pytest
        "python" | "python3" | "py" | "pythonw" | "pypy" | "pypy3" => {
            let i = module(&words[1..])? + 1;
            return (i + 1 < words.len()).then(|| at(i + 1));
        }
        "coverage" if words.get(1) == Some(&"run") => {
            let i = words.iter().position(|w| *w == "-m")?;
            return (i + 1 < words.len()).then(|| at(i + 1));
        }
        "npm" if words.get(1) == Some(&"explore") => return words.iter().position(|w| *w == "--").filter(|i| i + 1 < words.len()).map(|i| at(i + 1)),
        "corepack" => return words.get(1).filter(|w| ["npm", "pnpm", "yarn"].iter().any(|p| w.starts_with(p))).map(|_| at(1)),
        "uv" if words.get(1..3) == Some(&["tool", "run"][..]) => {
            let inner = read(&spec("uvx")?, &words[2..])?;
            return Some(Start { at: inner.at + 2, ..inner });
        }
        "docker" | "podman" if words.iter().skip(1).any(|w| matches!(*w, "compose" | "container")) => {
            // docker compose -f a.yml exec web x
            let i = words.iter().position(|w| matches!(*w, "compose" | "container"))?;
            let inner = read(&spec("docker-compose")?, &words[i..])?;
            return Some(Start { at: inner.at + i, ..inner });
        }
        // `mise exec node@20 -- x`: only what stands behind `--` is certain.
        "mise" | "asdf" | "op" | "doppler" | "infisical" | "aws-vault" | "chamber" | "nix" if words.iter().any(|w| matches!(*w, "exec" | "run" | "shell" | "develop" | "x")) => {
            let i = words.iter().position(|w| *w == "--" || name == "nix" && matches!(*w, "-c" | "--command"))?;
            return (i + 1 < words.len()).then(|| at(i + 1));
        }
        // Each of its words is a command line of its own.
        "concurrently" | "hyperfine" => {
            const VALUED: &[&str] = &["-n", "--names", "-c", "--prefix-colors", "-p", "--prefix", "-l", "-m", "--max-processes", "-w", "--warmup", "-r", "--runs", "-M", "--max-runs", "--export-json", "--export-markdown", "--restart-tries", "--restart-after", "-s", "--success"];
            let mut out = Vec::new();
            let mut i = 1;
            while let Some(w) = words.get(i) {
                i += if VALUED.contains(w) { 2 } else { 1 };
                if !w.starts_with('-') {
                    out.push(w.strip_prefix("npm:").map_or_else(|| w.to_string(), |s| format!("npm run {s}")));
                }
            }
            return (!out.is_empty()).then(|| text(out, Place::Here));
        }
        "git" => return of_git(words),
        // trap 'git push' EXIT
        "trap" => return words.get(1).filter(|w| !w.starts_with('-') && !w.is_empty()).map(|w| Start { waits: false, ..text(vec![w.to_string()], Place::Here) }),
        // forfiles /p data /c "cmd /c del @file", schtasks /create /tr "x"
        "forfiles" | "schtasks" => {
            let value = |names: &[&str]| words.iter().position(|w| names.contains(&w.to_ascii_lowercase().as_str())).and_then(|i| words.get(i + 1)).copied();
            let deep = if words.iter().any(|w| w.eq_ignore_ascii_case("/s")) { r"**\" } else { "" };
            let found = format!(r"{}\{deep}{}", value(&["/p"]).unwrap_or("."), value(&["/m"]).unwrap_or("*"));
            return value(&["/c", "/tr"]).map(|w| Start { waits: false, ..text(vec![w.replace("@path", &found).replace("@file", &found)], Place::Here) });
        }
        "runas" => return words.last().filter(|w| !w.starts_with('/') && words.len() > 1).map(|w| Start { waits: false, ..text(vec![w.to_string()], Place::Other) }),
        "tmux" if words.iter().any(|w| matches!(*w, "send-keys" | "send")) => {
            let typed: Vec<String> = words.iter().skip_while(|w| !matches!(**w, "send-keys" | "send")).skip(1).filter(|w| w.contains(' ')).map(|w| w.to_string()).collect();
            return (!typed.is_empty()).then(|| Start { waits: false, ..text(typed, Place::Here) });
        }
        _ => {}
    }
    let node = matches!(name.as_str(), "pnpm" | "yarn" | "bun");
    let s = spec(&name)?;
    if let Some(found) = read(&s, words) {
        // `bun run x.ts` and `yarn run build` are no launchers: a file, a script.
        let script = node && words[..found.at.min(words.len())].contains(&"run");
        return Some(Start { or_script: script, ..found });
    }
    // `yarn prisma migrate`: a program of the project, unless a script of
    // package.json has that name.
    if !node || name == "bun" {
        return None;
    }
    let mut i = 1;
    let mut dir = None;
    while let Some(w) = words.get(i).filter(|w| w.starts_with('-')) {
        let valued = s.valued.contains(w);
        if DIRS.contains(w) {
            dir = words.get(i + 1).map(|d| d.to_string());
        }
        i += if valued { 2 } else { 1 };
    }
    if words.get(i) == Some(&"workspace") {
        i += 2;
    }
    let named = words.get(i)?;
    (!OF_NODE.contains(named) && !matches!(*named, "run" | "run-script" | "exec" | "dlx" | "x")).then(|| Start { or_script: true, dir, ..at(i) })
}

/// The place of the module behind Python's `-m`, seen from its first option:
/// in front of a script or `-c` only.
pub fn module(args: &[&str]) -> Option<usize> {
    let mut i = 0;
    while let Some(w) = args.get(i) {
        match *w {
            "-m" => return Some(i),
            "-X" | "-W" => i += 2,
            "-c" | "-" => return None,
            w if w.starts_with('-') => i += 1,
            _ => return None,
        }
    }
    None
}

fn of_git(words: &[&str]) -> Option<Start> {
    let mut i = 1;
    while let Some(w) = words.get(i).filter(|w| w.starts_with('-')) {
        i += if matches!(*w, "-C" | "-c" | "--git-dir" | "--work-tree") { 2 } else { 1 };
    }
    let rest = words.get(i + 1..)?;
    let found = |texts: Vec<String>, at: usize| Some(Start { at, texts, place: Place::Here, sure: true, or_script: false, waits: true, dir: None });
    match *words.get(i)? {
        "submodule" => {
            let k = rest.iter().position(|w| *w == "foreach")?;
            let inner: Vec<&str> = rest[k + 1..].iter().skip_while(|w| w.starts_with('-')).copied().collect();
            if inner.is_empty() { None } else { found(vec![inner.join(" ")], words.len()) }
        }
        "rebase" => {
            let texts: Vec<String> = rest.windows(2).filter(|p| matches!(p[0], "-x" | "--exec")).map(|p| p[1].to_string()).chain(rest.iter().filter_map(|w| w.strip_prefix("--exec=")).map(str::to_string)).collect();
            if texts.is_empty() { None } else { found(texts, words.len()) }
        }
        "bisect" if rest.first() == Some(&"run") && rest.len() > 1 => found(Vec::new(), i + 2),
        _ => None,
    }
}

/// Reads the words of a launcher up to the command it starts.
fn read(s: &Spec, words: &[&str]) -> Option<Start> {
    let mut i = 1;
    let mut sure = true;
    let mut dir = None;
    let mut subs = s.sub;
    let mut own = s.own;
    let end = |at: usize, texts: Vec<String>, sure: bool, dir: Option<String>| Start { at, texts, place: s.place, sure, or_script: false, waits: s.waits, dir };
    while let Some(&w) = words.get(i) {
        if w == "--" {
            i += 1;
            // What stands behind belongs to the command.
            if subs.is_empty() {
                break;
            }
            continue;
        }
        if w.len() > 1 && w.starts_with('-') || s.flags.contains(&w) {
            let (name, value) = w.split_once('=').map_or((w, None), |(n, v)| (n, Some(v)));
            if s.text.contains(&name) {
                let t = value.map(str::to_string).or_else(|| words.get(i + 1).map(|v| v.to_string()))?;
                return Some(end(words.len(), vec![t], sure, dir));
            }
            // uv run -m pytest
            if matches!(name, "-m" | "--module") && s.valued.contains(&"--with") {
                i += 1;
                break;
            }
            if DIRS.contains(&name) && s.valued.contains(&name) {
                dir = value.map(str::to_string).or_else(|| words.get(i + 1).map(|v| v.to_string()));
            }
            if value.is_none() && s.valued.contains(&name) {
                i += 2;
                continue;
            }
            // `-n10`, `-uroot`: the value stands in the same word.
            let glued = !w.starts_with("--") && s.valued.iter().any(|v| v.len() == 2 && w.starts_with(v) && w.len() > 2);
            let number = w[1..].bytes().all(|b| b.is_ascii_digit());
            sure &= value.is_some() || glued || number || s.flags.contains(&w);
            i += 1;
            continue;
        }
        if !subs.is_empty() {
            if !subs.contains(&w) {
                return None;
            }
            subs = &[];
            i += 1;
            continue;
        }
        if s.sets && is_assignment(w) {
            i += 1;
            continue;
        }
        if own > 0 {
            own -= 1;
            i += 1;
            continue;
        }
        break;
    }
    if !subs.is_empty() || i >= words.len() {
        return None;
    }
    if s.joined {
        return Some(end(words.len(), vec![words[i..].join(" ")], sure, dir));
    }
    // `parallel x ::: a b`
    Some(end(i, Vec::new(), sure, dir))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn behind(line: &str) -> Option<String> {
        // Quotation marks keep words together here.
        let mut words: Vec<String> = Vec::new();
        for (i, part) in line.split('\'').enumerate() {
            if i % 2 == 1 { words.push(part.to_string()) } else { words.extend(part.split_whitespace().map(str::to_string)) }
        }
        let words: Vec<&str> = words.iter().map(String::as_str).collect();
        start(&words).map(|s| if s.texts.is_empty() { words[s.at..].join(" ") } else { s.texts.join(" | ") })
    }

    #[test]
    fn the_command_behind_a_launcher_is_found() {
        for (line, want) in [
            ("command git push", "git push"), ("exec git push", "git push"), ("env -i A=1 B=2 git push", "git push"), ("env -u X git push", "git push"), ("sudo -u me git push", "git push"), ("sudo A=1 git push", "git push"), ("nice -n 10 git push", "git push"),
            ("nice -10 git push", "git push"), ("time -p git push", "git push"), ("timeout 60s git push", "git push"), ("timeout -k 5 60 git push", "git push"), ("stdbuf -oL git push", "git push"), ("setsid git push", "git push"), ("winpty git push", "git push"), ("coproc git push", "git push"),
            ("npx -y prisma@latest migrate reset", "prisma@latest migrate reset"), ("npx -p typescript tsc", "tsc"), ("npx -c 'git push && ls'", "git push && ls"), ("npm exec -- git push", "git push"), ("npm x -c 'git push'", "git push"), ("pnpm --filter web exec eslint .", "eslint ."),
            ("pnpm prisma migrate reset", "prisma migrate reset"), ("yarn prisma generate", "prisma generate"), ("yarn dlx x", "x"), ("bun x x", "x"), ("cross-env A=1 B=2 node a.js", "node a.js"), ("dotenv -e .env -- node a.js", "node a.js"), ("corepack pnpm i", "pnpm i"),
            ("uv run --with x pytest -q", "pytest -q"), ("uv run -m pytest", "pytest"), ("uv --quiet run python a.py", "python a.py"), ("uvx --from x y", "y"), ("uv tool run ruff check", "ruff check"), ("poetry run alembic downgrade", "alembic downgrade"), ("conda run -n a python x.py", "python x.py"),
            ("python -m pytest -q", "pytest -q"), ("python -X utf8 -m pip install x", "pip install x"), ("py -3 -m pip list", "pip list"), ("coverage run -m pytest", "pytest"), ("bundle exec rspec", "rspec"),
            ("docker run --rm -v a:b node:20 npm test", "npm test"), ("docker exec -it web sh -c 'x'", "sh -c x"), ("docker compose -f a.yml exec db psql", "psql"), ("kubectl exec -it p -- ls", "ls"), ("ssh -i k me@h git push", "git push"), ("wsl -d Ubuntu -- git push", "git push"),
            ("xargs -0 rm -f", "rm -f"), ("xargs -I {} mv {} x", "mv {} x"), ("xargs -n1 rm", "rm"), ("watch -n 5 git push", "git push"), ("concurrently -n a,b 'npm:dev' 'git push'", "npm run dev | git push"), ("git submodule foreach 'git push'", "git push"),
            ("git submodule foreach --recursive git push", "git push"), ("git rebase -x 'git push' HEAD~1", "git push"), ("git -C a bisect run git push", "git push"), ("trap 'git push' EXIT", "git push"), ("mise exec node@20 -- node a.js", "node a.js"), ("tmux new -d 'git push'", "git push"), ("screen -dmS x git push", "git push"), ("concurrently --kill-others-on-fail 'git push' ls", "git push | ls"),
        ] {
            assert_eq!(behind(line).as_deref(), Some(want), "{line}");
        }
        for line in [
            "git push", "command -v git", "env", "sudo -v", "npm run build", "npm install x", "npm test", "yarn", "yarn add x", "yarn build", "pnpm install", "pnpm test", "bun test", "uv sync", "uv pip install x", "poetry add x", "python a.py", "python -c 'x'", "python a.py -m x", "docker ps", "docker run x", "docker compose up -d", "docker build .",
            "kubectl get pods", "ssh host", "wsl", "timeout 5", "git submodule update", "git rebase main", "trap - EXIT", "conda install x",
        ] {
            assert_eq!(behind(line), None, "{line}");
        }
        // An option nobody knows: the place is a guess.
        assert!(!start(&["sudo", "--new-option", "git", "push"]).unwrap().sure && start(&["sudo", "-n", "git", "push"]).unwrap().sure);
        assert!(start(&["yarn", "lint"]).unwrap().or_script && !start(&["npx", "lint"]).unwrap().or_script);
        assert_eq!(start(&["pnpm", "-C", "web", "exec", "x"]).unwrap().dir.as_deref(), Some("web"));
        assert_eq!((start(&["ssh", "h", "x"]).unwrap().place, start(&["wsl", "x"]).unwrap().place, start(&["npx", "x"]).unwrap().place), (Place::Away, Place::Other, Place::Here));
    }

    #[test]
    fn names_are_read_as_people_say_them() {
        for (word, want) in [("prisma@latest", "prisma"), ("@anthropic-ai/claude-code@2", "claude"), (r"C:\x\Git.EXE", "git"), ("@openai/codex", "codex"), ("./node_modules/.bin/eslint.cmd", "eslint"), ("tsc", "tsc")] {
            assert_eq!(program(word), want, "{word}");
        }
        assert!(is_assignment("A=1") && is_assignment("GIT_X='a b'") && is_assignment("PATH+=x") && !is_assignment("--a=b") && !is_assignment("a.b=c") && !is_assignment("=x") && !is_assignment("1=2"));
    }
}
