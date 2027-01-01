//! Shell sessions behind the `exec`, `exec_session` and `list_exec_sessions`
//! tools. `exec` starts a session and waits for it; a command that takes
//! longer keeps going in the background and reports back when it ends. Each
//! process tree lives in a Job Object, so terminate and timeouts kill
//! grandchildren too. A program that was opened (`Start-Process notepad`)
//! outlives a command that ended by itself.

use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::io::Read;
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::io::AsyncWriteExt;
use tokio::sync::{oneshot, Mutex, Notify};

use crate::coding::command_risk::{self, Dialect};
use crate::coding::hooks::first_place;
use crate::rules::net::{Net, Told};
use crate::tools::output;
use crate::tools::shell_env::{self, decode_output};
use crate::tools::{shell_pick, shell_pipes};

/// How long `exec` waits before a command moves to the background.
pub const DEFAULT_YIELD_MS: u64 = 120_000;
pub const MAX_YIELD_MS: u64 = 600_000;
/// A look at a session that is still running.
pub const DEFAULT_POLL_MS: u64 = 5_000;
pub const DEFAULT_WAIT_FOR_MS: u64 = 30_000;
pub const DEFAULT_UNTIL_EXIT_MS: u64 = 600_000;
pub const MAX_WAIT_MS: u64 = 1_800_000;
pub const DEFAULT_MAX_OUTPUT_CHARS: usize = 16_000;
pub const MAX_OUTPUT_CHARS: usize = 50_000;
/// Unread output kept per session; older text is dropped (and counted).
const MAX_PENDING_CHARS: usize = 2_000_000;
/// CreateProcess takes 32,767 characters; longer commands go through a file.
const MAX_COMMAND_LINE: usize = 24_000;
/// How long a program may take to read what is typed into it.
const READS_WITHIN: Duration = Duration::from_secs(5);
/// Git Bash silently cuts an argument after about 8,000 characters, runs what
/// is left and says 0.
const MAX_BASH_SCRIPT: usize = 6_000;
/// Processor time between two looks (half a second) that counts as work: a
/// program that waits uses none, or next to none.
const BUSY_MS: u64 = 40;

#[derive(Clone, PartialEq, Eq, Debug)]
pub enum ShellKind {
    /// Windows PowerShell 5.1.
    PowerShell,
    /// PowerShell 7 or newer.
    Pwsh(PathBuf),
    Cmd,
    /// Git for Windows' bash.
    Bash(PathBuf),
}

impl ShellKind {
    pub fn label(&self) -> &'static str {
        match self {
            ShellKind::PowerShell => "Windows PowerShell 5.1",
            ShellKind::Pwsh(_) => "PowerShell 7",
            ShellKind::Cmd => "cmd.exe",
            ShellKind::Bash(_) => "Git Bash",
        }
    }
}

pub struct ExecSpec {
    pub command: String,
    pub shell: ShellKind,
    pub cwd: PathBuf,
    /// Full environment for the child (the parent's is cleared).
    pub env: Vec<(String, String)>,
    /// Hard runtime limit; `None` = unlimited.
    pub max_runtime: Option<Duration>,
    /// Seconds of output silence that count as idle; 0 disables.
    pub idle_timeout: u64,
    pub idle_terminate: bool,
    pub keep_stdin: bool,
    /// The session (chat) the command belongs to; empty for the user's own.
    pub owner: String,
    /// Keeps it to the owner's rules while it runs.
    pub net: Option<Arc<Net>>,
}

#[derive(Default)]
struct Output {
    pending: String,
    dropped: usize,
    last_output: Option<Instant>,
    /// It printed what servers print once they are up. (Builds and tests that
    /// name an address do so too: [`Watch::is_up`].)
    ready: bool,
    /// ... or that it watches files for changes, and so never ends by itself.
    watching: bool,
    /// ... or that it waits for connections itself.
    listens: bool,
    /// The end of all it has printed; empty: nothing at all.
    tail: String,
    /// When its programs last did anything, as Windows counts it (`proc::Done`),
    /// or were computing.
    last_act: Option<Instant>,
}

impl Output {
    /// What new text tells about the program.
    fn learn(&mut self, text: &str) {
        self.ready = self.ready || shell_pick::says_ready(text);
        self.watching = self.watching || shell_pick::says_watching(text);
        self.listens = self.listens || shell_pick::says_listening(text);
        if text.contains("ScriptContainedMaliciousContent") {
            REFUSED.store(true, Ordering::Relaxed);
        }
    }
}

#[derive(Default, Clone)]
struct Finish {
    exit_code: Option<i32>,
    /// About programs the command left behind when it ended.
    left: Option<String>,
    reason: String, // exit | max_runtime | idle_timeout | terminated | execution_error
}

struct Session {
    command: String,
    cwd: String,
    owner: String,
    started: Instant,
    max_runtime: Option<Duration>,
    /// The time limit does not count any more ([`ExecSessionManager::lift_limit`]).
    lifted: Arc<AtomicBool>,
    idle_timeout: u64,
    out: Arc<std::sync::Mutex<Output>>,
    finish: Arc<std::sync::Mutex<Option<Finish>>>,
    changed: Arc<Notify>,
    stdin: Stdin,
    kill: Arc<Notify>,
    /// What happens with the result when nobody collects it.
    report: Report,
    /// A task waits for the end and reports it.
    reported: bool,
    net: NetOf,
    job: std::sync::Weak<crate::proc::Job>,
}

/// What is typed into a command goes through here, not under the lock of all
/// sessions: a program that does not read would hold every one of them up.
type Stdin = Arc<Mutex<Option<tokio::process::ChildStdin>>>;

/// The net of a command: one that began without can get it later.
type NetOf = Arc<std::sync::Mutex<Option<Arc<Net>>>>;

fn net_of(n: &NetOf) -> Option<Arc<Net>> {
    n.lock().unwrap_or_else(|p| p.into_inner()).clone()
}

/// What to do when a background command ends.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Report {
    /// Tell the model at once (a new turn when the chat is idle).
    Wake,
    /// The user stopped the turn: tell it with their next message.
    Hold,
    /// The chat started over: nobody wants to know.
    Drop,
}

pub struct Poll {
    pub output: String,
    pub dropped_chars: usize,
    pub done: bool,
    pub exit_code: Option<i32>,
    pub reason: String,
    pub elapsed_s: f64,
    pub remaining_s: Option<f64>,
    pub idle_s: f64,
    pub idle_timeout: u64,
    pub stdin_closed: bool,
    /// About programs the command left behind when it ended.
    pub left: Option<String>,
    /// What the net below the owner's rules stopped or undid, once it is over.
    pub told: Told,
}

/// A background command that ended before anybody collected its result.
pub struct Finished {
    pub command: String,
    pub owner: String,
    pub report: Report,
    pub poll: Poll,
}

/// What is known of a running command, to judge what is typed into it.
#[derive(Debug, Clone)]
pub struct Typing {
    /// As the model wrote it.
    pub command: String,
    pub dialect: Dialect,
    /// Where a shell in it stands by now; `None` when that cannot be told.
    pub cwd: Option<PathBuf>,
    /// The line that was begun and not sent off yet.
    pub begun: String,
}

/// By session id. Not in the manager: whether a call needs a question is
/// decided where nothing can be waited for.
static TYPING: std::sync::Mutex<BTreeMap<String, Typing>> = std::sync::Mutex::new(BTreeMap::new());

pub fn typing(id: &str) -> Option<Typing> {
    TYPING.lock().unwrap_or_else(|p| p.into_inner()).get(id).cloned()
}

pub fn set_typing(id: &str, t: Typing) {
    TYPING.lock().unwrap_or_else(|p| p.into_inner()).insert(id.to_string(), t);
}

#[derive(Default)]
pub struct ExecSessionManager {
    sessions: Mutex<HashMap<String, Session>>,
    /// The last sessions that are gone: id → what became of them.
    gone: std::sync::Mutex<VecDeque<(String, String)>>,
}

/// How long to wait before returning.
pub enum Wait {
    /// Return after this many ms, or earlier when the process exits.
    Yield(u64),
    /// Return when `text` appears in new output, the process exits, or `ms` pass.
    For(String, u64),
    /// Return when the process exits or `ms` pass.
    UntilExit(u64),
}

/// To wait for a session without holding the manager.
#[derive(Clone)]
pub struct Watch {
    out: Arc<std::sync::Mutex<Output>>,
    finish: Arc<std::sync::Mutex<Option<Finish>>>,
    changed: Arc<Notify>,
    started: Instant,
    job: std::sync::Weak<crate::proc::Job>,
}

impl Session {
    /// It still runs, and its end will be reported.
    fn will_tell(&self) -> bool {
        // (The model was told that it is a server, or it looks like one now.)
        let stays = || self.lifted.load(Ordering::SeqCst) || shell_pick::is_server(&self.command) || self.watch().is_up() && !shell_pick::ends_by_itself(&self.command);
        self.reported && self.report == Report::Wake && self.finish.lock().is_ok_and(|f| f.is_none()) && !stays()
    }

    fn watch(&self) -> Watch {
        Watch { out: self.out.clone(), finish: self.finish.clone(), changed: self.changed.clone(), started: self.started, job: self.job.clone() }
    }
}

impl Watch {
    pub fn is_done(&self) -> bool {
        self.finish.lock().map(|f| f.is_some()).unwrap_or(true)
    }

    /// For how long the command has run.
    pub fn age(&self) -> Duration {
        self.started.elapsed()
    }

    /// Whether unread output satisfies `f`.
    pub fn output_has(&self, f: impl Fn(&str) -> bool) -> bool {
        self.out.lock().map(|o| f(&o.pending)).unwrap_or(false)
    }

    /// The last line it has printed so far; empty: none.
    pub fn last_line(&self) -> String {
        let tail = self.out.lock().map(|o| o.tail.clone()).unwrap_or_default();
        output::tidy(&tail).lines().rev().map(str::trim).find(|l| !l.is_empty()).unwrap_or("").chars().take(160).collect()
    }

    /// For how long it has printed nothing, once it printed that it is ready.
    pub fn quiet_since_ready(&self) -> Option<Duration> {
        self.out.lock().ok().filter(|o| o.ready).and_then(|o| o.last_output).map(|t| t.elapsed())
    }

    /// Whether it is a server that is up: it has said so, and one of its
    /// programs does wait for connections. What only watches files has no port,
    /// and that of others belongs to somebody else: to Windows itself
    /// (`HttpListener`, IIS), to Docker, to WSL. There its own words count, once
    /// nothing has followed them for a while.
    pub fn is_up(&self) -> bool {
        let Some(quiet) = self.quiet_since_ready() else { return false };
        let (watching, listens) = self.out.lock().map_or((false, false), |o| (o.watching, o.listens));
        watching && quiet >= Duration::from_secs(5) || listens && quiet >= Duration::from_secs(20) || self.serves()
    }

    pub fn serves(&self) -> bool {
        self.job.upgrade().is_some_and(|j| j.listens())
    }

    /// For how long it has neither printed nor done anything. Nothing when that
    /// cannot be told.
    pub fn idle(&self) -> Duration {
        self.out.lock().ok().and_then(|o| Some(o.last_output?.max(o.last_act?))).map_or(Duration::ZERO, |t| t.elapsed())
    }

    /// The question its output ends with, as a program shows it that waits for
    /// something to be typed; empty when it has printed nothing at all (it may
    /// ask at the console alone, as `getpass` does). `None`: neither, or it is a
    /// server.
    pub fn asks(&self) -> Option<String> {
        let o = self.out.lock().ok().filter(|o| !o.ready)?;
        // (What asks leaves its line open.)
        let line = o.tail.rsplit(['\n', '\r']).next().unwrap_or("").trim();
        (o.tail.is_empty() || is_question(line)).then(|| line.to_string())
    }

    /// Waits for new output or the end, at most until `until`.
    pub async fn change(&self, until: tokio::time::Instant) {
        let notified = self.changed.notified();
        if self.is_done() {
            return;
        }
        // A missed wake-up costs at most this long.
        let soon = tokio::time::Instant::now() + Duration::from_millis(500);
        let _ = tokio::time::timeout_at(until.min(soon), notified).await;
    }

    pub async fn done(&self) {
        while !self.is_done() {
            self.change(tokio::time::Instant::now() + Duration::from_secs(3600)).await;
        }
    }
}

/// "Enter host password for user 'x':", "Continue? [y/N]".
fn is_question(line: &str) -> bool {
    let l = line.to_lowercase();
    l.chars().count() < 200 && (l.ends_with([':', '?']) || ["[y/n]", "(y/n)", "[yes/no]", "(yes/no", "press any key", "press enter"].iter().any(|m| l.contains(m)))
}

