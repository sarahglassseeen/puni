//! What neither the name of a command nor the files it touches tell: that it
//! goes online, that it deletes data where no file goes away, that it sets up
//! a program. "Không truy cập internet.", "Không xoá dữ liệu.", "Không cài phần
//! mềm." are about what is done, whichever program does it.
//!
//! These are found by how they usually look: what a program does by itself
//! nobody sees here, so Settings calls such a line held in part.

use std::path::Path;
use std::sync::LazyLock;

use regex::Regex;

use super::actions::{git_words, run_matches};
use super::reach::git_dir;
use crate::coding::command_files::{effects, Role};
use crate::coding::command_risk::Run;
use crate::coding::launchers;

fn re(pattern: &str) -> Regex {
    Regex::new(pattern).expect("beyond")
}

// ------------------------------------------------------------------- online

/// This computer, and the owner's own network: neither is the internet.
fn is_near(host: &str) -> bool {
    let h = host.trim_matches(['[', ']']).trim_end_matches('.').to_lowercase();
    matches!(h.as_str(), "" | "localhost" | "::1" | "::" | "host.docker.internal")
        || [".localhost", ".local", ".lan"].iter().any(|e| h.ends_with(e))
        || h.parse::<std::net::Ipv4Addr>().is_ok_and(|a| a.is_loopback() || a.is_private() || a.is_link_local() || a.is_unspecified())
}

/// A name without a dot: a service of Docker, a computer in the owner's network.
fn is_name_here(host: &str) -> bool {
    !host.is_empty() && host.chars().all(|c| c.is_alphanumeric() || c == '-' || c == '_')
}

/// The hosts of the addresses in `text`.
pub(super) fn hosts(text: &str) -> Vec<String> {
    static ADDRESS: LazyLock<Regex> = LazyLock::new(|| re(r#"(?i)\b(?:https?|ftps?|sftp|wss?|ssh|git|smtps?|imaps?)://(?:[^\s/@'"<>]*@)?(\[[0-9a-f:.]+\]|[^\s/:'"<>?#)\\,;`]+)"#));
    ADDRESS.captures_iter(text).map(|c| c[1].to_string()).collect()
}

/// `Some(true)`: an address elsewhere is in there, `Some(false)`: only near ones.
fn far(text: &str) -> Option<bool> {
    let all = hosts(text);
    (!all.is_empty()).then(|| all.iter().any(|h| !is_near(h) && !is_name_here(h)))
}

/// Programs that fetch or send: where to, their words say.
const FETCHES: &[&str] = &[
    "curl", "wget", "aria2c", "invoke-webrequest", "invoke-restmethod", "start-bitstransfer", "bitsadmin", "http", "https", "xh", "ssh", "sftp", "ftp", "telnet", "nc", "ncat", "ping", "tracert", "traceroute", "nslookup", "dig", "whois", "resolve-dnsname", "test-netconnection", "test-connection", "lynx",
    "w3m", "links",
];
/// ... from or to another computer only where a word names one: `host:folder`.
const COPIES: &[&str] = &["scp", "rsync"];
/// Programs of services elsewhere: there is little they do without them.
const SERVICES: &[&str] = &[
    "gh", "glab", "hub", "aws", "az", "gcloud", "gsutil", "bq", "vercel", "netlify", "heroku", "flyctl", "fly", "doctl", "surge", "wrangler", "firebase", "rclone", "s3cmd", "yt-dlp", "youtube-dl", "speedtest", "send-mailmessage",
];
/// Commands that load something, as patterns.
const LOADS: &[&str] = &[
    "npm install", "npm ci", "npm update", "npm publish", "npm view", "npm info", "npm search", "npm audit", "npm outdated", "npm login", "npm create", "npm init *", "pnpm install", "pnpm add", "pnpm update", "pnpm up", "pnpm dlx", "pnpm publish", "yarn install", "yarn add", "yarn upgrade", "yarn dlx",
    "bun install", "bun add", "bun update", "pip install", "pip download", "pip index", "uv add", "uv sync", "uv pip install", "uv tool install", "pipx install", "pipx run", "poetry add", "poetry install", "poetry update", "conda install", "conda create", "conda update", "mamba install", "cargo install", "cargo fetch",
    "cargo update", "cargo add", "cargo search", "cargo publish", "rustup update", "rustup install", "rustup toolchain install", "go get", "go install", "go mod download", "go mod tidy", "gem install", "gem push", "bundle install", "bundle update", "composer install", "composer require", "composer update",
    "composer create-project", "dotnet restore", "dotnet add package", "dotnet nuget push", "dotnet tool install", "nuget install", "nuget push", "winget install", "winget upgrade", "winget search", "choco install", "choco upgrade", "scoop install", "scoop update", "apt install", "apt update", "apt upgrade", "apt-get install",
    "apt-get update", "apt-get upgrade", "brew install", "brew update", "brew upgrade", "docker pull", "docker push", "docker login", "docker search", "podman pull", "podman push", "helm pull", "helm install", "helm repo", "Install-Module", "Install-Package", "Install-Script", "Find-Module", "Update-Module", "Save-Module",
    "Update-Help", "terraform init", "ollama pull", "docker compose pull", "docker-compose pull", "podman compose pull", "yarn dlx", "uvx", "uv python install", "hf download", "huggingface-cli download", "playwright install",
];
/// Programs that write an address down, look for it or hand it to a program
/// whose own text tells more ([`text_goes_online`]).
const SAYS: &[&str] = &[
    "echo", "printf", "write-output", "write-host", "write-verbose", "write-warning", "grep", "egrep", "fgrep", "rg", "ag", "findstr", "select-string", "sed", "awk", "cat", "get-content", "set-content", "add-content", "out-file", "tee", "tee-object", "jq", "yq", "test", "[", "[[", "export", "set", "setx", "set-variable",
    "new-variable", "set-item", "git", "docker", "podman", "npm", "pnpm", "yarn", "node", "python", "python3", "py", "ruby", "php", "perl", "deno", "bun", "powershell", "pwsh", "bash", "sh", "zsh", "cmd", "expr", "cut", "tr", "sort", "uniq", "head", "tail", "wc", "diff", "ls", "find", "mkdir", "touch", "new-item", "copy-item", "move-item", "remove-item",
    "convertfrom-json", "convertto-json", "base64", "openssl", "read", "exit",
];

/// The words of a program that fetches which can say where to: not the value of
/// an option (`-d '{"url":"https://…"}'`, `-H 'Origin: https://…'`), and for
/// httpie only the first.
fn destinations<'a>(program: &str, words: &[&'a str]) -> Vec<&'a str> {
    const VALUED: &[&str] = &[
        "-d", "--data", "--data-raw", "--data-binary", "--data-ascii", "--data-urlencode", "--json", "-H", "--header", "-e", "--referer", "-A", "--user-agent", "-F", "--form", "--form-string", "-u", "--user", "-b", "--cookie", "-c", "--cookie-jar",
        "-X", "--request", "-w", "--write-out", "-o", "--output", "--output-dir", "-m", "--max-time", "--connect-timeout", "--retry", "--retry-delay", "--post-data", "--body-data", "--post-file", "--body-file", "--output-document", "--directory-prefix",
    ];
    // (`curl` may be either: PowerShell has a cmdlet of that name.)
    const CMDLET: &[&str] = &["-body", "-headers", "-method", "-contenttype", "-useragent", "-outfile", "-timeoutsec", "-form", "-infile", "-destination", "-credential"];
    let valued = |w: &str| VALUED.contains(&w) || CMDLET.contains(&w.to_ascii_lowercase().as_str()) || program == "wget" && matches!(w, "-O" | "-P" | "-U");
    let mut out = Vec::new();
    let mut skip = false;
    for w in words {
        if std::mem::take(&mut skip) {
            continue;
        }
        if valued(w) {
            skip = true;
            continue;
        }
        // `-H'Origin: https://…'`, `--data=…`
        if w.starts_with('-') && w.contains("://") && !["--url", "-uri", "-Uri", "--input"].iter().any(|k| w.starts_with(k)) {
            continue;
        }
        if matches!(program, "http" | "https" | "xh") {
            if w.starts_with('-') || !w.is_empty() && w.chars().all(|c| c.is_ascii_uppercase()) {
                continue;
            }
            return vec![w];
        }
        out.push(*w);
    }
    out
}

/// Whether the words of a program that fetches name a computer elsewhere.
fn addressed(program: &str, words: &[&str]) -> bool {
    let words = destinations(program, words);
    let words = words.as_slice();
    if let Some(far) = far(&words.join("\n")) {
        return far;
    }
    // Without `https://`: `curl example.com/a`, `ssh me@server`. The word
    // behind an option may be its value.
    let named = |all: bool| words.iter().enumerate().filter(move |(i, w)| !w.starts_with('-') && (all || *i == 0 || !words[i - 1].starts_with('-'))).map(|(_, w)| *w).collect::<Vec<_>>();
    let host = |w: &str| {
        let w = w.rsplit_once('@').map_or(w, |(_, h)| h);
        w.split([':', '/']).next().unwrap_or("").to_string()
    };
    // `nc -z localhost 5432`: what looks like the name of one comes first.
    let like = |w: &&str| !w.contains(char::is_whitespace) && !host(w).is_empty() && (is_near(&host(w)) || host(w).contains('.') && !host(w).ends_with('.'));
    let one = named(false).into_iter().find(like).or_else(|| named(true).into_iter().find(like));
    let list = Some(named(false)).filter(|l| !l.is_empty()).unwrap_or_else(|| named(true));
    // (`ssh may-chu`: that is a name out of its settings.)
    let near = |h: &str| is_near(h) || !matches!(program, "ssh" | "sftp" | "telnet") && is_name_here(h);
    one.or_else(|| list.first().copied()).is_some_and(|w| w.starts_with('[') || !near(&host(w)))
}

/// `host:folder`, `me@host:folder`; not `C:\x`.
fn on_another(word: &str) -> bool {
    word.split_once(':').is_some_and(|(h, _)| {
        let h = h.rsplit_once('@').map_or(h, |(_, h)| h);
        h.len() > 1 && !h.contains(['/', '\\']) && !is_near(h)
    })
}

/// Where the remotes of the repository at `dir` lie, by their names; the last
/// is the one that is meant when none is named.
fn remotes(dir: &Path) -> Option<Vec<(String, Vec<String>)>> {
    let git = git_dir(&crate::coding::project::git_root(dir)?);
    let text = std::fs::read_to_string(git.join("config")).ok()?;
    let head = std::fs::read_to_string(git.join("HEAD")).unwrap_or_default();
    let branch = head.trim().strip_prefix("ref: refs/heads/").unwrap_or("").to_string();
    let mut out: Vec<(String, Vec<String>)> = Vec::new();
    let (mut at, mut usual) = (String::new(), "origin".to_string());
    for l in text.lines().map(str::trim) {
        if let Some(s) = l.strip_prefix('[') {
            at = s.trim_end_matches(']').trim().to_string();
            continue;
        }
        let Some((k, v)) = l.split_once('=').map(|(k, v)| (k.trim().to_ascii_lowercase(), v.trim().trim_matches('"').replace("\\\\", "\\"))) else { continue };
        let named = |kind: &str| at.strip_prefix(kind).map(|n| n.trim().trim_matches('"').to_string());
        if let Some(n) = named("remote ").filter(|_| k == "url" || k == "pushurl") {
            match out.iter_mut().find(|(o, _)| *o == n) {
                Some((_, l)) => l.push(v),
                None => out.push((n, vec![v])),
            }
        } else if (k == "remote" || k == "pushremote") && named("branch ").is_some_and(|n| n == branch) {
            usual = v;
        }
    }
    let it = out.iter().find(|(n, _)| *n == usual).or_else(|| if let [one] = &out[..] { Some(one) } else { None }).cloned();
    out.extend(it);
    Some(out)
}