/// Reports the true result of a PowerShell command. Left to itself, 5.1 says
/// 0 for `cargo check; Write-Output done` on broken code, 1 for every failing
/// program whatever its code, and 1 for a program that worked but wrote to
/// stderr under `2>&1`. (`__t`: the state of a rewritten `&&` chain; `__w`,
/// `__s`, `__z`: see [`POWERSHELL_51_OLD`]. In the strict mode of a script a
/// variable that nobody has set is an error.)
pub(crate) const POWERSHELL_END: &str = "$__q=$?; Set-StrictMode -Off; if($__w.Count+$__s.Count){& $__z}; if($LASTEXITCODE){exit $LASTEXITCODE}; if($__t -eq $false){exit 1}; if(-not $__q -and -not ($null -ne $LASTEXITCODE -and $Error.Count -and $Error[0].FullyQualifiedErrorId -like 'NativeCommandError*')){exit 1}";
pub(crate) const POWERSHELL_START: &str = "$OutputEncoding = [Console]::OutputEncoding = [Console]::InputEncoding = New-Object System.Text.UTF8Encoding $false; $ProgressPreference = 'SilentlyContinue'";
/// 5.1 reads files in the PC's old code page and writes `>` in UTF-16, which
/// ruins Vietnamese text and what other programs are to read. Its own UTF-8
/// would begin with a BOM, on which Node and Python stumble: the encoding it
/// takes for `utf8` is replaced by one without. But Excel reads a CSV without a
/// BOM in that old code page: `Export-Csv -Encoding UTF8` gets 5.1's own one
/// back. (What stands for a default value is asked each time a cmdlet begins,
/// and gives no value here.)
const POWERSHELL_51_FILES: &str = "; $__f=[Text.Encoding].GetField('utf8Encoding',[Reflection.BindingFlags]'NonPublic,Static'); $__m=[Text.Encoding]::UTF8; $__n=$OutputEncoding; if($__f){$__f.SetValue($null,$__n)}; foreach($__c in 'Out-File','Set-Content','Add-Content','Get-Content','Select-String','Import-Csv','Export-Csv'){$PSDefaultParameterValues[$__c+':Encoding']='utf8'}; if($__f){foreach($__c in 'Out-File','Set-Content','Add-Content'){$PSDefaultParameterValues[$__c+':OutBuffer']={$__f.SetValue($null,$__n)}}; $PSDefaultParameterValues['Export-Csv:OutBuffer']={$__a=$args[0]; $__f.SetValue($null,$(if($__a.BoundParameters -contains 'Encoding' -and $__a.BoundDefaultParameters -notcontains 'Encoding'){$__m}else{$__n}))}}";
/// Files that are not in UTF-8 (a CSV of Excel, an old .ini or .bat): read as if
/// they were, every accented letter comes out as U+FFFD, and is lost once the text
/// is written back. So what stands for `-Encoding` is asked for each file: one
/// without a mark whose bytes are no UTF-8 is read in the PC's old code page. The
/// bytes decide, all of them as long as they are ASCII (`$__k`: 0 only ASCII or no
/// text, 1 UTF-8, 2 old; whether U+FFFD stands in it). Which files it is about
/// (`$__g`) only the cmdlet knows that begins just now (`$__e`): a default value is
/// not told. Files that come through a pipe are not known yet and count as UTF-8.
///
/// Such a file is written in its code page again only where every letter comes
/// back out of it the same: .NET puts the nearest one for what it lacks (`a` for
/// `ă`), without a word. The text of a `-Value` is there to be tried, that of a
/// pipe is not: it is written in UTF-8 first (what it is added to is made UTF-8
/// before, `$__v`), and at the end (`$__y`), or before a cmdlet that is told an
/// encoding of its own, the whole file goes back to the old code page, or stays
/// and is told. `$__z` does that and says what was lost all the same, also when
/// `exit` or an error ends the command early (`PowerShell.Exiting`; a `finally`
/// does not work any more there).
///
/// A program that the command starts behind such a change must find the file as
/// it is to stay, and a server never comes to the end. So while a file waits in
/// UTF-8, PowerShell asks `$__l` each time it looks up a command, and that puts
/// it back first and says at once what is to be said. Not for the cmdlets that
/// ask `$__e` themselves or have nothing to do with files (a loop would write the
/// file twice each time), nor while a pipeline with it still runs (`$__j`, the
/// innermost last; `$__d` takes away what has ended). A method of .NET
/// (`[IO.File]::…`) is not looked up: it still finds the file in UTF-8.
///
/// A file that begins with the BOM keeps it when it is written anew (`$__b`,
/// asked by way of `-OutBuffer`): Excel and 5.1 itself need it.
/// (`$__w`: the files written. `-and` and `-or` bind alike in PowerShell: mind
/// the brackets.)
const POWERSHELL_51_OLD: &str = "; $__o=[Text.Encoding]::Default; $__u=New-Object Text.UTF8Encoding $false; $__w=@{}; $__j=New-Object Collections.ArrayList; $__s=New-Object Collections.ArrayList; \
    $__c=[Reflection.BindingFlags]'NonPublic,Instance'; $__x=$ExecutionContext.GetType().GetField('_context',$__c); if($__x){$__x=$__x.GetValue($ExecutionContext); $__p=$__x.GetType().GetProperty('CurrentCommandProcessor',$__c)}; if($__p){$__h=$__p.PropertyType.GetProperty('Command',$__c)}; \
    $__k={param($p,$m,$all,$end) $r=0; $z=$false; $at=[long]0; $s=[IO.File]::Open($p,'Open','Read','ReadWrite, Delete'); \
    try{$l=$s.Length; if($end){$at=$s.Seek([Math]::Max(0,$l-$m),0); $m=$l}; $b=[byte[]]::new([int][Math]::Min(1048576,$l+1)); $c=[char[]]::new($b.Length+4); $d=$__u.GetDecoder(); \
    while($r -le [int]$all -and $at -lt $m -and ($n=$s.Read($b,0,$b.Length)) -gt 0){\
    if([Array]::IndexOf($b,[byte]0,0,$n) -ge 0 -or ($at -eq 0 -and $n -gt 1 -and '239 187','255 254','254 255' -contains ('{0} {1}' -f $b[0],$b[1]))){break}; \
    $k=$d.GetChars($b,0,$n,$c,0,$at+$n -ge $l); \
    if($__u.GetByteCount($c,0,$k)-$n -gt $(if($at+$n -lt $l){3}else{0})){if($r -eq 0){$t=[string]::new($c,0,$k); $r=if([regex]::Matches($t,'\\uFFFD').Count -ge [regex]::Matches($t,'[^\\x00-\\x7F\\uFFFD]').Count){2}else{1}}}\
    else{if($k -lt $n){$r=1}; if([Array]::IndexOf($c,[char]0xFFFD,0,$k) -ge 0){$z=$true}}; $at+=$n}}catch{$s.Dispose(); throw}; $s.Dispose(); $r; $z}; \
    $__g={param($i,$has) if($has -notcontains 'Stream'){$n=0; foreach($g in $(if($i.GetType().Name -eq 'OutFileCommand'){$i.FilePath}else{$i.Path})){if($g -and $n -lt 200){$f=$ExecutionContext.SessionState.Path.GetUnresolvedProviderPathFromPSPath($g); if($g -match '[*?[]' -and -not [IO.File]::Exists($f)){$y=$null; $f=$ExecutionContext.SessionState.Path.GetResolvedProviderPathFromPSPath($g,[ref]$y)}; \
    if(@($f).Count -gt 200){$f=$f[0..199]}; foreach($f in $f){if([IO.Path]::IsPathRooted($f)){$n++; $f}}}}}}; \
    $__v={param($f,$back) if(([IO.FileInfo]$f).Length -gt 64MB){return $false}; $b=[IO.File]::ReadAllBytes($f); if($back){$t=$__u.GetString($b); if($__u.GetByteCount($t) -ne $b.Length){return $true}; $c=$__o.GetBytes($t); $y=[string]::Equals($__o.GetString($c),$t)}\
    else{$t=$__o.GetString($b); $c=$__u.GetBytes($t); $y=[Linq.Enumerable]::SequenceEqual([byte[]]$__o.GetBytes($t),$b)}; \
    if($back -and -not $y -and $f -match '\\.[ct]sv$' -and $t[0] -ne [char]0xFEFF){$c=[byte[]]::new($b.Length+3); $__m.GetPreamble().CopyTo($c,0); $b.CopyTo($c,3)}elseif(-not $y){return $false}; \
    if($c.Length -ne $b.Length){$s=[IO.File]::Open($f,'Open','Write','Read'); $s.Write($c,0,$c.Length); $s.SetLength($c.Length); $s.Dispose()}; $y}; \
    $__y={param($f) $__w[$f]='new'; if([IO.File]::Exists($f)){try{if(& $__v $f $true){return}}catch{$global:Error.RemoveAt(0)}; \
    [void]$__s.Add('PUNI: '+[IO.Path]::GetFileName($f)+' was in the old code page of this PC (windows-'+$__o.CodePage+'), which lacks letters of its new text: it is in UTF-8 now'+$(if($f -match '\\.[ct]sv$'){', with a byte order mark for Excel'})+'. A program that reads it in the old one will show accents wrong.')}}; \
    $__d={while($n=$__j.Count){$y=$__j[$n-1]; if($y.GetType().GetField('disposed',$__c).GetValue($y)){$__j.RemoveAt($n-1)}else{break}}}; \
    $__l={param($n) if($n -notmatch '^(set-strictmode|(get|set|add)-content|gc|sc|ac|cat|type|out-\\w+|write-\\w+|echo|select-string|sls|(import|export)-csv|(foreach|where|select|sort|measure|new)-object|foreach|where|select|sort|%|\\?|(join|split|test)-path|get-date)$'){\
    & $__d; if(-not $__j.Count){$ExecutionContext.InvokeCommand.PreCommandLookupAction=$null; foreach($f in @($__w.Keys)){if($__w[$f] -eq 'old'){& $__y $f}}; foreach($n in $__s){[Console]::WriteLine($n)}; $__s.Clear()}}}; \
    $__b={param($a,$i,$w) $n=$__n; try{$i=$__h.GetValue($i,$null); $has=@($a.BoundParameters); $own=$has -contains 'Encoding' -and $a.BoundDefaultParameters -notcontains 'Encoding'; $h=$i.GetType().Name; \
    foreach($f in @(& $__g $i $has)){if($own -and $__w[$f] -eq 'old'){& $__y $f}; if($w -and $h -ne 'AddContentCommand' -and $has -notcontains 'Append' -and [IO.File]::Exists($f)){$s=[IO.File]::Open($f,'Open','Read','ReadWrite, Delete'); if($s.ReadByte() -eq 239 -and $s.ReadByte() -eq 187){$n=$__m}; $s.Dispose()}}; \
    if($own -and $h -eq 'ExportCsvCommand'){$n=$__m}}catch{$global:Error.RemoveAt(0)}; if($w -and $__f){$__f.SetValue($null,$n)}}; \
    $__e={param($a,$i,$w) $v='utf8'; $f=$null; try{$i=$__h.GetValue($i,$null); $h=$i.GetType().Name; $has=@($a.BoundParameters); $found=@(); $old=@(); \
    $add=$h -eq 'AddContentCommand' -or $has -contains 'Append'; $most=if($has -contains 'Tail' -or $has -contains 'TotalCount'){1MB}elseif($add){4MB}else{[long]::MaxValue}; \
    $all=@(& $__g $i $has); foreach($f in $all){$new=$w -and -not $__w.ContainsKey($f); $r=0,$false; if([IO.File]::Exists($f)){$r=& $__k $f $most $new ($has -contains 'Tail')}; $found+=$r[0]; if($r[0] -eq 2){$old+=$f}elseif($new){$__w[$f]=if($r[1]){'lost'}else{'new'}}}; \
    if($old -and -not $w){if($found -notcontains 1){$v='default'}elseif($h -ne 'SelectStringCommand'){[void]$__s.Add('PUNI: some of the files that were read together are not in UTF-8, and their letters came out as U+FFFD. Read those one by one.')}}\
    elseif($old){$t=if($has -contains 'Value'){-join $(foreach($y in $i.Value){foreach($y in $y){[string]$y}})}; if($null -ne $t -and $old.Count -eq $found.Count -and [string]::Equals($__o.GetString($__o.GetBytes($t)),$t)){return 'default'}; \
    foreach($f in $old){if(-not $add){$__w[$f]='old'}elseif($__w[$f] -isnot [long]){$l=([IO.FileInfo]$f).Length; try{$y=& $__v $f $false}catch{$global:Error.RemoveAt(0); $y=$false}; $__w[$f]=if($y){'old'}else{$l}}}}; \
    foreach($f in $all){if($__w[$f] -eq 'old'){& $__d; $y=$i.CommandRuntime; [void]$__j.Add($y.GetType().GetProperty('PipelineProcessor',$__c).GetValue($y,$null)); $ExecutionContext.InvokeCommand.PreCommandLookupAction=$__l; break}}\
    }catch{$global:Error.RemoveAt(0); if($w -and $f -is [string] -and -not $__w.ContainsKey($f)){$__w[$f]='new'}}; $v}; \
    $__z={Set-StrictMode -Off; foreach($f in @($__w.Keys)){try{$n='PUNI: '+[IO.Path]::GetFileName($f)+' '; if($__w[$f] -eq 'old'){& $__y $f}; if([IO.File]::Exists($f)){$l=([IO.FileInfo]$f).Length; \
    if($__w[$f] -is [long]){if($l -gt $__w[$f]){$n+'is in the old code page of this PC (windows-'+$__o.CodePage+'), and what was added is in UTF-8: if there are accents in it, the file has both now. Write it anew in one of them.'}}\
    elseif($__w[$f] -eq 'new' -and $l -lt 32MB -and (& $__k $f 32MB $true)[1]){$n+'has the sign U+FFFD in it now, which it did not have before: letters were lost. The text may come from a file that is not in UTF-8; read that one with -Encoding Default.'}}}catch{$global:Error.RemoveAt(0)}}; $__s|Select-Object -Unique; $__w.Clear(); $__s.Clear()}; \
    if($__h){foreach($__i in 'Get-Content','Select-String','Import-Csv'){$PSDefaultParameterValues[$__i+':OutBuffer']={$__i=$__p.GetValue($__x,$null); & $__b $args[0] $__i}}; foreach($__i in 'Out-File','Set-Content','Add-Content','Export-Csv'){$PSDefaultParameterValues[$__i+':OutBuffer']={$__i=$__p.GetValue($__x,$null); & $__b $args[0] $__i $true}}; \
    if($__o.CodePage -ne 65001){Register-EngineEvent PowerShell.Exiting -SupportEvent -Action {foreach($l in & $__z){[Console]::WriteLine($l)}}; foreach($__i in 'Get-Content','Select-String','Import-Csv'){$PSDefaultParameterValues[$__i+':Encoding']={$__i=$__p.GetValue($__x,$null); & $__e $args[0] $__i}}; foreach($__i in 'Out-File','Set-Content','Add-Content','Export-Csv'){$PSDefaultParameterValues[$__i+':Encoding']={$__i=$__p.GetValue($__x,$null); & $__e $args[0] $__i $true}}}}";
/// The BOM of 5.1 for all that the command writes in UTF-8, see [`only_csv`].
const POWERSHELL_51_MARK: &str = "; $__n=$__m; if($__f){$__f.SetValue($null,$__n)}";

/// An antivirus refused a command of PowerShell. The lines of
/// [`POWERSHELL_51_OLD`] look into PowerShell itself: should one ever take
/// offence at them, every command would fail, so they stay away from then on.
static REFUSED: AtomicBool = AtomicBool::new(false);