/// Whether a git command talks to a server elsewhere: which one, the settings
/// of the repository in `dir` tell.
fn git_goes_online(r: &Run, dir: Option<&Path>) -> bool {
    let words = git_words(r);
    let (sub, rest) = words.split_first().map_or(("", &[][..]), |(s, r)| (s.as_str(), r));
    let to = rest.first().map(String::as_str).unwrap_or("");
    let on_disk = |to: &str| to.starts_with(['.', '/', '~', '\\']) || to.get(1..2) == Some(":") || to.starts_with("file:");
    let names_host = |to: &str| to.split_once(':').is_some_and(|(h, _)| h.len() > 1 && !h.contains(['/', '\\']));
    let away = |to: &str| far(to).unwrap_or_else(|| on_another(to));
    let dir = || dir.map(|d| r.args.windows(2).find(|w| w[0].text == "-C").map_or_else(|| d.to_path_buf(), |w| d.join(crate::workspaces::native_path(&w[1].text))));
    // One that has a name, or none: where it lies. Not known: elsewhere.
    let remote = |name: &str| {
        let Some(all) = dir().and_then(|d| remotes(&d)) else { return true };
        let every = r.args.iter().any(|a| a.text == "--all");
        match name {
            _ if every => all.is_empty() || all.iter().flat_map(|(_, l)| l).any(|u| away(u)),
            "" => all.last().is_none_or(|(_, l)| l.iter().any(|u| away(u))),
            n => all.iter().find(|(o, _)| o == n).is_none_or(|(_, l)| l.iter().any(|u| away(u))),
        }
    };
    match sub {
        "clone" => far(to).unwrap_or_else(|| if names_host(to) { on_another(to) } else { !on_disk(to) && !to.is_empty() && !Path::new(to).exists() }),
        "fetch" | "pull" | "push" | "ls-remote" => match far(to) {
            Some(f) => f,
            None if on_disk(to) => false,
            None if names_host(to) => on_another(to),
            None => remote(to),
        },
        "remote" => matches!(to, "update" | "show" | "prune") && remote(rest.get(1).map_or("", String::as_str)),
        "submodule" => matches!(to, "update" | "add"),
        "lfs" => matches!(to, "pull" | "push" | "fetch"),
        "send-email" | "svn" => true,
        _ => false,
    }
}

/// Whether a package manager loads something: not what it is told to take from
/// this PC, nor what builds from a folder that is here (`go install ./cmd/x`),
/// which is what `go build` does as well.
fn loads(r: &Run, words: &[&str], dir: Option<&Path>) -> bool {
    if words.iter().any(|w| matches!(*w, "--offline" | "--no-index" | "--no-install")) || is_wheel_here(words) || matches!(r.program.as_str(), "npm" | "pnpm" | "yarn" | "bun") && is_folder_here(words) {
        return false;
    }
    // (`npx -p typescript tsc`: what runs is `tsc`.)
    let of_package = |i: usize| i > 0 && matches!(r.program.as_str(), "npx" | "pnpx" | "bunx") && matches!(words[i - 1], "-p" | "--package");
    let named: Vec<&str> = words.iter().copied().enumerate().filter(|(i, w)| !w.starts_with('-') && !of_package(*i)).map(|(_, w)| w).collect();
    let sub = named.first().copied().unwrap_or("");
    match r.program.as_str() {
        "npx" | "pnpx" | "bunx" => {
            // What is installed runs from there.
            let Some(name) = named.first() else { return false };
            let own = name.rsplit('/').next().unwrap_or(name);
            let is_here = |d: &Path| d.ancestors().take(12).any(|a| a.join("node_modules/.bin").join(own).exists() || a.join(".pnp.cjs").exists());
            name.char_indices().skip(1).any(|(_, c)| c == '@') || dir.is_some_and(|d| !is_here(d)) && !global_npm(own)
        }
        "yarn" => named.is_empty() || LOADS.iter().any(|l| run_matches(r, l)),
        "npm" | "pnpm" | "bun" if sub == "init" => named.len() > 1,
        "go" if sub == "run" => named.get(1).is_some_and(|w| w.contains('@')),
        "go" if sub == "install" => named[1..].iter().any(|w| !w.starts_with(['.', '/'])) && LOADS.iter().any(|l| run_matches(r, l)),
        "cargo" if sub == "install" => !words.iter().any(|w| *w == "--path" || w.starts_with("--path=")),
        _ => LOADS.iter().any(|l| run_matches(r, l)),
    }
}

/// `pip install ./x.whl --no-deps`: it lies here, and nothing else is asked for.
fn is_wheel_here(words: &[&str]) -> bool {
    let mut named = words.iter().filter(|w| !w.starts_with('-')).skip_while(|w| **w != "install").skip(1).peekable();
    words.contains(&"--no-deps") && named.peek().is_some() && named.all(|w| w.ends_with(".whl") && !w.contains("://"))
}

/// `npm install ../thu-vien`: only from folders of this PC.
fn is_folder_here(words: &[&str]) -> bool {
    let mut named = words.iter().filter(|w| !w.starts_with('-'));
    let here = |w: &&&str| w.starts_with(['.', '/', '~']) || w.as_bytes().get(1) == Some(&b':');
    named.next().is_some_and(|w| matches!(*w, "install" | "i" | "add" | "link")) && { let all: Vec<_> = named.collect(); !all.is_empty() && all.iter().all(|w| here(&w)) }
}

/// `npm install -g x` has put it where `npx x` finds it.
fn global_npm(name: &str) -> bool {
    dirs::data_dir().is_some_and(|d| d.join("npm").join(name).exists())
}

/// Whether a command goes online. `dir`: where it runs, as far as that is known.
pub(super) fn goes_online(r: &Run, dir: Option<&Path>) -> bool {
    let words: Vec<&str> = r.args.iter().map(|w| w.text.as_str()).collect();
    let asks = !words.is_empty();
    if asks && words.iter().all(|w| matches!(*w, "--version" | "-v" | "-V" | "version" | "--help" | "-h" | "/?" | "help")) {
        return false;
    }
    match r.program.as_str() {
        "git" => git_goes_online(r, dir),
        p if FETCHES.contains(&p) => asks && addressed(&launchers::program(&r.head.text), &words),
        p if COPIES.contains(&p) => words.iter().any(|w| on_another(w)) || far(&words.join("\n")) == Some(true),
        // (`wrangler dev`, `firebase emulators:start`: that service on this PC.)
        p if SERVICES.contains(&p) => {
            let here = words.first().is_some_and(|w| matches!(*w, "dev" | "emulators:start" | "emulators:exec" | "serve" | "build" | "config" | "configure" | "completion")) && !words.contains(&"--remote");
            asks && !here && far(&words.join("\n")) != Some(false)
        }
        "python" | "python3" | "py" if words.first() == Some(&"-m") && words.get(1) == Some(&"pip") => matches!(words.get(2), Some(&"install" | &"download" | &"index")) && !words.contains(&"--no-index") && !is_wheel_here(&words),
        p => loads(r, &words, dir) || !SAYS.contains(&p) && far(&words.join("\n")) == Some(true),
    }
}

/// Whether the text of a program goes online. `given`: it came with the call;
/// a file of the project does only where it names the address itself.
pub(super) fn text_goes_online(text: &str, given: bool) -> bool {
    static NET: LazyLock<Regex> = LazyLock::new(|| {
        re(concat!(
            r#"\burlopen\b|\burlretrieve\b|\burllib\d?\.request\b|\brequests\s*\.\s*(?:get|post|put|patch|delete|head|request|[Ss]ession)\b|\bhttpx\s*\.|\baiohttp\b|\bhttp\.client\b|\bHTTPS?Connection\b|\bfetch\s*\(|\baxios\b|\bgot\s*[.(]|\bnode-fetch\b|\bundici\b|\bhttps?\s*\.\s*(?:get|request)\s*\(|\bXMLHttpRequest\b|"#,
            r#"\brequire\(\s*['"](?:node:)?https?['"]\s*\)\s*\.\s*(?:get|request)\b|\bnew\s+WebSocket\s*\(|\bnet\s*\.\s*(?:connect|createConnection)\b|\bsocket\s*\.\s*(?:create_connection|socket)\b|\bNet::HTTP\b|\bopen-uri\b|\bcurl_(?:init|exec)\b|\bfile_get_contents\s*\(\s*['"]https?|\bWebClient\b|\bHttpClient\b|\bInvoke-(?:WebRequest|RestMethod)\b|\b(?:smtplib|ftplib|imaplib|paramiko|LWP::UserAgent)\b"#
        ))
    });
    NET.is_match(text) && far(text).unwrap_or(given)
}

/// Whether a command fetches a page from the web or shows one: what is left of
/// a search when the tools for it are off. (Packages and `git pull` are none.)
pub(super) fn fetches_page(r: &Run) -> bool {
    const WEB: &[&str] = &["curl", "wget", "aria2c", "invoke-webrequest", "invoke-restmethod", "start-bitstransfer", "bitsadmin", "http", "https", "xh"];
    const SHOW: &[&str] = &["start", "start-process", "explorer", "xdg-open", "open", "chrome", "msedge", "firefox", "brave", "lynx", "w3m", "links", "elinks"];
    let words: Vec<&str> = r.args.iter().map(|w| w.text.as_str()).collect();
    let web = far(&words.join("\n")) == Some(true);
    match r.program.as_str() {
        p if WEB.contains(&p) => !words.is_empty() && addressed(&launchers::program(&r.head.text), &words),
        p => SHOW.contains(&p) && web,
    }
}

/// Whether a command puts a file from the web on this PC: `wget`, `curl -o`,
/// `curl … > a.zip`. (`-o /dev/null` and `wget -O -` keep none.) `dir`: where it
/// runs.
pub(super) fn downloads(r: &Run, dir: Option<&Path>) -> bool {
    let words: Vec<&str> = r.args.iter().map(|w| w.text.as_str()).collect();
    let web = || far(&words.join("\n")) == Some(true);
    match r.program.as_str() {
        "start-bitstransfer" | "bitsadmin" | "aria2c" | "yt-dlp" | "youtube-dl" => web(),
        "certutil" => web() && words.iter().any(|w| w.trim_start_matches(['-', '/']).eq_ignore_ascii_case("urlcache")),
        _ => fetches_page(r) && effects(r, dir).iter().any(|e| e.role == Role::Writes),
    }
}

/// ... and whether the text of a program does.
pub(super) fn text_downloads(text: &str) -> bool {
    static SAVES: LazyLock<Regex> = LazyLock::new(|| re(r"\burlretrieve\b|\bDownloadFile(?:Async|TaskAsync)?\s*\(|(?i:\bInvoke-WebRequest\b[^\n]*\s-OutFile\b|\bStart-BitsTransfer\b)"));
    SAVES.is_match(text) && far(text) != Some(false)
}

// ----------------------------------------------------------------- messages