/// Whether a PowerShell command (in small letters) may read or write text files
/// through its cmdlets, itself or in a script it starts.
fn handles_files(low: &str) -> bool {
    let rest = low.replace("2>&1", "").replace("2>$null", "");
    ["content", "out-file", "select-string", "csv", ">", ".ps1", "invoke-expression", "import-module"].iter().any(|w| rest.contains(w))
        || rest.split(|c: char| !(c.is_alphanumeric() || matches!(c, '-' | '_'))).any(|w| matches!(w, "gc" | "cat" | "type" | "sc" | "ac" | "sls" | "iex" | "tee" | "tee-object"))
}

/// Whether a PowerShell command writes nothing but CSV files, and asks for
/// UTF-8 (`… | Set-Content a.csv -Encoding UTF8`): it is for Excel, then.
fn only_csv(command: &str, cwd: &std::path::Path) -> bool {
    let low = command.to_ascii_lowercase();
    if !low.contains(".csv") || !low.contains("utf8") {
        return false;
    }
    let written = command_risk::touched_paths(command, Dialect::PowerShell, Some(cwd));
    !written.is_empty() && written.iter().all(|p| p.extension().is_some_and(|e| e.eq_ignore_ascii_case("csv"))) && !command_risk::writes_unseen(command, Some(cwd))
}

/// Which npm is meant, for a PowerShell command that calls one. Windows'
/// PowerShell takes any file of that name further up in the PATH, also one it
/// cannot run: it opens it in the editor, and nothing says that no test has
/// run. Of the two starters beside the real one `npm.ps1` is taken: `npm.cmd`
/// has cmd.exe read the arguments once more, and `--grep "login|cart"` starts
/// a program `cart`. But an older one loses the `--` of `npm test -- -u`.
fn node_tools(command: &str, path: impl Fn() -> String) -> String {
    let part = |c: Option<char>| c.is_some_and(|c| c.is_alphanumeric() || matches!(c, '_' | '-' | '.' | '\\' | '/'));
    let calls = |name: &str| command.match_indices(name).any(|(i, _)| !part(command[..i].chars().next_back()) && !part(command[i + name.len()..].chars().next()));
    let called: Vec<&str> = ["npm", "npx", "pnpm", "yarn"].into_iter().filter(|n| calls(n)).collect();
    // (Who changes the PATH in the command means what stands there then.)
    if called.is_empty() || command.to_ascii_lowercase().contains("$env:path") {
        return String::new();
    }
    let path = path();
    let found = |name: &str| {
        let dirs = path.split(';').map(|d| std::path::Path::new(d.trim().trim_matches('"')));
        let cmd = dirs.filter(|d| d.is_absolute()).find_map(|d| ["exe", "cmd"].iter().map(|e| d.join(format!("{name}.{e}"))).find(|p| p.is_file())).filter(|p| p.extension().is_some_and(|e| e == "cmd"))?;
        let script = cmd.with_extension("ps1");
        let text = std::fs::read_to_string(&script).unwrap_or_default();
        // (Since npm 10.9 it reads the line it was called with.)
        let whole = text.contains("ScriptPosition") || !text.is_empty() && !command.contains(" -- ");
        Some(if whole { script } else { cmd })
    };
    called.into_iter().filter_map(|n| Some(format!("; Set-Alias {n} '{}'", found(n)?.to_string_lossy().replace('\'', "''")))).collect()
}

/// Said in front of a Bash command, on its first line. `codes`: what
/// [`shell_pipes::keep_codes`] needs.
fn bash_start(command: &str, codes: &str, python3: impl Fn() -> shell_env::Python3) -> String {
    let mut out: Vec<String> = Vec::new();
    let has = |words: &[&str]| words.iter().any(|w| command.contains(w));
    if !codes.is_empty() {
        out.push(codes.to_string());
    }
    out.extend(shell_pick::keep_routes(command).filter(|_| cfg!(windows)));
    // Programs of Windows would write in the console's old code page.
    if cfg!(windows) && shell_pick::needs_code_page(command) {
        out.push("chcp.com 65001 >/dev/null 2>&1".into());
    }
    // The installer of Python brings python.exe, but no python3.exe.
    if has(&["python3", "pip3", ".sh"]) {
        if let shell_env::Python3::Is(python) = python3() {
            out.push(format!("python3(){{ {python} \"$@\"; }}; export -f python3; command -v pip3 >/dev/null || {{ pip3(){{ {python} -m pip \"$@\"; }}; export -f pip3; }}"));
        }
    }
    out.join("; ")
}

/// `text` as one argument for Git Bash. Its runtime takes the command line
/// apart by rules of its own: inside quotes `\\` is one backslash wherever it
/// stands, while Rust doubles only those in front of a quote. (The text must
/// not begin like `C:`, or the rules are others.)
fn quoted_for_bash(text: &str) -> String {
    format!("\"{}\"", text.replace('\\', r"\\").replace('"', "\\\""))
}

/// A command for a cmd.exe that another one starts: everything special made
/// plain, so that the outer one passes it on as it is and changes nothing.
fn passed_on(command: &str) -> String {
    let mut out = String::with_capacity(command.len() + 16);
    // `%^TEMP%` is no variable; the `^` goes later.
    let mut after_percent = false;
    for c in command.chars() {
        if after_percent || matches!(c, '&' | '|' | '<' | '>' | '^' | '"' | '(' | ')') {
            out.push('^');
        }
        out.push(c);
        after_percent = c == '%';
    }
    out
}

/// `command` in a second cmd.exe below the first one: `dir` and `echo` go on
/// writing in the code page their cmd.exe began with, and this one begins with
/// UTF-8.
pub(crate) fn in_second_cmd(command: &str) -> String {
    format!("%ComSpec% /D /S /C ^\"{}^\"", passed_on(command))
}

/// How a command is started.
struct Start {
    program: PathBuf,
    args: Vec<String>,
    /// For cmd.exe and Git Bash, which read quotes their own way.
    raw: Option<String>,
    /// The script a long command stands in; deleted when it has run.
    file: Option<PathBuf>,
}

fn wrap_command(spec: &ExecSpec) -> std::io::Result<Start> {
    let mut file = None;
    let mut script_file = |ext: &str, text: &str| -> std::io::Result<String> {
        let dir = std::env::temp_dir().join("puni-exec");
        std::fs::create_dir_all(&dir)?;
        let path = dir.join(format!("{}.{ext}", uuid::Uuid::new_v4().simple()));
        std::fs::write(&path, text)?;
        file = Some(path.clone());
        Ok(path.to_string_lossy().into_owned())
    };
    let (program, args, raw) = match &spec.shell {
        ShellKind::PowerShell | ShellKind::Pwsh(_) => {
            let program = match &spec.shell {
                ShellKind::Pwsh(p) => p.clone(),
                _ => PathBuf::from("powershell.exe"),
            };
            let mut start = POWERSHELL_START.to_string();
            let mut command = std::borrow::Cow::Borrowed(spec.command.as_str());
            if spec.shell == ShellKind::PowerShell {
                start.push_str(POWERSHELL_51_FILES);
                let low = command.to_ascii_lowercase();
                if handles_files(&low) && !REFUSED.load(Ordering::Relaxed) {
                    start.push_str(POWERSHELL_51_OLD);
                }
                if only_csv(&spec.command, &spec.cwd) {
                    start.push_str(POWERSHELL_51_MARK);
                } else if low.contains("encoding]::utf8") {
                    // (The BOM of a file that is to have one stays until the next
                    // cmdlet that writes; `[IO.File]::WriteAllText` is none.)
                    command = shell_pick::without_mark(&spec.command);
                }
            }
            start.push_str(&node_tools(&spec.command, shell_env::current_path));
            if spec.command.contains("python3") {
                if let shell_env::Python3::Is(python) = shell_env::python3() {
                    start.push_str(&format!("; function python3{{ {python} @args }}"));
                }
            }
            // (`using …` and `param(…)` have to stay in front of everything. In a
            // file of its own the command begins anew.)
            let (first, rest) = command.split_at(first_place(&command).unwrap_or(0));
            let first = if first.is_empty() { String::new() } else { format!("{first}\n") };
            let script = format!("{first}{start}\n{rest}\n{POWERSHELL_END}");
            let script = if script.len() > MAX_COMMAND_LINE {
                let file = script_file("ps1", &format!("\u{feff}{command}"))?;
                format!("{start}\n. '{}'\n{POWERSHELL_END}", file.replace('\'', "''"))
            } else {
                script
            };
            (program, vec!["-NoLogo".into(), "-NoProfile".into(), "-NonInteractive".into(), "-ExecutionPolicy".into(), "Bypass".into(), "-Command".into(), script], None)
        }
        ShellKind::Cmd => {
            // Lines after the first one only run from a file.
            let command = spec.command.trim();
            let one = in_second_cmd(command);
            let body = if one.len() > 7_500 || command.contains('\n') { format!("\"{}\"", script_file("cmd", &format!("@echo off\r\n{}", command.replace("\r\n", "\n").replace('\n', "\r\n")))?) } else { one };
            // (By its folder: cmd.exe looks for a name in the project first, and a
            // `chcp.bat` that lies there would run with every command.)
            (PathBuf::from("cmd.exe"), Vec::new(), Some(format!("/D /S /C \"%SystemRoot%\\System32\\chcp.com 65001>nul & {body}\"")))
        }
        ShellKind::Bash(path) => {
            let command = spec.command.replace("\r\n", "\n");
            // A failed test run stays failed behind `| tail`.
            let (codes, command) = shell_pipes::keep_codes(&command);
            let script = format!("{}\n{command}", bash_start(&spec.command, codes, shell_env::python3));
            if script.len() > MAX_BASH_SCRIPT {
                (path.clone(), vec![script_file("sh", &script)?.replace('\\', "/")], None)
            } else {
                (path.clone(), Vec::new(), Some(format!("-c {}", quoted_for_bash(&script))))
            }
        }
    };
    Ok(Start { program, args, raw, file })
}

/// Reads what a command prints, until everybody who can write there is gone;
/// the receiver hears of that. On a thread of its own: a server may keep the
/// pipe open for days, and a blocking task would hold the runtime's end up.
fn listen(mut pipe: std::io::PipeReader, out: Arc<std::sync::Mutex<Output>>, finish: Arc<std::sync::Mutex<Option<Finish>>>, changed: Arc<Notify>) -> std::io::Result<oneshot::Receiver<()>> {
    let (gone, heard) = oneshot::channel();
    std::thread::Builder::new().name("exec-output".into()).spawn(move || {
        let mut buf = vec![0u8; 65_536];
        let mut carry: Vec<u8> = Vec::new();
        loop {
            let n = match pipe.read(&mut buf) {
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Ok(0) | Err(_) => break,
                Ok(n) => n,
            };
            // A program the command opened goes on talking: it is
            // listened to (or it may stumble), but nobody reads it.
            if finish.lock().is_ok_and(|f| f.is_some()) {
                continue;
            }
            carry.extend_from_slice(&buf[..n]);
            let text = take_text(&mut carry, false);
            if let Ok(mut o) = out.lock() {
                o.learn(&text);
                o.pending.push_str(&text);
                o.tail.push_str(&text);
                if o.tail.len() > 400 {
                    let mut cut = o.tail.len() - 400;
                    while !o.tail.is_char_boundary(cut) {
                        cut += 1;
                    }
                    o.tail.drain(..cut);
                }
                o.last_output = Some(Instant::now());
                if o.pending.len() > MAX_PENDING_CHARS {
                    let mut cut = o.pending.len() - MAX_PENDING_CHARS;
                    while !o.pending.is_char_boundary(cut) {
                        cut += 1;
                    }
                    o.dropped += o.pending[..cut].chars().count();
                    o.pending.drain(..cut);
                }
            }
            changed.notify_waiters();
        }
        if !carry.is_empty() {
            if let Ok(mut o) = out.lock() {
                o.pending.push_str(&take_text(&mut carry, true));
            }
        }
        let _ = gone.send(());
    })?;
    Ok(heard)
}

/// Text of the bytes read so far: whole lines, plus the start of the next
/// one as far as its characters are complete.
fn take_text(carry: &mut Vec<u8>, end: bool) -> String {
    let mut out = String::new();
    if let Some(last) = carry.iter().rposition(|b| *b == b'\n') {
        out.push_str(&decode_output(&carry[..=last]));
        carry.drain(..=last);
    }
    let valid = match std::str::from_utf8(carry) {
        Err(e) if e.error_len().is_none() && !end => e.valid_up_to(),
        _ => carry.len(),
    };
    let rest: Vec<u8> = carry.drain(..valid).collect();
    out.push_str(&decode_output(&rest));
    out
}

/// What to say about programs that still ran when their command had ended.
fn left_behind(programs: &[(u32, String)], stays: bool) -> Option<String> {
    let mut names: Vec<String> = Vec::new();
    // (Git Bash starts that one for a moment when it ends another program.)
    for (id, name) in programs.iter().filter(|(_, n)| !n.to_lowercase().starts_with("getprocaddr")) {
        if !names.iter().any(|n| n.split(" (").next() == Some(name)) && names.len() < 4 {
            names.push(if stays { format!("{name} (pid {id})") } else { name.clone() });
        }
    }
    let names = names.join(", ");
    match (names.is_empty(), stays) {
        (true, _) => None,
        (_, true) => Some(format!("still running on its own, outside PUNI: {names}")),
        (_, false) => Some(format!("left in the background and ended together with this command: {names}. To keep a server running, start it in a call of its own without &: it stays up and you get a session_id")),
    }
}

impl ExecSessionManager {
    pub fn new() -> Self {
        Self::default()
    }

    pub async fn start(&self, spec: ExecSpec) -> Result<String, String> {
        // It would only say so and run the command in C:\Windows.
        if spec.shell == ShellKind::Cmd && crate::workspaces::in_network(&spec.cwd) {
            return Err(format!("cmd.exe cannot work in {}, a folder of the network. Nothing was run. Use shell \"powershell\" or \"bash\", or name the folder by its drive letter if it has one", crate::workspaces::clean_win_path(&spec.cwd)));
        }
        let Start { program, args, raw, file } = wrap_command(&spec).map_err(|e| format!("Could not prepare the command: {e}"))?;
        let mut cmd = tokio::process::Command::new(program);
        cmd.args(&args);
        #[cfg(windows)]
        if let Some(raw) = &raw {
            cmd.raw_arg(raw);
        }
        #[cfg(not(windows))]
        let _ = &raw;
        // One pipe for both: with two, an error and the lines around it would
        // come in any order.
        let (pipe, writer) = std::io::pipe().map_err(|e| format!("Could not prepare the command: {e}"))?;
        let errors = writer.try_clone().map_err(|e| format!("Could not prepare the command: {e}"))?;
        cmd.current_dir(&spec.cwd)
            .env_clear()
            .envs(spec.env.iter().map(|(k, v)| (k.as_str(), v.as_str())))
            .stdin(if spec.keep_stdin { Stdio::piped() } else { Stdio::null() })
            .stdout(writer)
            .stderr(errors)
            .kill_on_drop(true);
        if matches!(spec.shell, ShellKind::Bash(_)) {
            cmd.env("LANG", "C.UTF-8").env("LC_ALL", "C.UTF-8");
        }
        let (mut child, job) = crate::proc::start(&mut cmd, spec.net.as_ref().and_then(|n| n.warden())).map_err(|e| format!("Failed starting {}: {e}", spec.shell.label()))?;
        // It holds our ends of the pipe for writing: the reader would never
        // see the end.
        drop(cmd);
        let job = job.map(Arc::new);
        if let Some(net) = &spec.net {
            net.started(&[]);
            job.iter().for_each(|j| net.runs_in(j));
        }
        let net: NetOf = Arc::new(std::sync::Mutex::new(spec.net));
        let (its_net, its_job) = (net.clone(), job.as_ref().map(Arc::downgrade).unwrap_or_default());
        let stdin = child.stdin.take();
        let out = Arc::new(std::sync::Mutex::new(Output { last_output: Some(Instant::now()), ..Default::default() }));
        let finish = Arc::new(std::sync::Mutex::new(None::<Finish>));
        let changed = Arc::new(Notify::new());
        let kill = Arc::new(Notify::new());
        let lifted = Arc::new(AtomicBool::new(false));
        let heard = listen(pipe, out.clone(), finish.clone(), changed.clone()).map_err(|e| format!("Could not listen to the command: {e}"))?;

        // Monitor: exit, terminate, hard runtime, idle.
        {
            let (out, finish, changed, kill, lifted) = (out.clone(), finish.clone(), changed.clone(), kill.clone(), lifted.clone());
            let deadline = spec.max_runtime.map(|d| tokio::time::Instant::now() + d);
            let (idle, idle_terminate) = (spec.idle_timeout, spec.idle_terminate);
            tokio::spawn(async move {
                let kill_tree = |job: &Option<Arc<crate::proc::Job>>| {
                    if let Some(j) = job {
                        j.terminate();
                    }
                };
                let reason;
                let mut code = None;
                // (For the rules, which may come later: who made a file?)
                let mut diary = crate::proc::Diary::default();
                let (mut acts, mut computed): (Option<u64>, u64) = (None, 0);
                let mut note = |job: &Option<Arc<crate::proc::Job>>| {
                    if let Some(j) = job {
                        diary.note(j);
                        let (now, ms) = (diary.total().acts, j.computed_ms());
                        let busy = ms.saturating_sub(std::mem::replace(&mut computed, ms)) >= BUSY_MS;
                        if acts.replace(now) != Some(now) || busy {
                            if let Ok(mut o) = out.lock() {
                                o.last_act = Some(Instant::now());
                            }
                        }
                    }
                };
                note(&job);
                loop {
                    let tick = tokio::time::sleep(Duration::from_millis(500));
                    let runtime = async {
                        match deadline.filter(|_| !lifted.load(Ordering::SeqCst)) {
                            Some(d) => tokio::time::sleep_until(d).await,
                            None => std::future::pending::<()>().await,
                        }
                    };
                    tokio::select! {
                        st = child.wait() => {
                            code = st.ok().and_then(|s| s.code());
                            reason = "exit";
                            break;
                        }
                        _ = kill.notified() => {
                            kill_tree(&job);
                            let _ = child.kill().await;
                            reason = "terminated";
                            break;
                        }
                        _ = runtime => {
                            kill_tree(&job);
                            let _ = child.kill().await;
                            reason = "max_runtime";
                            break;
                        }
                        _ = tick => {
                            note(&job);
                            if idle > 0 && idle_terminate {
                                let silent = out.lock().ok().and_then(|o| o.last_output).map(|t| t.elapsed().as_secs()).unwrap_or(0);
                                if silent >= idle {
                                    kill_tree(&job);
                                    let _ = child.kill().await;
                                    reason = "idle_timeout";
                                    break;
                                }
                            }
                        }
                    }
                }
                // Let the reader drain; a grandchild may still hold the pipe,
                // so end it after a grace period. What the command opened in a
                // window of its own stays: `notepad` holds it, too.
                let drained = tokio::time::timeout(Duration::from_secs(2), heard).await.is_ok();
                let mut left = None;
                let mut free = None;
                note(&job);
                if let Some(job) = job {
                    let stays = drained || job.has_window_program();
                    if reason == "exit" {
                        left = left_behind(&job.left(), stays);
                    }
                    if reason == "exit" && stays {
                        job.release();
                        free = Some(job);
                    } else {
                        job.terminate();
                    }
                }
                if let Some(file) = file {
                    let _ = std::fs::remove_file(file);
                }
                if let Some(net) = net_of(&net) {
                    net.keeps(diary.told());
                    net.end(free.as_ref()).await;
                }
                if let Ok(mut f) = finish.lock() {
                    *f = Some(Finish { exit_code: code, left, reason: reason.to_string() });
                }
                changed.notify_waiters();
            });
        }

        let id = format!("exec-{}", &uuid::Uuid::new_v4().simple().to_string()[..8]);
        self.sessions.lock().await.insert(
            id.clone(),
            Session {
                command: spec.command.clone(),
                cwd: spec.cwd.to_string_lossy().trim_start_matches(r"\\?\").to_string(),
                owner: spec.owner,
                started: Instant::now(),
                max_runtime: spec.max_runtime,
                lifted,
                idle_timeout: spec.idle_timeout,
                out,
                finish,
                changed,
                stdin: Arc::new(Mutex::new(stdin)),
                kill,
                report: Report::Wake,
                reported: false,
                net: its_net,
                job: its_job,
            },
        );
        Ok(id)
    }

    /// The net of a running command.
    pub async fn net(&self, id: &str) -> Option<Arc<Net>> {
        self.sessions.lock().await.get(id).and_then(|s| net_of(&s.net))
    }

    /// Puts `net` around a command that runs already.
    pub async fn attach(&self, id: &str, net: &Arc<Net>) {
        let sessions = self.sessions.lock().await;
        let Some((s, job)) = sessions.get(id).and_then(|s| Some((s, s.job.upgrade()?))) else { return };
        if s.finish.lock().is_ok_and(|f| f.is_some()) {
            return;
        }
        match net.warden() {
            // What runs already when the watch begins is not judged any more ...
            Some(warden) => {
                let run = job.ids();
                net.started(&run);
                job.watch(warden, &run);
            }
            // ... but what was born under it a moment ago is.
            None => net.started(&[]),
        }
        net.runs_in(&job);
        *s.net.lock().unwrap_or_else(|p| p.into_inner()) = Some(net.clone());
    }

    pub async fn watch(&self, id: &str) -> Option<Watch> {
        self.sessions.lock().await.get(id).map(Session::watch)
    }

    fn unknown(&self, id: &str) -> String {
        let gone = self.gone.lock().unwrap_or_else(|p| p.into_inner());
        match gone.iter().find(|(g, _)| g == id) {
            Some((_, what)) => format!("Session {id} is over: {what}. Its result was given already."),
            None => format!("Unknown exec session '{id}'. exec_session without a session_id lists the commands of this chat."),
        }
    }

    /// Writes to a session's stdin, and closes it when asked to. `Some`: what
    /// there is to say about text the program did not take.
    pub async fn send(&self, id: &str, input: Option<&str>, close: bool) -> Result<Option<&'static str>, String> {
        let (stdin, watch) = {
            let sessions = self.sessions.lock().await;
            let Some(s) = sessions.get(id) else { return Err(self.unknown(id)) };
            (s.stdin.clone(), s.watch())
        };
        const OVER: &str = "The program ended before it had read all of that text.";
        let mut said = None;
        // Handed over: what waits in the pipe then is not lost.
        let given = std::sync::atomic::AtomicBool::new(false);
        if let Some(text) = input {
            let write = async {
                let mut stdin = stdin.lock().await;
                let to = stdin.as_mut().ok_or("stdin is closed for this session (start the command again with stdin=true to type into it)")?;
                to.write_all(text.as_bytes()).await.map_err(|e| format!("Failed writing to stdin: {e}"))?;
                given.store(true, std::sync::atomic::Ordering::SeqCst);
                let _ = to.flush().await;
                Ok::<(), String>(())
            };
            // (Text that waits in the pipe is not lost: it is there as soon as
            // the program reads.)
            tokio::select! {
                biased;
                written = write => match written {
                    Err(e) if e.starts_with("Failed") && watch.is_done() => said = Some(OVER),
                    written => written?,
                },
                _ = watch.done() => said = Some(OVER),
                _ = tokio::time::sleep(READS_WITHIN) => {
                    if !given.load(std::sync::atomic::Ordering::SeqCst) {
                        return Err("The program has not read what was typed before, so this was not typed. Wait for it, or end the session.".into());
                    }
                    said = Some("The program has not read all of that text yet: it is busy, or it does not wait for input.");
                }
            }
        }
        if close {
            *stdin.lock().await = None;
        }
        Ok(said)
    }

    /// Optionally write stdin, wait, then return new output. A finished
    /// session is removed once its final output has been returned.
    pub async fn interact(&self, id: &str, input: Option<&str>, close_stdin: bool, wait: Wait) -> Result<Poll, String> {
        self.send(id, input, close_stdin).await?;
        let Some(watch) = self.watch(id).await else { return Err(self.unknown(id)) };
        let (ms, needle) = match &wait {
            Wait::Yield(ms) | Wait::UntilExit(ms) => (*ms, None),
            Wait::For(t, ms) => (*ms, Some(t.clone())),
        };
        let deadline = tokio::time::Instant::now() + Duration::from_millis(ms);
        while !watch.is_done() && tokio::time::Instant::now() < deadline {
            if needle.as_ref().is_some_and(|n| watch.output_has(|o| o.contains(n.as_str()))) {
                break;
            }
            watch.change(deadline).await;
        }
        self.collect(id).await
    }

    /// The output since the last look, and how the command stands.
    pub async fn collect(&self, id: &str) -> Result<Poll, String> {
        let mut sessions = self.sessions.lock().await;
        let Some(s) = sessions.get(id) else { return Err(self.unknown(id)) };
        let poll = poll_of(s)?;
        if poll.done {
            let what = end_of(&poll);
            sessions.remove(id);
            self.remember_gone(id, what);
        }
        Ok(poll)
    }

    /// The command of a session and the folder it began in.
    pub async fn begun(&self, id: &str) -> Option<(String, PathBuf)> {
        self.sessions.lock().await.get(id).map(|s| (s.command.clone(), PathBuf::from(&s.cwd)))
    }

    /// Gives back text that is not to be shown yet: it comes again with what
    /// follows it.
    pub async fn put_back(&self, id: &str, text: &str) {
        let Some(out) = self.sessions.lock().await.get(id).map(|s| s.out.clone()) else { return };
        if let Ok(mut o) = out.lock() {
            o.pending.insert_str(0, text);
        };
    }

    fn remember_gone(&self, id: &str, what: String) {
        TYPING.lock().unwrap_or_else(|p| p.into_inner()).remove(id);
        let mut gone = self.gone.lock().unwrap_or_else(|p| p.into_inner());
        gone.push_back((id.to_string(), what));
        while gone.len() > 50 {
            gone.pop_front();
        }
    }

    /// Takes a session that ended and whose result nobody collected.
    pub async fn take_finished(&self, id: &str) -> Option<Finished> {
        let mut sessions = self.sessions.lock().await;
        let s = sessions.get(id)?;
        if !s.finish.lock().map(|f| f.is_some()).unwrap_or(true) {
            return None;
        }
        let poll = poll_of(s).ok()?;
        let s = sessions.remove(id)?;
        self.remember_gone(id, end_of(&poll));
        Some(Finished { command: s.command, owner: s.owner, report: s.report, poll })
    }

    /// The command turned out to be a server: it runs until it is ended, not
    /// until the limit for commands somebody waits for.
    pub async fn lift_limit(&self, id: &str) {
        if let Some(s) = self.sessions.lock().await.get(id) {
            s.lifted.store(true, Ordering::SeqCst);
        }
    }

    /// Whose command this is, and what happens when it ends.
    pub async fn whose(&self, id: &str) -> Option<(String, Report)> {
        self.sessions.lock().await.get(id).map(|s| (s.owner.clone(), s.report))
    }

    /// Changes what happens when the commands of a chat end.
    pub async fn set_report(&self, owner: &str, report: Report) {
        for s in self.sessions.lock().await.values_mut().filter(|s| s.owner == owner && s.report != Report::Drop) {
            s.report = report;
        }
    }

    /// The message that had them started is gone from the chat: commands begun
    /// since then (ms since the epoch) say nothing there any more. Returns their
    /// ids. What an earlier message has started reports as before.
    pub async fn drop_since(&self, owner: &str, at_ms: i64) -> Vec<String> {
        let ago = Duration::from_millis((chrono::Utc::now().timestamp_millis() - at_ms).max(0) as u64);
        let mut sessions = self.sessions.lock().await;
        let gone = sessions.iter_mut().filter(|(_, s)| s.owner == owner && s.started.elapsed() <= ago);
        gone.map(|(id, s)| {
            s.report = Report::Drop;
            id.clone()
        })
        .collect()
    }