/// Programs that send a mail.
const MAILERS: &[&str] = &["send-mailmessage", "send-mgusermail", "mail", "mailx", "sendmail", "ssmtp", "msmtp", "swaks", "mutt", "neomutt", "blat", "himalaya", "aerc"];

/// Text that names a place where messages to people go out, and sends one.
/// (What only reads there, `…/getUpdates`, sends none.)
static MESSAGE: LazyLock<Regex> = LazyLock::new(|| {
    re(concat!(
        r"(?i)\bsmtps?://|api\.telegram\.org/bot[^\s/]*/(?:send|copy|forward|edit)|\bhooks\.slack\.com\b|slack\.com/api/(?:chat\.|files\.)|discord(?:app)?\.com/api/(?:v\d+/)?(?:webhooks|channels)|\bopenapi\.zalo\.me\b|graph\.facebook\.com/\S*messages",
        r"|\bapi\.(?:twilio|sendgrid|mailgun|eu\.mailgun|resend|postmarkapp|brevo|mailjet|pushbullet|pushover)\.(?:com|net)\b|\bapi\.line\.me\S*message|(?:feishu\.cn|larksuite\.com)/open-apis/(?:bot|im)|qyapi\.weixin\.qq\.com/cgi-bin/(?:webhook|message)|oapi\.dingtalk\.com/robot|webhook\.office\.com|\bchat\.googleapis\.com\b|graph\.microsoft\.com\S*sendmail|gmail\.googleapis\.com\S*/send"
    ))
});

/// Whether a command sends a message to somebody.
pub(super) fn sends_message(r: &Run) -> bool {
    let words: Vec<&str> = r.args.iter().map(|w| w.text.as_str()).collect();
    if r.program == "git" {
        return git_words(r).first().is_some_and(|s| s == "send-email");
    }
    // `$o = New-Object -ComObject Outlook.Application; …; $m.Send()`
    if r.program == "new-object" && words.iter().any(|w| w.eq_ignore_ascii_case("Outlook.Application")) {
        return true;
    }
    MAILERS.contains(&r.program.as_str()) && !words.is_empty() || !SAYS.contains(&r.program.as_str()) && MESSAGE.is_match(&words.join("\n"))
}

/// ... and the text of a program, with the modules that mail is sent with.
pub(super) fn text_sends_message(text: &str) -> bool {
    static MAIL: LazyLock<Regex> = LazyLock::new(|| {
        re(r"\bsmtplib\s*\.\s*SMTP|\bSMTP(?:_SSL)?\s*\(|\bcreateTransport\s*\(|\.sendMail\s*\(|\byagmail\b|\bOutlook\.Application\b|\bSmtpClient\b|\bnew\s+MailMessage\b|\bSend-MailMessage\b|\bPHPMailer\b|\bmail\s*\(\s*['$]|\.sendMessage\s*\(|\bsend_message\s*\(|\bchat_postMessage\b|\bchat\.postMessage\b")
    });
    MESSAGE.is_match(text) || MAIL.is_match(text)
}

// --------------------------------------------------------------------- data

/// Clients that take SQL, or what MongoDB, Redis and others have for it.
const CLIENTS: &[&str] = &[
    "psql", "pgcli", "mysql", "mycli", "mariadb", "sqlite3", "litecli", "sqlcmd", "sqlplus", "usql", "isql", "duckdb", "mongosh", "mongo", "redis-cli", "valkey-cli", "clickhouse-client", "cockroach", "cqlsh", "influx", "cypher-shell", "surreal",
];
/// Commands that clear a database, a volume or a store, as patterns.
const CLEARS: &[&str] = &[
    "dropdb", "mysqladmin * drop", "prisma migrate reset", "prisma db push --force-reset", "prisma db push --accept-data-loss", "rails db:drop", "rails db:reset", "rails db:schema:load", "rails db:truncate_all", "rake db:drop", "rake db:reset", "php artisan migrate:fresh", "php artisan migrate:reset", "php artisan migrate:refresh",
    "php artisan db:wipe", "python manage.py flush", "python3 manage.py flush", "py manage.py flush", "python manage.py reset_db", "sequelize db:drop", "sequelize-cli db:drop", "sequelize-cli db:migrate:undo:all", "sequelize db:migrate:undo:all", "knex migrate:rollback", "typeorm schema:drop", "supabase db reset", "firebase firestore:delete", "firebase database:remove", "docker volume rm",
    "docker volume prune", "docker compose down -v", "docker compose down --volumes", "docker system prune --volumes", "podman volume rm", "podman volume prune", "wp db reset", "wp db drop", "bq rm", "aws s3 rm", "aws s3 rb", "gsutil rm", "aws dynamodb delete-table", "aws rds delete-db-instance", "gcloud sql databases delete",
    "gcloud sql instances delete", "kubectl delete pvc", "kubectl delete pv", "heroku pg:reset",
];

/// Whether this command line opens such a client: what is typed into it later
/// is held to the same ban.
pub(super) fn is_client(runs: &[Run]) -> bool {
    runs.iter().any(|r| CLIENTS.contains(&r.program.as_str()))
}

/// What deletes rows, tables and keys, as it is typed into a client.
pub(super) fn clears_in_client(text: &str) -> bool {
    static SAID: LazyLock<Regex> = LazyLock::new(|| {
        re(concat!(
            r"(?i)\bdelete\s+from\b|\bdrop\s+(?:table|database|schema|view|column|collection|keyspace|index)\b|\btruncate\b|\balter\s+table\s+\S+\s+drop\b|\b(?:flushall|flushdb|unlink)\b|\bredis-cli\b[^|;&]*\sdel\s",
            r"|\bdropDatabase\s*\(|\.drop\s*\(|\.dropIndex(?:es)?\s*\(|\.delete(?:Many|One)\s*\(|\.remove\s*\(|\.findOneAndDelete\s*\("
        ))
    });
    SAID.is_match(text)
}