    /// The user goes on after a Stop: the commands whose reports were held tell
    /// of their end again. Returns those that still run, with their ids.
    pub async fn wake_held(&self, owner: &str) -> Vec<(String, String)> {
        let mut running = Vec::new();
        for (id, s) in self.sessions.lock().await.iter_mut().filter(|(_, s)| s.owner == owner && s.report == Report::Hold) {
            s.report = Report::Wake;
            if s.reported && s.finish.lock().is_ok_and(|f| f.is_none()) {
                running.push((id.clone(), s.command.clone()));
            }
        }
        running.sort();
        running
    }

    /// Somebody tells the chat when this session ends.
    pub async fn will_report(&self, id: &str) {
        if let Some(s) = self.sessions.lock().await.get_mut(id) {
            s.reported = true;
        }
    }

    /// A command of this chat still runs whose end will be reported: not a
    /// server, which never ends by itself.
    pub async fn working_for(&self, owner: &str) -> bool {
        self.sessions.lock().await.values().any(|s| s.owner == owner && s.will_tell())
    }

    /// [`Self::working_for`] for one command.
    pub async fn works(&self, id: &str) -> bool {
        self.sessions.lock().await.get(id).is_some_and(Session::will_tell)
    }

    pub async fn terminate(&self, id: &str) -> Result<Poll, String> {
        {
            let sessions = self.sessions.lock().await;
            let Some(s) = sessions.get(id) else { return Err(self.unknown(id)) };
            s.kill.notify_one();
        }
        self.interact(id, None, false, Wait::UntilExit(5_000)).await
    }

    /// The sessions of `owner` (of everyone for `None`).
    pub async fn list(&self, owner: Option<&str>) -> Value {
        let sessions = self.sessions.lock().await;
        let mut rows: Vec<(Instant, Value)> = sessions
            .iter()
            .filter(|(_, s)| owner.is_none_or(|o| s.owner == o))
            .map(|(id, s)| {
                let fin = s.finish.lock().ok().and_then(|f| f.clone());
                (
                    s.started,
                    json!({
                        "session_id": id,
                        "command": s.command.chars().take(300).collect::<String>(),
                        "cwd": s.cwd,
                        "running": fin.is_none(),
                        "exit_code": fin.and_then(|f| f.exit_code),
                        "elapsed_s": (s.started.elapsed().as_secs_f64() * 10.0).round() / 10.0,
                    }),
                )
            })
            .collect();
        rows.sort_by_key(|r| r.0);
        json!({ "sessions": rows.into_iter().map(|r| r.1).collect::<Vec<_>>() })
    }

    /// Kill every session (app shutdown).
    pub async fn shutdown(&self) {
        for s in self.sessions.lock().await.values() {
            s.kill.notify_one();
        }
    }
}

fn poll_of(s: &Session) -> Result<Poll, String> {
    let fin = s.finish.lock().ok().and_then(|f| f.clone());
    let (pending, dropped, idle_s) = {
        let mut o = s.out.lock().map_err(|_| "output lock poisoned")?;
        let idle_s = o.last_output.map(|t| t.elapsed().as_secs_f64()).unwrap_or(0.0);
        (std::mem::take(&mut o.pending), std::mem::replace(&mut o.dropped, 0), idle_s)
    };
    let elapsed = s.started.elapsed();
    let failed = |f: &Finish| f.reason != "exit" || f.exit_code != Some(0);
    Ok(Poll {
        told: fin.as_ref().and_then(|f| Some(net_of(&s.net)?.take(&pending, failed(f)))).unwrap_or_default(),
        output: output::tidy(&pending).trim_end().trim_start_matches('\n').to_string(),
        dropped_chars: dropped,
        done: fin.is_some(),
        exit_code: fin.as_ref().and_then(|f| f.exit_code),
        left: fin.as_ref().and_then(|f| f.left.clone()),
        reason: fin.map(|f| f.reason).unwrap_or_default(),
        elapsed_s: elapsed.as_secs_f64(),
        remaining_s: s.max_runtime.filter(|_| !s.lifted.load(Ordering::SeqCst)).map(|m| m.saturating_sub(elapsed).as_secs_f64()),
        idle_s,
        idle_timeout: s.idle_timeout,
        stdin_closed: s.stdin.try_lock().is_ok_and(|to| to.is_none()),
    })
}

/// "exit code 0", "it was terminated" …
pub fn end_of(p: &Poll) -> String {
    match (p.reason.as_str(), p.exit_code) {
        ("max_runtime", _) => "it was ended at its time limit".into(),
        ("idle_timeout", _) => "it was ended because it printed nothing for too long".into(),
        ("terminated", _) => "it was terminated".into(),
        (_, Some(c)) => format!("exit code {c}"),
        _ => "it ended".into(),
    }
}

pub fn format_poll(id: &str, p: &Poll, max_chars: usize) -> String {
    let mut parts: Vec<String> = Vec::new();
    if p.dropped_chars > 0 {
        parts.push(format!("({} characters at the beginning were dropped)", p.dropped_chars));
    }
    if !p.output.is_empty() {
        // Errors and totals come last: a failed command shows more of its end.
        let failed = p.done && p.exit_code != Some(0);
        let max = max_chars.clamp(1_000, MAX_OUTPUT_CHARS);
        parts.push(if failed { output::fit_failed(&p.output, max) } else { output::fit(&p.output, max, 0.45) });
    } else if p.done {
        parts.push("(no output)".into());
    }
    match p.reason.as_str() {
        "max_runtime" => parts.push("Error: Command timed out; session was terminated. Reason: max_runtime.".into()),
        "idle_timeout" => parts.push("Error: Output silence limit reached; session was terminated. Reason: idle_timeout.".into()),
        "terminated" => parts.push("Session terminated. Reason: terminated.".into()),
        _ => {}
    }
    if p.done {
        match p.exit_code {
            Some(c) => parts.push(format!("Exit code: {c}")),
            None if p.reason == "exit" => parts.push("Exit code: unknown".into()),
            None => {}
        }
        parts.extend(p.left.as_ref().map(|l| format!("({l})")));
    } else {
        parts.push(format!("Process running. session_id: {id}"));
        if p.idle_timeout > 0 && p.idle_s >= p.idle_timeout as f64 {
            parts.push(format!("Output silent for {:.0}s; this does not prove a stall.", p.idle_s));
        }
        if let Some(r) = p.remaining_s.filter(|r| *r < 600.0) {
            parts.push(format!("Runtime remaining: {r:.0}s"));
        }
    }
    parts.push(format!("Elapsed: {:.1}s", p.elapsed_s));
    parts.join("\n")
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;

    fn spec(cmd: &str) -> ExecSpec {
        with(cmd, ShellKind::PowerShell)
    }

    fn with(cmd: &str, shell: ShellKind) -> ExecSpec {
        ExecSpec {
            command: cmd.into(),
            shell,
            cwd: std::env::temp_dir(),
            env: std::env::vars().collect(),
            max_runtime: Some(Duration::from_secs(60)),
            idle_timeout: 0,
            idle_terminate: false,
            keep_stdin: true,
            owner: "t".into(),
            net: None,
        }
    }

    async fn run(m: &ExecSessionManager, s: ExecSpec) -> Poll {
        let id = m.start(s).await.unwrap();
        m.interact(&id, None, true, Wait::UntilExit(40_000)).await.unwrap()
    }

    #[test]
    fn a_line_that_asks_is_told_from_one_that_reports() {
        for line in ["Enter host password for user 'abc':", "Password:", "Proceed (y/n)?", "Do you want to continue? [Y/n]", "Are you sure (yes/no/[fingerprint])?", "Press any key to continue . . .", "Mật khẩu:"] {
            assert!(is_question(line), "{line}");
        }
        for line in ["", "Compiling punibot v0.7.0", "Downloading 45%", "12 passed", "http://localhost:3000/"] {
            assert!(!is_question(line), "{line}");
        }
    }

    /// Docker, WSL and Windows itself hold the port of a server that runs there.
    #[test]
    fn words_count_after_a_while_where_the_port_is_somebody_elses() {
        let up = |text: &str, quiet: u64| {
            let mut out = Output { last_output: Instant::now().checked_sub(Duration::from_secs(quiet)), ..Default::default() };
            out.learn(text);
            Watch { out: Arc::new(std::sync::Mutex::new(out)), finish: Default::default(), changed: Default::default(), started: Instant::now(), job: Default::default() }.is_up()
        };
        assert!(up("Listening on http://localhost:8080/", 21) && !up("Listening on http://localhost:8080/", 10));
        assert!(up("Found 0 errors. Watching for file changes.", 6) && !up("Found 0 errors. Watching for file changes.", 1));
        for text in ["Testing http://localhost:5432", "✓ Compiled successfully", "Watching for file changes with StatReloader\nPerforming system checks...", "12 passed"] {
            assert!(!up(text, 60), "{text}");
        }
    }

    /// The general limit is for commands somebody waits for, not for a server
    /// nobody knew for one.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_lifted_limit_ends_nothing() {
        let m = ExecSessionManager::new();
        let id = m.start(ExecSpec { max_runtime: Some(Duration::from_secs(2)), ..spec("Write-Output one; Start-Sleep -Seconds 60") }).await.unwrap();
        m.lift_limit(&id).await;
        let _ = m.interact(&id, None, false, Wait::For("one".into(), 20_000)).await.unwrap();
        let p = m.interact(&id, None, false, Wait::UntilExit(3_000)).await.unwrap();
        assert!(!p.done && p.remaining_s.is_none(), "{}", format_poll(&id, &p, 1_000));
        // It has printed a whole line, and asks nothing.
        assert_eq!(m.watch(&id).await.unwrap().asks(), None);
        let _ = m.terminate(&id).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn yield_then_poll_and_terminate() {
        let m = ExecSessionManager::new();
        let id = m.start(spec("Write-Output 'xin chào'; Start-Sleep -Seconds 1; Write-Output done")).await.unwrap();
        let p = m.interact(&id, None, false, Wait::Yield(200)).await.unwrap();
        assert!(!p.done);
        let p = m.interact(&id, None, false, Wait::UntilExit(20_000)).await.unwrap();
        assert!(p.done, "{}", format_poll(&id, &p, 10_000));
        assert_eq!(p.exit_code, Some(0));
        assert!(m.interact(&id, None, false, Wait::Yield(1)).await.err().unwrap().contains("is over: exit code 0"));
        // Unicode survived and the first poll's output may already be taken.
        let id2 = m.start(spec("Start-Sleep -Seconds 30")).await.unwrap();
        let p = m.terminate(&id2).await.unwrap();
        assert!(p.done && p.reason == "terminated", "{}", format_poll(&id2, &p, 10_000));
        assert!(m.list(None).await["sessions"].as_array().unwrap().is_empty());

        let id3 = m.start(spec("$l = [Console]::In.ReadLine(); Write-Output \"got $l\"")).await.unwrap();
        let p = m.interact(&id3, Some("hello\n"), true, Wait::UntilExit(20_000)).await.unwrap();
        assert!(p.output.contains("got hello"), "{}", format_poll(&id3, &p, 10_000));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn powershell_runs_the_npm_that_is_meant() {
        let dir = std::env::temp_dir().join(format!("puni-npm-{}", uuid::Uuid::new_v4().simple()));
        for (f, t) in [("sys/npm", ""), ("node/npm", "#!/bin/sh\n"), ("node/npm.cmd", "@echo off\r\necho ran %*\r\nexit /b 3\r\n"), ("node/npm.ps1", "Write-Output wrong\n"), ("volta/npx.exe", ""), ("node/npx.cmd", "")] {
            let p = dir.join(f);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, t).unwrap();
        }
        let path = ["sys", "volta", "node"].map(|d| dir.join(d).to_string_lossy().into_owned()).join(";");
        let said = |c: &str| node_tools(c, || path.clone());
        assert!(said("$env:CI='1'; npm test").starts_with("; Set-Alias npm '") && said("npm test").ends_with("node\\npm.ps1'") && said("npm test -- -u").ends_with("node\\npm.cmd'"), "{}", said("npm test"));
        for c in ["npx tsc", "Get-Content npm-debug.log", ".\\npm test", "npm.cmd test", "Write-Output pnpmx", "$env:PATH = 'C:\\n16;' + $env:PATH; npm test", "cargo test"] {
            assert_eq!(said(c), "", "{c}");
        }
        // As it runs: its output, its code, and `--` stays.
        let out = std::process::Command::new("powershell.exe").args(["-NoProfile", "-NonInteractive", "-ExecutionPolicy", "Bypass", "-Command", &format!("$x = 1{}\nnpm test -- -u\n{POWERSHELL_END}", said("npm test -- -u"))]).env("PATH", format!("{path};{}", std::env::var("PATH").unwrap())).output().unwrap();
        assert_eq!((String::from_utf8_lossy(&out.stdout).trim(), out.status.code()), ("ran test -- -u", Some(3)), "{}", String::from_utf8_lossy(&out.stderr));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn powershell_tells_the_true_exit_code() {
        let m = ExecSessionManager::new();
        let chain = crate::tools::shell_pick::chains_for_ps51;
        let cases: Vec<(String, i32)> = vec![
            ("cmd /c exit 7".into(), 7),
            ("cmd /c exit 7; Write-Output done".into(), 7),
            ("cmd /c 'echo warn 1>&2 & exit 0' 2>&1".into(), 0),
            ("cmd /c 'echo warn 1>&2 & exit 3' 2>&1 | Select-Object -Last 5".into(), 3),
            ("Get-Item C:\\nope".into(), 1),
            ("cmd /c exit 0 # comment".into(), 0),
            ("exit 5".into(), 5),
            ("Write-Output hi".into(), 0),
            ("cmd /c exit 0; Get-Item C:\\nope".into(), 1),
            (chain("cmd /c exit 0 && cmd /c exit 4 && cmd /c exit 9"), 4),
            (chain("cmd /c exit 3 || Write-Output saved"), 0),
            (chain("cmd /c 'echo warn 1>&2 & exit 0' 2>&1 && Write-Output next"), 0),
            (chain("Get-Item C:\\nope && Write-Output no"), 1),
            (chain("cmd /c exit 2 && Write-Output no; Write-Output after"), 2),
            (chain("Get-Item C:\\nope -ErrorAction SilentlyContinue && Write-Output no; Write-Output after"), 0),
            // Both would print for long, but nobody listens any more.
            ("cmd /c 'for /l %i in (1,0,2) do @echo x' | Select-Object -First 1".into(), -1),
            (chain("tree C:\\Windows | Select-Object -First 1 && Write-Output next"), 0),
            ("Set-StrictMode -Version Latest; Write-Output hi".into(), 0),
            ("Set-StrictMode -Version Latest; Get-Item C:\\nope".into(), 1),
        ];
        let runs = cases.iter().map(|(c, _)| run(&m, spec(c)));
        let got = futures_util::future::join_all(runs).await;
        for ((c, want), p) in cases.iter().zip(&got) {
            assert_eq!(p.exit_code, Some(*want), "{c}\n{}", p.output);
        }
        assert!(got[10].output.contains("saved") && got[11].output.contains("next") && got[13].output.contains("after") && !got[13].output.contains("no\n"), "{}", got[13].output);
        assert!(got[15].output.trim() == "x" && got[16].output.contains("next"), "{} {}", got[15].output, got[16].output);
        // A command longer than a command line.
        let long = format!("$t = @'\n{}\n'@\nWrite-Output $t.Length; cmd /c exit 6", "x".repeat(40_000));
        let p = run(&m, spec(&long)).await;
        assert_eq!((p.exit_code, p.output.trim()), (Some(6), "40000"));
    }

    /// `using …` and `param(…)` may only be the first of a script: nothing of
    /// PUNI's own stands in front of them.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn what_a_script_begins_with_stays_first() {
        let m = ExecSessionManager::new();
        let dir = std::env::temp_dir().join(format!("puni-first-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("a.psm1"), "class Cho { [string]Keu() { return 'gau' } }\n").unwrap();
        std::fs::write(dir.join("b.txt"), "ữ").unwrap();
        let chain = crate::tools::shell_pick::chains_for_ps51;
        let cases = [
            ("using namespace System.IO\n[Path]::GetFileName('C:\\a\\b.txt'); Get-Content b.txt".to_string(), "b.txt\nữ", 0),
            ("#requires -Version 5.1\n# why\nUsing namespace System.IO; using namespace System.Text\n\n[Path]::GetFileName('a/c'); [Encoding]::ASCII.WebName; cmd /c exit 4".into(), "c\nus-ascii", 4),
            ("using module .\\a.psm1\n[Cho]::new().Keu()".into(), "gau", 0),
            // (A `;` in a comment ends nothing.)
            ("using namespace System.IO # cho [Path]; Write-Output 'chay'\n[Path]::GetFileName('a/g')".into(), "g", 0),
            ("param([string]$Ten = 'Áo', [int]$So = 2)\n\"$Ten $So\"; exit 5".into(), "Áo 2", 5),
            ("<# gì #> [CmdletBinding()]\nparam(\n  [Parameter()][string]$x = \"a)\"\n)\n$x; Get-Item C:\\nope -ErrorAction SilentlyContinue".into(), "a)", 1),
            (chain("using namespace System.IO\ncmd /c exit 0 && [Path]::GetFileName('a/d')"), "d", 0),
            // Too long for a command line: from a file, as ever.
            (format!("using namespace System.IO\nparam($x = 1)\n$t = '{}'\n[Path]::GetFileName('a/e'); $t.Length + $x; exit 6", "x".repeat(30_000)), "e\n30001", 6),
            // An ordinary command that only looks like it.
            ("$using = 1; function param-x { 'p' }; param-x".into(), "p", 0),
        ];
        let runs = cases.iter().map(|(c, ..)| run(&m, ExecSpec { cwd: dir.clone(), ..spec(c) }));
        let got = futures_util::future::join_all(runs).await;
        for ((c, said, code), p) in cases.iter().zip(&got) {
            assert_eq!((p.output.trim(), p.exit_code), (*said, Some(*code)), "{}", c.chars().take(200).collect::<String>());
        }
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn other_shells() {
        let m = ExecSessionManager::new();
        let p = run(&m, with("echo \"a b\" & exit /b 3", ShellKind::Cmd)).await;
        assert_eq!((p.output.trim(), p.exit_code), ("\"a b\"", Some(3)));
        let p = run(&m, with("set X=1\necho a%X%b\nexit /b 4\n", ShellKind::Cmd)).await;
        assert_eq!((p.output.trim(), p.exit_code), ("a1b", Some(4)), "every line runs");
        if let Some(bash) = crate::tools::shell_env::shells().bash {
            let b = || ShellKind::Bash(bash.clone());
            let p = run(&m, with("cat <<'EOF' | head -1\nxin chào \"bạn\"\nhai\nEOF", b())).await;
            assert_eq!((p.output.trim(), p.exit_code), ("xin chào \"bạn\"", Some(0)));
            let p = run(&m, with("(echo fail; exit 4) | tail -5", b())).await;
            assert_eq!((p.output.trim(), p.exit_code), ("fail", Some(4)), "the failure is not hidden by tail");
            let p = run(&m, with("false && echo no || echo yes", b())).await;
            assert_eq!(p.output.trim(), "yes");
        }
    }

    /// Text that has to reach a file as it is written.
    const HARD: &[&str] = &[
        r#"{"dir": "C:\\Users\\PC\\app", "re": "^\\d+$"}"#,
        r"new RegExp('^\\d+\\.\\w$').test(x) || a\\\\b\\",
        r#"say "xin chào" \"b\" \\"c\\" \"#,
        "tab\there, `tick`, $HOME, %TEMP%, !x!, ^a, 'one' \"two\"",
        r"\\server\share\ \n \t \0 \\\ end",
    ];

    /// Every script says the same whether Bash gets it as an argument or from a
    /// file; Git Bash takes an argument apart by rules of its own.
    #[cfg(windows)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn bash_gets_every_character() {
        let Some(bash) = shell_env::shells().bash else { return };
        let m = ExecSessionManager::new();
        let dir = std::env::temp_dir().join(format!("puni-quote-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(dir.join("src")).unwrap();
        std::fs::write(dir.join("src").join("a.js"), "// TODO one\n").unwrap();
        let at = |c: &str| ExecSpec { cwd: dir.clone(), env: shell_env::build_env(&Default::default()), ..with(c, ShellKind::Bash(bash.clone())) };
        // Heredocs, printf and Python with hard text.
        let body = HARD.join("\n") + "\n";
        let p = run(&m, at(&format!("cat > a.txt <<'EOF'\n{body}EOF\ncat a.txt"))).await;
        assert_eq!((p.output.as_str(), std::fs::read_to_string(dir.join("a.txt")).unwrap()), (body.trim_end(), body.clone()));
        let here = dir.to_string_lossy().replace('\\', "/");
        for (c, want) in [
            (r"echo 'a\b' | sed 's/\\/\//g'", "a/b"),
            (r#"printf '%s\n' "a\\b" 'c\\d' "\"e\"" \\\\f"#, "a\\b\nc\\\\d\n\"e\"\n\\\\f"),
            (r"echo 'x1y' | grep -E '^x\d?[0-9]\w$'; echo 'C:\a\b\' | tr '\\' '/'", "x1y\nC:/a/b/"),
            (r"findstr TODO src\\a.js", "// TODO one"),
            (r#"cmd //c "type src\a.js""#, "// TODO one"),
            (&format!("{here}/src/../src/a.sh; echo $?"), "127"),
            ("\"C:/no such\\\\dir/x\"; echo $?", "127"),
        ] {
            let p = run(&m, at(c)).await;
            assert!(p.output.trim_end().ends_with(want), "{c}: {}", p.output);
        }
        // Random scripts, as an argument and from a file. (What is shown of
        // them has lost the blanks at the ends of its lines.)
        let mut seed = 11u64;
        let mut dice = |n: usize| {
            seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            (seed >> 33) as usize % n
        };
        const BITS: &[&str] = &["\\", "\\\\", "\"", "'", "`", "$", " ", "  ", "a", "C:", "/", "\\n", "\\\"", "%", "^", "&", "|", "<", ">", "(", ")", "!", "ế", "{", "}", "*", "?", "~", "\t", ";", "#", "="];
        let texts: Vec<String> = (0..40).map(|_| (0..dice(40) + 1).map(|_| BITS[dice(BITS.len())]).collect()).collect();
        let long = "#".repeat(MAX_BASH_SCRIPT);
        for (part, end) in texts.chunks(10).map(|part| (part, "")).chain([(&texts[..], long.as_str())]) {
            let script: String = part.iter().map(|t| format!("cat <<'E_O_F'\n{t}\nE_O_F\n")).collect();
            assert!(!end.is_empty() || script.len() + 200 < MAX_BASH_SCRIPT, "it is to be an argument");
            run(&m, at(&format!("exec > out.txt\n{script}{end}"))).await;
            assert_eq!(std::fs::read_to_string(dir.join("out.txt")).unwrap(), part.iter().map(|t| format!("{t}\n")).collect::<String>());
        }
        let _ = std::fs::remove_dir_all(dir);
    }

    /// A pipeline ends as Bash ends it, unless a real program in front failed.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn codes_behind_pipes() {
        let Some(bash) = shell_env::shells().bash else { return };
        let m = ExecSessionManager::new();
        let b = |c: &str| with(c, ShellKind::Bash(bash.clone()));
        let cases = [
            ("yes | head -2 && echo NEXT", "y\ny\nNEXT", 0),
            ("seq 1 99999 | grep 7 | head -1 && echo NEXT", "7\nNEXT", 0),
            ("echo a | grep zzz | head -5 && echo '---'", "---", 0),
            ("if echo a | grep b; then echo yes; else echo no; fi", "no", 0),
            ("(echo x; exit 3) | tail -1 && echo no", "x", 3),
            ("(echo x; exit 3) | cat | tail -1 || echo failed", "x\nfailed", 0),
            ("(exit 3) | true; echo $?", "3", 0),
            ("(exit 3) | tail -1 | (exit 5)", "", 3),
            // It was cut off: whether it would have worked nobody knows.
            ("bash -c 'yes' | head -1 && echo NEXT", "y", 141),
            // But a question is answered as Bash answers it.
            ("if bash -c 'yes' | head -1; then echo found; else echo no; fi", "y\nfound", 0),
            ("if bash -c 'echo ok; yes' | grep -q ok; then echo found; else echo no; fi", "found", 0),
            ("bash -c 'yes' | grep -q y || echo no", "", 0),
            ("if bash -c 'echo x; exit 3' | tail -1; then echo passed; else echo failed; fi", "x\nfailed", 0),
            ("x=$(bash -c 'echo 1; exit 2' | tail -1); echo \"$x $?\"", "1 2", 0),
            ("for i in 1 2; do bash -c \"exit $i\" | cat; echo $?; done | tail -1", "2", 0),
            ("! bash -c 'exit 1' | cat; echo $?", "0", 0),
            ("set -e; bash -c 'exit 4' | cat\necho no", "", 4),
            ("bash -c 'echo a >&2; exit 6' |& cat", "a", 6),
            ("bash -c 'exit 7' | cat; true", "", 0),
            ("bash -c 'exit 7' | cat; echo ${PIPESTATUS[0]}", "7", 0),
        ];
        let got = futures_util::future::join_all(cases.iter().map(|(c, ..)| run(&m, b(c)))).await;
        for ((c, output, code), p) in cases.iter().zip(&got) {
            assert_eq!((p.output.trim_end(), p.exit_code), (*output, Some(*code)), "{c}");
        }
    }

    /// Where a here-document ends and a line goes on, Bash itself says: what it
    /// runs is what is judged.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn bash_reads_its_lines_as_they_are_judged() {
        use crate::coding::command_risk::{runs, Dialect};
        let Some(bash) = shell_env::shells().bash else { return };
        let m = ExecSessionManager::new();
        let scripts = [
            "cat <<EOF\na\n  EOF\nb\nEOF\ngit push", "cat <<-'EOF'\n\tit's\n\tEOF\ngit push", "cat <<EOF\nE\\\nOF\ngit push", "cat <<EOF\n$(git push)\nEOF", "cat <<EOF |\\\ncat\nit's\nEOF\ngit push", "((1 << 2)) && echo x\ngit push\n2", "git pu\\\nsh",
            // Only text.
            "cat <<'EOF'\ncat <<X\n  EOF\ngit push\nEOF", "cat <<'EOF'\nE\\\nOF\ngit push\nEOF", "cat <<EOF # it's\ngit push\nEOF", "cat <<EOF\n\\$(git push)\nEOF", "(cat <<EOF\nEOF)\ngit push\nEOF\n)",
        ];
        let got = futures_util::future::join_all(scripts.iter().map(|c| run(&m, with(&format!("git() {{ echo \"RAN $*\"; }}\n{c}"), ShellKind::Bash(bash.clone()))))).await;
        for (c, p) in scripts.iter().zip(&got) {
            let judged = runs(c, Dialect::Posix, None).iter().any(|r| r.words() == ["git", "push"]);
            assert_eq!(p.output.contains("RAN push"), judged, "{c}\n{}", p.output);
        }
    }

    /// In a folder of the network cmd.exe runs what it is given in C:\Windows.
    #[cfg(windows)]
    #[tokio::test]
    async fn cmd_does_not_run_in_a_folder_it_cannot_stand_in() {
        let m = ExecSessionManager::new();
        for cwd in [r"\\localhost\no-such-share\x", r"\\?\UNC\localhost\no-such-share\x"] {
            let e = m.start(ExecSpec { cwd: PathBuf::from(cwd), ..with("cd", ShellKind::Cmd) }).await.unwrap_err();
            assert!(e.contains(r"cannot work in \\localhost\no-such-share\x") && e.contains("Nothing was run"), "{e}");
        }
    }

    /// cmd.exe prints in the code page it began with.
    #[cfg(windows)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn cmd_shows_every_name_and_does_what_it_did() {
        let m = ExecSessionManager::new();
        let dir = std::env::temp_dir().join(format!("puni-cmd việt {}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(dir.join("đọc tệp")).unwrap();
        std::fs::write(dir.join("đọc tệp").join("ghi chú.txt"), "có\r\n").unwrap();
        let at = |c: &str| ExecSpec { cwd: dir.clone(), ..with(c, ShellKind::Cmd) };
        let full = dir.to_string_lossy().into_owned();
        let cases = [
            ("dir /s /b *.txt", format!(r"{full}\đọc tệp\ghi chú.txt"), 0),
            ("cd", full.clone(), 0),
            ("cd \"đọc tệp\" && for %f in (*.txt) do @echo %~nf: %f", "ghi chú: ghi chú.txt".into(), 0),
            ("echo a^&b ^| \"c & d | e\" ^%OS%^% 100% (x) ! ^^", "a&b | \"c & d | e\" Windows_NT% 100% (x) ! ^".into(), 0),
            ("set X=1& echo %X% %OS%", "%X% Windows_NT".into(), 0),
            ("echo %OS:~0,3%%OS% %%OS%%", "WinWindows_NT %Windows_NT%".into(), 0),
            ("(echo a & echo b) | findstr b & exit /b 3", "b".into(), 3),
            ("type nothere 2>nul || echo gone", "gone".into(), 0),
            ("echo \"a b\"> \"o t.txt\" & type \"o t.txt\"", "\"a b\"".into(), 0),
            ("if exist \"o t.txt\" (echo có) else echo no", "có".into(), 0),
        ];
        for (c, output, code) in &cases {
            let p = run(&m, at(c)).await;
            let said: Vec<&str> = p.output.lines().map(str::trim_end).collect();
            assert_eq!((said.join("\n").trim_end(), p.exit_code), (output.as_str(), Some(*code)), "{c}");
        }
        let _ = std::fs::remove_dir_all(dir);
    }

    /// What PUNI puts in front of a command is Windows' own, whatever a project
    /// has under that name.
    #[cfg(windows)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn cmd_starts_nothing_of_the_folder_by_itself() {
        let m = ExecSessionManager::new();
        let dir = std::env::temp_dir().join(format!("puni-chcp {}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&dir).unwrap();
        for name in ["chcp.bat", "cmd.bat"] {
            std::fs::write(dir.join(name), "@echo ran>> ran.log\r\n").unwrap();
        }
        std::fs::write(dir.join("ghi chú.txt"), "có\r\n").unwrap();
        // (With this variable, which some PCs have, cmd.exe does not look there at all.)
        let env: Vec<(String, String)> = std::env::vars().filter(|(k, _)| !k.eq_ignore_ascii_case("NoDefaultCurrentDirectoryInExePath")).collect();
        let at = |c: &str| ExecSpec { cwd: dir.clone(), env: env.clone(), ..with(c, ShellKind::Cmd) };
        // In one line, and from a file.
        for (c, said) in [("dir /b *.txt", "ghi chú.txt"), ("echo chào\ntype \"ghi chú.txt\"", "chào\ncó")] {
            let p = run(&m, at(c)).await;
            assert_eq!((p.output.replace('\r', "").trim(), p.exit_code), (said, Some(0)), "{c}");
            assert!(!dir.join("ran.log").exists(), "{c}");
        }
        // The command itself means what it says.
        run(&m, at("chcp")).await;
        assert!(dir.join("ran.log").exists(), "the mark works");
        let _ = std::fs::remove_dir_all(dir);
    }

    /// Errors stand among the other lines where they were written.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn both_streams_come_in_their_order() {
        let m = ExecSessionManager::new();
        let lines = |a: &str, b: &str| format!("{a} 1\n{b} 1\n{a} 2\n{b} 2\n{a} 3");
        let mut runs = vec![(with("echo out 1 & echo err 1 1>&2 & echo out 2 & echo err 2 1>&2 & echo out 3", ShellKind::Cmd), lines("out", "err"))];
        if let Some(bash) = shell_env::shells().bash {
            for _ in 0..3 {
                runs.push((with("for i in 1 2; do echo out $i; echo err $i >&2; done; echo out 3", ShellKind::Bash(bash.clone())), lines("out", "err")));
            }
            runs.push((with("for i in 1 2; do echo out $i; echo err $i >&2; done 2>/dev/null", ShellKind::Bash(bash.clone())), "out 1\nout 2".into()));
            // And much of it comes whole.
            let p = run(&m, with("seq 1 300000 | tail -n +1; seq 1 9 >&2", ShellKind::Bash(bash))).await;
            assert!(p.output.ends_with("\n300000\n1\n2\n3\n4\n5\n6\n7\n8\n9") && p.exit_code == Some(0), "{}", p.output.len());
        }
        for (spec, want) in runs {
            let p = run(&m, spec).await;
            let said: Vec<&str> = p.output.lines().map(str::trim_end).collect();
            assert_eq!(said.join("\n"), want);
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn bash_gets_long_scripts_whole() {
        let Some(bash) = shell_env::shells().bash else { return };
        let m = ExecSessionManager::new();
        let dir = std::env::temp_dir().join(format!("puni-long-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&dir).unwrap();
        let body: String = (0..400).map(|i| format!("dòng {i}: \"a\" 'b' $c `d` \\n\n")).collect();
        let at = |c: String| ExecSpec { cwd: dir.clone(), ..with(&c, ShellKind::Bash(bash.clone())) };
        let (a, b) = tokio::join!(run(&m, at(format!("printf 'START\\n'; # {}\nprintf 'DONE\\n'; exit 6", "a ".repeat(5_000)))), run(&m, at(format!("cat > a.txt <<'EOF'\n{body}EOF\necho end"))));
        assert_eq!((a.output.as_str(), a.exit_code), ("START\nDONE", Some(6)));
        assert_eq!((b.output.as_str(), std::fs::read_to_string(dir.join("a.txt")).unwrap()), ("end", body));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn vietnamese_text_survives_every_shell() {
        let m = ExecSessionManager::new();
        let dir = std::env::temp_dir().join(format!("puni tiếng việt {}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("đọc.txt"), "tiếng Việt\nữ ơ").unwrap();
        let at = |c: &str, shell: ShellKind| ExecSpec { cwd: dir.clone(), env: shell_env::build_env(&Default::default()), ..with(c, shell) };
        let read = |n: &str| String::from_utf8(std::fs::read(dir.join(n)).unwrap()).unwrap().replace('\r', "").trim_end().to_string();
        // 5.1 reads and writes files in UTF-8, and without a BOM.
        let p = run(&m, at("Get-Content đọc.txt; (Get-Content đọc.txt) -replace 'x','y' | Set-Content b.txt; 'chào' > c.txt; Add-Content c.txt 'ế'; Set-Content d.json '{\"a\":1}'; (Get-ChildItem *.txt).Name; Set-Content env:ZZ 1; (Select-String 'Việt' đọc.txt).Line", ShellKind::PowerShell)).await;
        assert_eq!((p.output.as_str(), p.exit_code), ("tiếng Việt\nữ ơ\nb.txt\nc.txt\nđọc.txt\ntiếng Việt", Some(0)));
        assert_eq!((read("b.txt").as_str(), read("c.txt").as_str(), read("d.json").as_str()), ("tiếng Việt\nữ ơ", "chào\nế", "{\"a\":1}"));
        // But for a CSV that is asked for in UTF-8: Excel needs one.
        let made = "$x = [pscustomobject]@{ Ten = 'Áo' }; $x | Export-Csv ban.csv -NoTypeInformation -Encoding UTF8; [IO.File]::WriteAllText(\"$PWD\\trang.json\", '{}', [Text.Encoding]::UTF8); $x | Export-Csv may.csv -NoTypeInformation; $x | ConvertTo-Json | Set-Content ban.json -Encoding UTF8; 'ế' > ban.txt; $x | Export-Csv khong/x.csv -Encoding UTF8";
        let (p, q) = tokio::join!(run(&m, at(made, ShellKind::PowerShell)), run(&m, at("\"Tên,Giá\" | Out-File bang.csv -Encoding utf8", ShellKind::PowerShell)));
        assert_eq!((p.exit_code, q.exit_code), (Some(1), Some(0)), "a folder that is not there: {}", p.output);
        assert_eq!((read("ban.csv").as_str(), read("bang.csv").as_str()), ("\u{feff}\"Ten\"\n\"Áo\"", "\u{feff}Tên,Giá"));
        assert_eq!((read("may.csv").as_str(), read("ban.txt").as_str()), ("\"Ten\"\n\"Áo\"", "ế"));
        assert!(read("ban.json").starts_with('{') && read("trang.json") == "{}");
        let csv = |c: &str| only_csv(c, &dir);
        assert!(csv("[IO.File]::WriteAllText('a.csv', $t, [Text.Encoding]::UTF8)") && csv("Import-Csv a.csv | Export-Csv b.csv -Encoding UTF8") && csv("$w = New-Object IO.StreamWriter('a.csv', $false, [Text.Encoding]::UTF8); $w.Write($t); $w.Close()"));
        // What nobody can tell may be the data of a page.
        for other in ["Set-Content \"$dir\\b.json\" $t -Encoding UTF8", "$t | Out-File (Join-Path $dir 'b.json') -Encoding utf8", "[IO.File]::WriteAllText($f, $t, [Text.Encoding]::UTF8)", "$w = New-Object IO.StreamWriter $f, $false, ([Text.Encoding]::UTF8)", "$t > $f"] {
            assert!(!csv(&format!("$t | Set-Content a.csv -Encoding UTF8; {other}")), "{other}");
        }
        assert!(!csv("Import-Csv a.csv -Encoding UTF8 | ConvertTo-Json | Set-Content a.json") && !csv("Get-Content a.csv -Encoding UTF8") && !csv("$t | Set-Content a.csv") && !csv("$t | Set-Content a.csv -Encoding UTF8; Set-Content b.js 'x'"));
        let node = "node -e 'console.log(process.argv[1], require(\"fs\").readFileSync(\"đọc.txt\", \"utf8\").split(\"\\n\")[1])' \"ữ a\"";
        let has = |exe: &str| shell_env::current_path().split(';').any(|d| std::path::Path::new(d).join(exe).is_file() && !d.contains("WindowsApps"));
        if let Some(bash) = shell_env::shells().bash {
            let b = || ShellKind::Bash(bash.clone());
            let p = run(&m, at("cat đọc.txt | head -1; ls đ*; echo 'ặ' > \"é ô.txt\"; cat é*; powershell -NoProfile -Command \"'chữ ' + (Get-ChildItem đ*).Name\"; cmd //c \"echo tiếng\"", b())).await;
            assert_eq!(p.output, "tiếng Việt\nđọc.txt\nặ\nchữ đọc.txt\ntiếng");
            if has("node.exe") {
                assert_eq!(run(&m, at(node, b())).await.output, "ữ a ữ ơ");
            }
            if has("python.exe") {
                let p = run(&m, at("python -c \"import sys; print(sys.argv[1], open('đọc.txt').readline().strip())\" 'đi'; python3 -c 'print(\"ổn\")'", b())).await;
                assert_eq!((p.output.as_str(), p.exit_code), ("đi tiếng Việt\nổn", Some(0)));
            }
        }
        if has("python.exe") {
            let p = run(&m, at("python -c \"import sys; print(sys.argv[1], 'chữ')\" 'đi'; python3 -c 'print(1)'", ShellKind::PowerShell)).await;
            assert_eq!((p.output.as_str(), p.exit_code), ("đi chữ\n1", Some(0)));
        }
        let _ = std::fs::remove_dir_all(dir);
    }

    /// (Where Windows itself is set to UTF-8 there are no old files; in both of
    /// these code pages the letters of the tests are the same bytes.)
    #[cfg(windows)]
    fn has_old_files() -> bool {
        [1252, 1258].contains(&unsafe { windows_sys::Win32::Globalization::GetACP() })
    }

    /// A CSV of Excel, an old .ini: a command that changes something in one keeps
    /// its letters and its code page.
    #[cfg(windows)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn an_old_file_keeps_its_letters() {
        if !has_old_files() {
            return;
        }
        let m = ExecSessionManager::new();
        let dir = std::env::temp_dir().join(format!("puni-old-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&dir).unwrap();
        for n in ["old.csv", "b1.csv", "bảng ế.csv", "c.ini", "d.txt", "e.txt", "f.log", "g.txt"] {
            std::fs::write(dir.join(n), b"Caf\xe9 \xf4 \xe2;gia=1\r\n").unwrap();
        }
        std::fs::write(dir.join("u.csv"), "Café ế;gia=1\r\n").unwrap();
        let at = |c: &str| ExecSpec { cwd: dir.clone(), ..spec(c) };
        let (one, many, piped, given) = tokio::join!(
            run(&m, at("(Get-Content old.csv) -replace 'gia=1','gia=2' | Set-Content old.csv; Get-Content old.csv")),
            run(&m, at("Set-StrictMode -Version Latest; $ErrorActionPreference = 'Stop'; foreach ($f in Get-ChildItem b*.csv, u.csv) { (gc $f.FullName) -replace 'gia=1','gia=2' | sc $f.FullName }; Add-Content c.ini 'thêm'; 'thêm' >> d.txt; 'mới ế' > new.txt\n(gc e.txt) |\n  ForEach-Object { $_ -replace 'gia','Nguyễn' } |\n  Set-Content e.txt; $Error.Count")),
            run(&m, at("Get-ChildItem f.log | Get-Content | Set-Content all.txt")),
            run(&m, at("Get-Content g.txt -Encoding UTF8; Get-Content g.txt -Encoding Default | Set-Content h.txt -Encoding UTF8; cmd /c exit 4")),
        );
        let read = |n: &str| std::fs::read(dir.join(n)).unwrap();
        assert_eq!((one.output.trim(), one.exit_code), ("Café ô â;gia=2", Some(0)));
        for n in ["old.csv", "b1.csv", "bảng ế.csv"] {
            assert_eq!(read(n), b"Caf\xe9 \xf4 \xe2;gia=2\r\n", "{n}");
        }
        for n in ["c.ini", "d.txt"] {
            assert_eq!(read(n), b"Caf\xe9 \xf4 \xe2;gia=1\r\nth\xeam\r\n", "{n}");
        }
        // Files in UTF-8 and new ones stay as they were.
        assert_eq!((read("u.csv"), read("new.txt")), ("Café ế;gia=2\r\n".into(), "mới ế\r\n".into()));
        // A letter the old code page does not know: all of them stay, and it is said.
        assert_eq!(read("e.txt"), "Café ô â;Nguyễn=1\r\n".as_bytes());
        assert!(many.exit_code == Some(0) && many.output.starts_with("0\n") && many.output.contains("PUNI: e.txt was in the old code page") && many.output.matches("PUNI:").count() == 1, "{}", many.output);
        // What comes through a pipe is not known yet, but a loss is told.
        assert!(piped.output.contains("PUNI: all.txt has the sign U+FFFD in it now"), "{}", piped.output);
        // What the command says itself holds.
        assert_eq!((given.output.trim(), given.exit_code), ("Caf\u{fffd} \u{fffd} \u{fffd};gia=1", Some(4)));
        assert_eq!(read("h.txt"), "Café ô â;gia=1\r\n".as_bytes());
        let _ = std::fs::remove_dir_all(dir);
    }

    /// Text that comes through a pipe is known only once it is written: what the
    /// old code page lacks is neither changed into its nearest letter nor into
    /// `?`, and it is said when the file has another encoding now.
    #[cfg(windows)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn new_letters_in_an_old_file_stay_what_they_are() {
        if !has_old_files() {
            return;
        }
        let m = ExecSessionManager::new();
        let dir = std::env::temp_dir().join(format!("puni-new-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&dir).unwrap();
        for n in ["a.csv", "b.txt", "c.csv", "d.ini", "e.bat", "f.txt", "g.txt", "h.ini", "danh sách ế.txt"] {
            std::fs::write(dir.join(n), b"Caf\xe9;gia=1\r\n").unwrap();
        }
        std::fs::write(dir.join("u.csv"), "Tên,Giá\r\nNguyễn,1\r\n").unwrap();
        for n in ["m.csv", "p.ps1", "q.txt"] {
            std::fs::write(dir.join(n), "\u{feff}Giá ế 1\r\n").unwrap();
        }
        let at = |c: &str| ExecSpec { cwd: dir.clone(), ..spec(c) };
        let (left, stay, marks) = tokio::join!(
            // (`exit` in the middle does not keep it from being said.)
            run(&m, at("$c = Get-Content a.csv\n$c = $c -replace 'gia','Đơn Nguyễn'\n$c | Set-Content a.csv\ncmd /c type u.csv > b.txt\nImport-Csv u.csv | Export-Csv c.csv -NoTypeInformation\n(Get-ChildItem d*.txt).Name | Out-File 'danh sách ế.txt'\n'mới ế' >> f.txt; Set-Content h.ini 'tên=ế'; exit 3")),
            run(&m, at("Set-Content d.ini 'tên=é'\n$t = (gc e.bat) -replace 'gia','giá'\n$t | Set-Content e.bat\n'é' | Add-Content g.txt; (Get-Content g.txt -Encoding Default)[1]; $Error.Count")),
            run(&m, at("(Get-Content m.csv) -replace '1','2' | Set-Content m.csv; [IO.File]::WriteAllText(\"$PWD\\n.json\", '{}', [Text.Encoding]::UTF8); (gc p.ps1) -replace '1','2' | Set-Content p.ps1 -Encoding UTF8; 'ế' >> q.txt; 'ế' > new.txt")),
        );
        let read = |n: &str| std::fs::read(dir.join(n)).unwrap();
        let text = |n: &str| String::from_utf8(read(n)).unwrap_or_else(|e| panic!("{n}: {e}"));
        assert_eq!(text("a.csv"), "\u{feff}Café;Đơn Nguyễn=1\r\n");
        assert_eq!((text("b.txt"), text("c.csv")), ("Tên,Giá\r\nNguyễn,1\r\n".into(), "\u{feff}\"Tên\",\"Giá\"\r\n\"Nguyễn\",\"1\"\r\n".into()));
        assert_eq!((text("danh sách ế.txt"), text("f.txt"), text("h.ini")), ("danh sách ế.txt\r\n".into(), "Café;gia=1\r\nmới ế\r\n".into(), "tên=ế\r\n".into()));
        assert_eq!(left.exit_code, Some(3), "{}", left.output);
        for n in ["a.csv", "b.txt", "c.csv", "danh sách ế.txt", "f.txt", "h.ini"] {
            assert!(left.output.contains(&format!("PUNI: {n} was in the old code page")), "{n}: {}", left.output);
        }
        // Where every letter fits it stays in the old one, without a word.
        assert_eq!((stay.output.trim(), stay.exit_code), ("é\n0", Some(0)));
        assert_eq!((read("d.ini"), read("e.bat")), (b"t\xean=\xe9\r\n".to_vec(), b"Caf\xe9;gi\xe1=1\r\n".to_vec()));
        assert_eq!(read("g.txt"), b"Caf\xe9;gia=1\r\n\xe9\r\n");
        // A file that begins with the mark keeps it; no other one gets it.
        assert_eq!((text("m.csv"), text("p.ps1"), text("q.txt")), ("\u{feff}Giá ế 2\r\n".into(), "\u{feff}Giá ế 2\r\n".into(), "\u{feff}Giá ế 1\r\nế\r\n".into()));
        assert_eq!((text("n.json"), text("new.txt"), marks.output.trim()), ("{}".into(), "ế\r\n".into(), ""));
        let _ = std::fs::remove_dir_all(dir);
    }

    /// What is started behind such a change finds the file in its code page, and
    /// hears of a new one at once; so does one that never comes to its end.
    #[cfg(windows)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn the_next_program_finds_an_old_file_as_it_stays() {
        if !has_old_files() {
            return;
        }
        let m = ExecSessionManager::new();
        let dir = std::env::temp_dir().join(format!("puni-next-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&dir).unwrap();
        for n in ["a.ini", "b.ini", "c.ini", "d.ini", "e.ini"] {
            std::fs::write(dir.join(n), b"ten=Caf\xe9\r\nport=80\r\n").unwrap();
        }
        let at = |c: &str| ExecSpec { cwd: dir.clone(), ..spec(c) };
        let server = async {
            let id = m.start(at("(Get-Content e.ini) -replace '80','81' | Set-Content e.ini; ping -n 90 127.0.0.1")).await.unwrap();
            let p = m.interact(&id, None, false, Wait::For("127.0.0.1".into(), 40_000)).await.unwrap();
            assert!(!p.done, "{}", p.output);
            m.terminate(&id).await.unwrap()
        };
        let (next, lacks, _) = tokio::join!(
            run(&m, at("(Get-Content a.ini) -replace '80','81' | Set-Content a.ini; cmd /c copy a.ini a2.ini | Out-Null; (gc a.ini) -replace '81','82' | sc a.ini; Copy-Item a.ini a3.ini\n'x','é' | % { cmd /c rem; $_ } | Set-Content b.ini; 'ê' | % { cmd /c rem; $_ } | Add-Content b.ini; cmd /c exit 3; \"$LASTEXITCODE $? $($Error.Count)\"")),
            run(&m, at("(Get-Content c.ini) -replace '80','ế' | Set-Content c.ini; cmd /c echo runs; Set-Content d.ini 'x'; [Environment]::Exit(5)")),
            server,
        );
        let read = |n: &str| std::fs::read(dir.join(n)).unwrap();
        for (n, port) in [("a2.ini", "81"), ("a3.ini", "82"), ("a.ini", "82"), ("e.ini", "81")] {
            assert_eq!(read(n), [&b"ten=Caf\xe9\r\nport="[..], port.as_bytes(), b"\r\n"].concat(), "{n}");
        }
        // Not in the middle of a pipeline that writes it.
        assert_eq!(read("b.ini"), b"x\r\n\xe9\r\n\xea\r\n");
        assert_eq!((next.output.trim(), next.exit_code), ("3 False 0", Some(3)));
        assert_eq!((read("c.ini"), lacks.exit_code), ("ten=Café\r\nport=ế\r\n".into(), Some(5)));
        let said = lacks.output.find("PUNI: c.ini was in the old code page");
        assert!(said.is_some() && said < lacks.output.find("runs"), "{}", lacks.output);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn only_a_command_about_files_is_asked_about_them() {
        for c in ["'x' | tee a", "get-content a", "(gc a) -replace 'x','y' | sc a", "'x' >> a", "import-csv a", "ls | sls x", ".\\run.ps1"] {
            assert!(handles_files(c), "{c}");
        }
        for c in ["npm test 2>&1", "get-process", "get-childitem -recurse 2>$null | measure-object", "$x.gca"] {
            assert!(!handles_files(c), "{c}");
        }
    }

    #[test]
    fn python3_stands_in_only_where_it_is_missing() {
        let (is, works) = (|| shell_env::Python3::Is("python"), || shell_env::Python3::Works);
        assert!(bash_start("python3 a.py", "", is).contains("python3(){ python \"$@\"; }"));
        assert_eq!((bash_start("python3 a.py", "set -o pipefail", works), bash_start("python a.py", "", is)), ("set -o pipefail".into(), "".into()));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn what_a_command_leaves_behind_is_told() {
        let Some(bash) = shell_env::shells().bash else { return };
        let m = ExecSessionManager::new();
        let b = |c: &str| with(c, ShellKind::Bash(bash.clone()));
        // (On a busy PC the program behind `&` begins late.)
        let (ended, stays) = tokio::join!(run(&m, b("ping -n 30 127.0.0.1 & echo hi")), run(&m, b("ping -n 15 127.0.0.1 > /dev/null 2>&1 & sleep 2; echo hi")));
        assert!(ended.exit_code == Some(0) && ended.output.contains("hi"), "{}", ended.output);
        let told = format_poll("x", &ended, 1_000);
        assert!(told.contains("ended together with this command: PING.EXE") && ended.elapsed_s < 10.0, "{told}");
        let told = format_poll("x", &stays, 1_000);
        assert!(told.contains("still running on its own, outside PUNI: PING.EXE (pid "), "{told}");
        assert_eq!(run(&m, b("echo hi")).await.left, None);
    }

    /// A window program without a window, which answers as long as it lives.
    struct Opened(PathBuf);

    impl Opened {
        fn new() -> Self {
            let dir = std::env::temp_dir().join(format!("puni-opened-{}", uuid::Uuid::new_v4().simple()));
            std::fs::create_dir_all(&dir).unwrap();
            let ask = "Set f = CreateObject(\"Scripting.FileSystemObject\")\r\nhere = f.GetParentFolderName(WScript.ScriptFullName)\r\nf.CreateTextFile(here & \"\\up\").Close\r\nFor i = 1 To 400\r\nWScript.Sleep 50\r\nIf f.FileExists(here & \"\\ask\") Then\r\nf.CreateTextFile(here & \"\\alive\").Close\r\nWScript.Quit\r\nEnd If\r\nNext\r\n";
            std::fs::write(dir.join("o.vbs"), ask).unwrap();
            Self(dir)
        }

        fn script(&self) -> String {
            self.0.join("o.vbs").to_string_lossy().into_owned()
        }

        async fn appears(&self, name: &str, tries: u32) -> bool {
            for _ in 0..tries {
                if self.0.join(name).exists() {
                    return true;
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            false
        }

        async fn alive(&self) -> bool {
            std::fs::write(self.0.join("ask"), "").unwrap();
            self.appears("alive", 40).await
        }
    }

    impl Drop for Opened {
        fn drop(&mut self) {
            let _ = std::fs::write(self.0.join("ask"), "");
            std::thread::sleep(Duration::from_millis(150));
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn what_a_command_opened_outlives_it_but_not_its_end_by_force() {
        let m = ExecSessionManager::new();
        // Without the command's pipes, and (opened directly) with them.
        let (a, b) = (Opened::new(), Opened::new());
        let start = format!("Start-Process wscript -ArgumentList '//B','{}'", a.script());
        let (pa, pb) = tokio::join!(run(&m, spec(&start)), run(&m, with(&format!("start \"\" wscript //B \"{}\"", b.script()), ShellKind::Cmd)));
        assert_eq!((pa.exit_code, pb.exit_code), (Some(0), Some(0)), "{} {}", pa.output, pb.output);
        assert!(pb.elapsed_s < 8.0, "the opened program does not hold the result up: {}", pb.elapsed_s);
        assert!(a.appears("up", 100).await && b.appears("up", 100).await);
        let (alive_a, alive_b) = tokio::join!(a.alive(), b.alive());
        assert!(alive_a && alive_b, "{alive_a} {alive_b}");
        if let Some(bash) = shell_env::shells().bash {
            let e = Opened::new();
            let p = run(&m, with(&format!("start \"\" wscript //B '{}'", e.script()), ShellKind::Bash(bash))).await;
            assert!(p.exit_code == Some(0) && p.elapsed_s < 8.0, "{} {}", p.output, p.elapsed_s);
            assert!(e.appears("up", 100).await && e.alive().await && p.left.is_some_and(|l| l.contains("wscript")));
        }
        // Stop ends all of it.
        let c = Opened::new();
        let id = m.start(spec(&format!("Start-Process wscript -ArgumentList '//B','{}'; Start-Sleep -Seconds 30", c.script()))).await.unwrap();
        assert!(c.appears("up", 300).await);
        assert_eq!(m.terminate(&id).await.unwrap().reason, "terminated");
        assert!(!c.alive().await);
        // So does a time limit.
        let d = Opened::new();
        let mut limited = spec(&format!("Start-Process wscript -ArgumentList '//B','{}'; Start-Sleep -Seconds 30", d.script()));
        limited.max_runtime = Some(Duration::from_secs(6));
        assert_eq!(run(&m, limited).await.reason, "max_runtime");
        assert!(d.0.join("up").exists() && !d.alive().await);
        // A console program left behind with the pipes is ended, as before.
        let p = run(&m, with("start /b ping -n 30 127.0.0.1", ShellKind::Cmd)).await;
        assert!(p.done && p.elapsed_s < 10.0, "{}", p.elapsed_s);
    }

    #[test]
    fn text_is_decoded_line_by_line() {
        let mut c = "xin ch".as_bytes().to_vec();
        c.extend([0xC3]); // the first half of "à"
        assert_eq!(take_text(&mut c, false), "xin ch");
        c.extend([0xA0, b'o', b'\n']);
        assert_eq!(take_text(&mut c, false), "ào\n");
        assert!(c.is_empty());
    }
}