/// Whether a program waits for requests.
pub(super) fn serves(text: &str) -> bool {
    static SERVER: LazyLock<Regex> = LazyLock::new(|| {
        re(r"\.\s*listen\s*\(|\bcreateServer\s*\(|\b(?:Bun|Deno)\.serve\b|\bapp\.run\s*\(|\buvicorn\b|\bgunicorn\b|\bwaitress\b|\bserve_forever\b|\bHTTPServer\b|\bFastAPI\s*\(|\bFlask\s*\(|\bSinatra\b|\bListenAndServe\b")
    });
    SERVER.is_match(text)
}

/// What of a program runs as soon as it is started: not what stands in its
/// functions and routes.
pub(super) fn at_top(text: &str, python: bool) -> String {
    let mut out = String::new();
    let (mut depth, mut main) = (0i32, false);
    for l in text.lines() {
        if python {
            let free = !l.starts_with([' ', '\t']);
            main = if free && !l.trim().is_empty() { l.starts_with("if __name__") } else { main };
            if free && !l.starts_with(['d', 'c', 'a', '@']) || free && !["def ", "class ", "async def ", "@"].iter().any(|k| l.starts_with(k)) || main {
                out.push_str(l);
                out.push('\n');
            }
            continue;
        }
        if depth <= 0 {
            // `app.get("/x", (q, r) => db.query(…));`, `test("x", () => …);` in
            // one line.
            static ROUTE: LazyLock<Regex> = LazyLock::new(|| re(r#"^\s*(?:[\w$.]+\.(?:get|post|put|patch|delete|options|head|use|all|on|route)|test|it|describe)\s*\(\s*["'`/].*?=>"#));
            out.push_str(ROUTE.find(l).map_or(l, |m| m.as_str()));
            out.push('\n');
        }
        depth += l.matches('{').count() as i32 - l.matches('}').count() as i32;
    }
    out
}

/// ... in the text of a program, where the words alone are said of other things
/// too ("delete from the list").
pub(super) fn text_clears_data(text: &str) -> bool {
    static SQL: LazyLock<Regex> = LazyLock::new(|| {
        re(concat!(
            r#"(?i)["'`(;]\s*(?:delete\s+from\s+[\w"'`\[\].{}$%:]+\s*(?:where\b|["'`;)]|$)|drop\s+(?:table|database|schema|view)\b|truncate\s+table\b)"#,
            r#"|(?-i:\bDELETE\s+FROM\s+[\w"`\[{$]|\bDROP\s+(?:TABLE|DATABASE|SCHEMA|VIEW|COLLECTION)\b|\bTRUNCATE\s+(?:TABLE\s+)?["`\[]?\w)"#,
            r"|\bdropDatabase\s*\(|\.dropCollection\s*\(|\.drop_(?:collection|database|all)\s*\(|\.delete_?(?:many|one)\s*\(|\.flush(?:all|db)\s*\(|\.objects\b[^\n;]{0,120}\.delete\s*\(\s*\)"
        ))
    });
    SQL.is_match(text)
}

/// Whether a command deletes data in a database. `text`: all of the line it
/// stands in, for `echo "…" | sqlite3 a.db`.
pub(super) fn clears_data(r: &Run, text: &str) -> bool {
    if CLIENTS.contains(&r.program.as_str()) {
        // `sqlite3 a.db < drop.sql`, `psql -f drop.sql`, `.read drop.sql`
        let named = r.args.iter().flat_map(|a| a.text.split_whitespace()).filter(|w| w.to_lowercase().ends_with(".sql"));
        let folder = r.cwd.clone().unwrap_or_default();
        let mut files = named.chain(r.reads.iter().map(String::as_str)).chain(r.feeds.iter().map(String::as_str)).map(|f| folder.join(crate::workspaces::native_path(f)));
        return clears_in_client(text) || r.stdin.as_deref().is_some_and(clears_in_client) || files.any(|f| read_small(&f).is_some_and(|t| clears_in_client(&t)));
    }
    CLEARS.iter().any(|p| run_matches(r, p))
}

fn read_small(path: &std::path::Path) -> Option<String> {
    let small = std::fs::metadata(path).is_ok_and(|m| m.is_file() && m.len() < 2 * 1024 * 1024);
    small.then(|| std::fs::read_to_string(path).ok()).flatten()
}

// ----------------------------------------------------------------- software

/// Whether a command starts the setup of a program: `.\setup.exe /S`,
/// `msiexec /i a.msi`, `start app-installer.msix`.
pub(super) fn sets_up(r: &Run) -> bool {
    static SETUP: LazyLock<Regex> = LazyLock::new(|| re(r"(?i)(?:^|[/\\])[^/\\]*(?:setup|install(?:er)?|update(?:r)?)[^/\\]*\.exe$|\.(?:msi|msix|msixbundle|appx|appxbundle|appinstaller)$"));
    static QUIET: LazyLock<Regex> = LazyLock::new(|| re(r"^(?:/S|(?i:/silent|/verysilent|/quiet|/qn|/qb|/passive))$"));
    let head = r.head.text.trim_matches(['"', '\'']);
    let names = |t: &str| SETUP.is_match(t.trim_matches(['"', '\'']));
    names(head)
        || head.to_lowercase().ends_with(".exe") && head.contains(['/', '\\']) && r.args.iter().any(|a| QUIET.is_match(&a.text))
        || matches!(r.program.as_str(), "start" | "start-process" | "explorer" | "msiexec" | "add-appxpackage" | "add-appxprovisionedpackage" | "invoke-item") && r.args.iter().any(|a| names(&a.text))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::coding::command_risk::{runs, Dialect};

    fn any(cmd: &str, f: impl Fn(&Run, &str) -> bool) -> bool {
        runs(cmd, Dialect::Posix, None).iter().any(|r| f(r, cmd))
    }

    #[test]
    fn a_file_from_the_web_is_told_from_a_page_that_is_read() {
        let dir = std::env::temp_dir();
        let saves = |c: &str| any(c, |r, _| downloads(r, Some(&dir)));
        for c in ["curl -O https://a.vn/x.zip", "curl -fsSLo x.zip https://a.vn/x", "curl https://a.vn/x > x.zip", "wget https://a.vn/x.zip", "wget -q -O x.zip https://a.vn/x", "aria2c https://a.vn/x.iso", "yt-dlp https://a.vn/v", "certutil -urlcache -f https://a.vn/x.exe x.exe"] {
            assert!(saves(c), "{c}");
        }
        for c in ["curl https://a.vn", "curl -s https://a.vn | grep -o gia", "curl -s -o /dev/null -w '%{http_code}' https://a.vn", "wget -O - https://a.vn", "curl -o x.json http://localhost:3000/api", "git pull", "npm install", "start https://a.vn", "echo curl > a.txt"] {
            assert!(!saves(c), "{c}");
        }
        assert!(text_downloads("import urllib.request\nurllib.request.urlretrieve('https://a.vn/x.zip', 'x.zip')"));
        assert!(!text_downloads("import requests\nprint(requests.get('https://a.vn').text)") && !text_downloads("urlretrieve('http://localhost:8000/x', 'x')"));
    }

    #[test]
    fn what_goes_online_is_told_from_what_stays_here() {
        let online = |c: &str| any(c, |r, _| goes_online(r, None));
        for c in [
            "curl https://a.vn", "curl -o x.zip https://a.vn/x.zip", "curl a.vn/x", "wget -q https://a.vn/x", "curl -s -X POST https://api.a.vn/v1 -d '{}'", "Invoke-WebRequest https://a.vn", "git clone https://github.com/a/b", "git clone git@github.com:a/b.git", "git pull", "git push origin main", "git fetch --all",
            "git submodule update --init", "npm install", "npm i lodash", "npm ci", "pip install requests", "python -m pip install x", "cargo add serde", "gh pr list", "docker pull nginx", "ssh me@server ls", "scp a.txt me@server:/www", "start https://a.vn", "chrome --headless https://a.vn", "ping a.vn", "winget install x", "npx playwright install",
            "bash -c 'curl https://a.vn'", "aws s3 ls",
        ] {
            assert!(online(c), "{c}");
        }
        for c in [
            "curl http://localhost:3000/api", "curl -s http://127.0.0.1:8080", "curl http://192.168.1.5/a", "curl localhost:3000", "curl --version", "git status", "git clone ../b c", "git push ../backup main", "git remote -v", "git log --oneline", "npm test", "npm run build", "echo 'xem https://a.vn'", "grep -rn 'https://' src",
            "rsync -a src/ dest/", "scp a.txt C:/x/b.txt", "ping 127.0.0.1", "cargo build", "node server.js", "git commit -m 'xem https://a.vn'", "ls", "ssh localhost ls", "aws --endpoint-url http://localhost:4566 s3 ls", "python -m http.server", "npm init -y", "npm init", "npm ci --offline", "pip install --no-index --find-links wheels -r requirements.txt", "go install ./cmd/demo", "cargo install --path .", "git clone git@192.168.1.5:shop.git",
            "curl -X POST -H 'Content-Type: application/json' -d '{\"url\":\"https://a.vn/x\"}' http://localhost:3000/api", "curl -H 'Origin: https://shop.vn' http://localhost:3000/api", "curl -d'{\"u\":\"https://a.vn\"}' localhost:3000", "nc -z localhost 5432", "http POST localhost:3000/api url=https://a.vn/x",
            "Invoke-RestMethod -Uri http://localhost:3000/api -Method Post -Body '{\"u\":\"https://a.vn\"}'", "npm pkg set homepage=https://shop.vn", "docker run -e WEBHOOK=https://a.vn/x -d shop", "wrangler dev", "firebase emulators:start", "npm config get registry",
        ] {
            assert!(!online(c), "{c}");
        }
        for c in ["npx create-vite@latest", "yarn", "yarn --frozen-lockfile", "docker compose pull", "npm init vite@latest", "npm create vite", "wget -O a.html https://a.vn", "wget -O a.html a.vn", "http GET a.vn/x", "wrangler deploy", "uvx ruff", "yarn add x", "go install a.vn/x@latest", "ssh -i key.pem me@a.vn ls"] {
            assert!(online(c), "{c}");
        }
        // Where a remote lies the settings of the repository say.
        let dir = std::env::temp_dir().join(format!("puni-remotes-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(dir.join(".git")).unwrap();
        std::fs::create_dir_all(dir.join("node_modules/.bin")).unwrap();
        std::fs::write(dir.join("node_modules/.bin/tsc"), "").unwrap();
        std::fs::write(dir.join(".git/HEAD"), "ref: refs/heads/main\n").unwrap();
        let config = "[core]\n\tbare = false\n[remote \"origin\"]\n\turl = ../remote.git\n\tfetch = +refs/heads/*:refs/remotes/origin/*\n[remote \"nas\"]\n\turl = //nas/git/shop.git\n[remote \"lan\"]\n\turl = http://192.168.1.5/git/shop.git\n[remote \"hub\"]\n\turl = https://github.com/a/b\n[branch \"viec\"]\n\tremote = hub\n";
        std::fs::write(dir.join(".git/config"), config).unwrap();
        let here = |c: &str| any(c, |r, _| goes_online(r, Some(&dir)));
        for (c, want) in [("git fetch", false), ("git pull", false), ("git push", false), ("git push origin main", false), ("git push nas main", false), ("git push lan main", false), ("git push hub main", true), ("git fetch --all", true), ("git remote show hub", true), ("git remote show origin", false), ("git push https://github.com/a/b", true), ("npx tsc --noEmit", false), ("npx khong-co-o-day", true), ("npx tsc@latest", true)] {
            assert_eq!(here(c), want, "{c}");
        }
        std::fs::write(dir.join(".git/HEAD"), "ref: refs/heads/viec\n").unwrap();
        assert!(here("git push") && here("git pull"));
        let _ = std::fs::remove_dir_all(dir);
        for c in ["yarn --version", "yarn --help", "curl http://api:3000/health", "curl -s api:3000/health", "docker compose exec web curl http://db:5432", "nc -l 8080", "curl file:///C:/a.txt", "pip install ./x.whl --no-deps", "python -m pip install dist/x-1.0.whl --no-deps"] {
            assert!(!online(c), "{c}");
        }
        for c in ["ssh may-chu ls", "curl $URL", "curl https://${HOST}/x", "pip install ./x.whl", "nc -z a.vn 443"] {
            assert!(online(c), "{c}");
        }
        let server = "const app = express();\nconst cho = await fetch('http://localhost:1/x');\napp.get('/tra', async (q, r) => {\n  r.json(await fetch('https://api.a.vn/x'));\n});\napp.post('/y', async (q, r) => r.json(await fetch('https://api.a.vn/y')));\napp.listen(3000);\n";
        assert!(serves(server) && text_goes_online(server, false) && !text_goes_online(&at_top(server, false), false));
        assert!(!text_clears_data(&at_top("test('giỏ hàng', async () => { await db.query('DELETE FROM cart'); });", false)));
        assert!(text_goes_online(&at_top(&server.replace("http://localhost:1", "https://a.vn"), false), false));
        for (t, given, want) in [
            ("import urllib.request as u; print(u.urlopen('https://a.vn').read())", true, true),
            ("import urllib.request, sys; urllib.request.urlopen(sys.argv[1])", true, true),
            ("const r = await fetch(process.env.API + '/x')", false, false),
            ("const r = await fetch('https://api.a.vn/x')", false, true),
            ("const r = await fetch('http://localhost:3000/x')", true, false),
            ("print('https://a.vn')", true, false),
            ("import json; print(json.dumps({}))", true, false),
        ] {
            assert_eq!(text_goes_online(t, given), want, "{t}");
        }
    }

    #[test]
    fn data_is_deleted_without_a_file_going_away() {
        let clears = |c: &str| any(c, clears_data);
        for c in [
            "sqlite3 kho.db \"DELETE FROM khach\"", "psql -c 'DROP TABLE khach'", "mysql shop -e \"TRUNCATE don_hang\"", "redis-cli FLUSHALL", "redis-cli -n 1 del khach:1", "echo 'delete from khach' | sqlite3 kho.db", "mongosh shop --eval 'db.khach.deleteMany({})'", "npx prisma migrate reset --force", "php artisan migrate:fresh",
            "docker volume rm shop_db", "docker compose down -v", "python manage.py flush --no-input", "dropdb shop", "aws s3 rm s3://a/b --recursive",
        ] {
            assert!(clears(c), "{c}");
        }
        for c in ["sqlite3 kho.db 'SELECT * FROM khach'", "psql -c \"INSERT INTO khach VALUES (1)\"", "redis-cli get a", "docker compose down", "docker volume ls", "echo 'delete from khach'", "npx prisma migrate dev", "python manage.py migrate", "mysql -e 'show tables'"] {
            assert!(!clears(c), "{c}");
        }
        for t in ["c.execute('DELETE FROM khach')", "db.execute(\"\"\"\nDELETE FROM don WHERE ngay < 1\n\"\"\")", "cur.execute(\"drop table if exists khach\")", "await prisma.user.deleteMany()", "db.khach.delete_many({})", "Khach.objects.all().delete()", "Base.metadata.drop_all(engine)"] {
            assert!(text_clears_data(t), "{t}");
        }
        for t in ["# delete from the list\nitems.pop()", "df.drop(columns=['a'])", "f.truncate()", "x = {'delete': 1}", "SELECT * FROM khach", "os.remove('a.txt')"] {
            assert!(!text_clears_data(t), "{t}");
        }
        // What stands in the file that is given to the client.
        let dir = std::env::temp_dir().join(format!("puni-beyond-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("xoa.sql"), "BEGIN;\nDELETE FROM khach;\nCOMMIT;\n").unwrap();
        std::fs::write(dir.join("tao.sql"), "CREATE TABLE khach (id int);\n").unwrap();
        for (c, want) in [("psql shop -f xoa.sql", true), ("sqlite3 a.db < xoa.sql", true), ("cat xoa.sql | sqlite3 a.db", true), ("sqlite3 a.db '.read xoa.sql'", true), ("psql shop -f tao.sql", false)] {
            assert_eq!(runs(c, Dialect::Posix, Some(&dir)).iter().any(|r| clears_data(r, c)), want, "{c}");
        }
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_setup_is_one_by_its_name_or_its_switches() {
        let sets = |c: &str| any(c, |r, _| sets_up(r));
        for c in ["./setup.exe /S", "./s.exe /S", "msiexec /i app.msi /qn", "start VSCodeUserSetup-x64.exe", "Start-Process .\\\\chrome_installer.exe", "./python-3.12-amd64.exe /quiet", "Add-AppxPackage app.msix"] {
            assert!(sets(c), "{c}");
        }
        for c in ["./target/debug/app.exe --quiet", "C:/Tools/curl.exe --silent http://localhost", "node setup.js", "python setup.py build", "./app.exe", "bash install.sh", "cargo install --list", "start index.html", "./target/debug/app.exe --verbose"] {
            assert!(!sets(c), "{c}");
        }
    }
}
