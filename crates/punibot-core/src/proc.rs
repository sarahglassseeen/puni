//! Child-process helpers: no console window for any child, Windows Job
//! Objects so killing a command also kills everything it started, and a watch
//! over such a job: every process that starts in it is held still until a
//! [`Warden`] has looked at it.

use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, SystemTime};

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|p| p.into_inner())
}

/// `CREATE_NO_WINDOW`: a GUI app's children would otherwise flash a console.
pub const CREATE_NO_WINDOW: u32 = 0x0800_0000;

pub fn hide_std(cmd: &mut std::process::Command) -> &mut std::process::Command {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    cmd
}

pub fn hide(cmd: &mut tokio::process::Command) -> &mut tokio::process::Command {
    #[cfg(windows)]
    cmd.creation_flags(CREATE_NO_WINDOW);
    cmd
}

/// A process at its birth, before it has done anything.
#[derive(Debug, Clone, Default)]
pub struct Born {
    pub pid: u32,
    /// The process that started it.
    pub parent: u32,
    pub program: PathBuf,
    /// Its whole command line.
    pub line: String,
    /// The folder it runs in, once somebody has asked for it ([`Fate::Wait`]).
    pub folder: Option<PathBuf>,
}

/// What becomes of a process that was just born.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Fate {
    Go,
    /// It is ended (exit code 1); the others go on.
    End,
    /// That cannot be told without the folder it runs in.
    Wait,
}

/// Looks at every process of a watched job before it runs.
pub trait Warden: Send + Sync {
    /// `last`: what is missing cannot be read, and is not waited for any more.
    fn born(&self, p: &Born, last: bool) -> Fate;
    /// It has ended.
    fn ended(&self, _pid: u32) {}
    /// What the whole job does, noted as long as it runs (see [`Diary`]).
    fn diary(&self, _its: Arc<Mutex<Diary>>) {}
}

/// Runs `f`, which may take its time, without holding up the other tasks of the
/// runtime. Windows begins with a program only once the antivirus has looked at
/// it, and that one may ask the user first.
pub fn aside<T>(f: impl FnOnce() -> T) -> T {
    use tokio::runtime::{Handle, RuntimeFlavor};
    let several = Handle::try_current().is_ok_and(|h| h.runtime_flavor() == RuntimeFlavor::MultiThread);
    if several { tokio::task::block_in_place(f) } else { f() }
}

/// `cmd.spawn()`, see [`aside`].
pub fn spawn(cmd: &mut tokio::process::Command) -> std::io::Result<tokio::process::Child> {
    aside(|| cmd.spawn())
}

/// Starts `cmd` in a job of its own. With a `warden` its first process waits
/// until it is in the job, so that nothing it starts slips through.
pub fn start(cmd: &mut tokio::process::Command, warden: Option<Arc<dyn Warden>>) -> std::io::Result<(tokio::process::Child, Option<Job>)> {
    hide(cmd);
    #[cfg(windows)]
    if let Some(warden) = warden {
        use windows_sys::Win32::System::Threading::CREATE_SUSPENDED;
        tell_arguments(cmd);
        cmd.creation_flags(CREATE_NO_WINDOW | CREATE_SUSPENDED);
        let mut child = spawn(cmd)?;
        let job = child.raw_handle().and_then(|h| Job::watched(h, warden)).or_else(|| Job::assign(&child));
        if !child.raw_handle().is_some_and(watch::go_on) {
            let _ = child.start_kill();
            return Err(std::io::Error::other("it could not be set going"));
        }
        return Ok((child, job));
    }
    #[cfg(not(windows))]
    let _ = warden;
    let child = spawn(cmd)?;
    let job = Job::assign(&child);
    Ok((child, job))
}

/// Like `cmd.output()`, with every process of it looked at by `warden`.
pub async fn output(cmd: &mut tokio::process::Command, warden: Option<Arc<dyn Warden>>) -> std::io::Result<std::process::Output> {
    use std::process::Stdio;
    if warden.is_none() {
        return spawn(cmd.stdout(Stdio::piped()).stderr(Stdio::piped()))?.wait_with_output().await;
    }
    let (child, job) = start(cmd.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped()).kill_on_drop(true), warden)?;
    let out = child.wait_with_output().await;
    // What it opened for somebody stays open, as it does without a job.
    if let Some(job) = job {
        job.release();
    }
    out
}

/// Git Bash hands its own programs (`rm`, `sed`) their arguments behind
/// Windows' back, unless it is asked to say them aloud.
#[cfg(windows)]
fn tell_arguments(cmd: &mut tokio::process::Command) {
    let given = cmd.as_std().get_envs().find(|(k, _)| k.eq_ignore_ascii_case("MSYS")).map(|(_, v)| v.unwrap_or_default().to_string_lossy().into_owned());
    let had = given.or_else(|| std::env::var("MSYS").ok()).unwrap_or_default();
    cmd.env("MSYS", format!("{had} wincmdln").trim());
}

/// Ends PUNI itself at once, whoever holds it up: `exit` would wait for others
/// first. Windows closes all it has open, and every [`Job`] with that.
pub fn end_self() -> ! {
    #[cfg(windows)]
    unsafe {
        use windows_sys::Win32::System::Threading::{GetCurrentProcess, TerminateProcess};
        TerminateProcess(GetCurrentProcess(), 0);
    }
    std::process::exit(0)
}

/// The folder a process stands in, read out of its memory. A virus scanner may
/// keep that closed for the first milliseconds of its life.
pub fn folder(pid: u32) -> Option<PathBuf> {
    #[cfg(all(windows, target_pointer_width = "64"))]
    {
        watch::folder(pid)
    }
    #[cfg(not(all(windows, target_pointer_width = "64")))]
    {
        let _ = pid;
        None
    }
}

/// A job object that kills its processes when terminated or dropped, unless it
/// is released.
pub struct Job {
    #[cfg(windows)]
    handle: windows_sys::Win32::Foundation::HANDLE,
    diary: Arc<Mutex<Diary>>,
}

// The handle is only used through thread-safe Win32 calls.
unsafe impl Send for Job {}
unsafe impl Sync for Job {}

/// The programs that have a TCP port open for others to connect to.
#[cfg(windows)]
fn listening() -> Vec<u32> {
    use windows_sys::Win32::NetworkManagement::IpHelper::{GetExtendedTcpTable, MIB_TCP6ROW_OWNER_PID, MIB_TCPROW_OWNER_PID, TCP_TABLE_OWNER_PID_LISTENER};
    use windows_sys::Win32::Networking::WinSock::{AF_INET, AF_INET6};
    // The number of rows, then the rows; every field of theirs is a multiple of
    // four bytes long, so they begin right behind it.
    let owners = |family: u16, row: usize, owner: usize| -> Vec<u32> {
        let mut size = 16 * 1024u32;
        for _ in 0..4 {
            let mut table = vec![0u32; size as usize / 4 + 1];
            let mut room = (table.len() * 4) as u32;
            match unsafe { GetExtendedTcpTable(table.as_mut_ptr().cast(), &mut room, 0, family as u32, TCP_TABLE_OWNER_PID_LISTENER, 0) } {
                0 => return table[1..].chunks_exact(row / 4).take(table[0] as usize).map(|r| r[owner / 4]).collect(),
                // Too small: there may be more by the next call.
                122 => size = room.saturating_add(4 * 1024),
                _ => break,
            }
        }
        Vec::new()
    };
    let mut ids = owners(AF_INET, std::mem::size_of::<MIB_TCPROW_OWNER_PID>(), std::mem::offset_of!(MIB_TCPROW_OWNER_PID, dwOwningPid));
    ids.extend(owners(AF_INET6, std::mem::size_of::<MIB_TCP6ROW_OWNER_PID>(), std::mem::offset_of!(MIB_TCP6ROW_OWNER_PID, dwOwningPid)));
    ids
}

/// What the programs of a job have done, as Windows counts it.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Done {
    /// Bytes written, in whatever way.
    pub bytes: u64,
    /// How often something was written.
    pub writes: u64,
    /// How often anything was done at all.
    pub acts: u64,
}

/// What a job had done at which time, noted twice a second while it runs: who
/// made a file is told by what the job did when it came.
#[derive(Debug, Clone, Default)]
pub struct Diary {
    /// First and last time this was the count.
    seen: Vec<(SystemTime, SystemTime, Done)>,
    /// It had work done by a program outside of the job (a container, a daemon,
    /// Excel), and that is not in the count.
    pub elsewhere: bool,
}

/// File systems keep their own time, a tick behind.
const TICK: Duration = Duration::from_millis(30);

impl Diary {
    pub fn note(&mut self, job: &Job) {
        if let Some((at, done)) = job.note() {
            self.add(at, done);
        }
    }

    pub fn add(&mut self, at: SystemTime, done: Done) {
        match self.seen.last_mut() {
            Some(l) if l.2 == done => l.1 = at,
            _ => {
                // (Hours of a busy server: every second note will do.)
                if self.seen.len() >= 20_000 {
                    let mut n = 0;
                    self.seen.retain(|_| {
                        n += 1;
                        n % 2 == 1
                    });
                }
                self.seen.push((at, at, done));
            }
        }
    }

    /// `None` when nothing could be noted: then it tells nothing.
    pub fn told(self) -> Option<Self> {
        (!self.seen.is_empty()).then_some(self)
    }

    /// Whether it tells what was done at this time: of the moment since the last
    /// note nobody knows anything.
    pub fn knows(&self, at: SystemTime) -> bool {
        self.seen.last().is_some_and(|s| s.1 >= at + TICK)
    }

    /// Everything it has done.
    pub fn total(&self) -> Done {
        self.seen.last().map_or(Done::default(), |s| s.2)
    }

    /// What it did between two times, and half a second around them at most.
    pub fn during(&self, from: SystemTime, to: SystemTime) -> Done {
        let first = self.seen.iter().rev().find(|s| s.0 + TICK <= from).map_or(Done::default(), |s| s.2);
        let last = self.seen.iter().find(|s| s.1 >= to + TICK).map_or(self.total(), |s| s.2);
        Done { bytes: last.bytes.saturating_sub(first.bytes), writes: last.writes.saturating_sub(first.writes), acts: last.acts.saturating_sub(first.acts) }
    }
}

impl Job {
    /// Create a kill-on-close job and put the child in it. Returns `None`
    /// when the platform or the call does not allow it (the command still
    /// runs; only tree-kill is lost).
    pub fn assign(child: &tokio::process::Child) -> Option<Job> {
        #[cfg(windows)]
        {
            Self::assign_raw(child.raw_handle()?)
        }
        #[cfg(not(windows))]
        {
            let _ = child;
            None
        }
    }

    /// [`Job::assign`] for a `std::process::Child`.
    pub fn assign_std(child: &std::process::Child) -> Option<Job> {
        #[cfg(windows)]
        {
            use std::os::windows::io::AsRawHandle;
            Self::assign_raw(child.as_raw_handle())
        }
        #[cfg(not(windows))]
        {
            let _ = child;
            None
        }
    }

    #[cfg(windows)]
    fn assign_raw(raw: std::os::windows::io::RawHandle) -> Option<Job> {
        let job = Self::empty()?;
        job.put(raw).then_some(job)
    }

    #[cfg(windows)]
    fn empty() -> Option<Job> {
        unsafe {
            use windows_sys::Win32::System::JobObjects::*;
            let handle = CreateJobObjectW(std::ptr::null(), std::ptr::null());
            if handle.is_null() {
                return None;
            }
            let job = Job { handle, diary: Arc::default() };
            let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = std::mem::zeroed();
            info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
            let set = SetInformationJobObject(
                handle,
                JobObjectExtendedLimitInformation,
                &info as *const _ as *const core::ffi::c_void,
                std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
            );
            (set != 0).then_some(job)
        }
    }

    #[cfg(windows)]
    fn put(&self, raw: std::os::windows::io::RawHandle) -> bool {
        unsafe { windows_sys::Win32::System::JobObjects::AssignProcessToJobObject(self.handle, raw as _) != 0 }
    }

    /// [`Job::assign`] with every process of the job looked at by `warden`,
    /// the first one included.
    #[cfg(windows)]
    fn watched(raw: std::os::windows::io::RawHandle, warden: Arc<dyn Warden>) -> Option<Job> {
        let job = Self::empty()?;
        warden.diary(job.diary.clone());
        // Before anything is in it: what happens until the thread runs waits
        // in the port.
        let port = watch::Port::of(job.handle)?;
        if !job.put(raw) {
            return None;
        }
        // (Without a thread it is still a job, which ends with its command.)
        port.keep(warden, &[]);
        Some(job)
    }

    /// Has every process that starts in the job from now on looked at, aside
    /// from those that `run` already.
    pub fn watch(&self, warden: Arc<dyn Warden>, run: &[u32]) -> bool {
        warden.diary(self.diary.clone());
        #[cfg(windows)]
        {
            watch::Port::of(self.handle).is_some_and(|p| p.keep(warden, run))
        }
        #[cfg(not(windows))]
        {
            let _ = (warden, run);
            false
        }
    }

    /// Whether a program is still in it (the host of its console aside, which
    /// ends a moment later).
    pub fn is_running(&self) -> bool {
        #[cfg(windows)]
        {
            self.programs().iter().any(|(_, p)| !is_console_host(p))
        }
        #[cfg(not(windows))]
        false
    }

    /// The ids of the processes in the job.
    pub fn ids(&self) -> Vec<u32> {
        #[cfg(windows)]
        {
            self.programs().into_iter().map(|(id, _)| id).collect()
        }
        #[cfg(not(windows))]
        Vec::new()
    }

    /// Whether one of its programs waits for connections: what a server does, and
    /// a build or a `curl` that only names an address does not.
    pub fn listens(&self) -> bool {
        #[cfg(windows)]
        {
            let ids = self.ids();
            !ids.is_empty() && listening().iter().any(|id| ids.contains(id))
        }
        #[cfg(not(windows))]
        true
    }

    /// Lets go of the processes in the job: what is still running goes on
    /// without us (a warden goes on looking at what they start).
    pub fn release(&self) {
        #[cfg(windows)]
        unsafe {
            use windows_sys::Win32::System::JobObjects::*;
            let free: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = std::mem::zeroed();
            SetInformationJobObject(self.handle, JobObjectExtendedLimitInformation, &free as *const _ as *const core::ffi::c_void, std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32);
        }
    }

    /// Whether a program made for windows (Notepad, a browser) is in the job,
    /// not only console programs.
    pub fn has_window_program(&self) -> bool {
        #[cfg(windows)]
        {
            self.programs().iter().any(|(_, p)| !is_console_host(p) && made_for_windows(p))
        }
        #[cfg(not(windows))]
        false
    }

    /// What still runs in the job: process id and program name, without shells
    /// and console hosts.
    pub fn left(&self) -> Vec<(u32, String)> {
        #[cfg(windows)]
        {
            const NOT_TOLD: &[&str] = &["conhost.exe", "openconsole.exe", "bash.exe", "sh.exe", "cmd.exe", "powershell.exe", "pwsh.exe"];
            self.programs().iter().filter_map(|(id, p)| Some((*id, p.file_name()?.to_string_lossy().into_owned()))).filter(|(_, n)| !NOT_TOLD.contains(&n.to_lowercase().as_str())).collect()
        }
        #[cfg(not(windows))]
        Vec::new()
    }

    #[cfg(not(windows))]
    pub fn programs(&self) -> Vec<(u32, PathBuf)> {
        Vec::new()
    }

    /// What all its processes have done so far, those that have ended included.
    pub fn done(&self) -> Option<Done> {
        #[cfg(windows)]
        unsafe {
            use windows_sys::Win32::System::JobObjects::*;
            let mut info: JOBOBJECT_BASIC_AND_IO_ACCOUNTING_INFORMATION = std::mem::zeroed();
            let size = std::mem::size_of::<JOBOBJECT_BASIC_AND_IO_ACCOUNTING_INFORMATION>() as u32;
            let ok = QueryInformationJobObject(self.handle, JobObjectBasicAndIoAccountingInformation, &mut info as *mut _ as *mut core::ffi::c_void, size, std::ptr::null_mut());
            let io = &info.IoInfo;
            (ok != 0).then(|| Done {
                bytes: io.WriteTransferCount.saturating_add(io.OtherTransferCount),
                writes: io.WriteOperationCount,
                acts: io.ReadOperationCount.saturating_add(io.WriteOperationCount).saturating_add(io.OtherOperationCount),
            })
        }
        #[cfg(not(windows))]
        None
    }

    /// The processor time all its processes have used so far, in milliseconds.
    /// Who only computes reads and writes nothing, and [`Job::done`] stands still.
    pub fn computed_ms(&self) -> u64 {
        #[cfg(windows)]
        unsafe {
            use windows_sys::Win32::System::JobObjects::*;
            let mut info: JOBOBJECT_BASIC_ACCOUNTING_INFORMATION = std::mem::zeroed();
            let size = std::mem::size_of::<JOBOBJECT_BASIC_ACCOUNTING_INFORMATION>() as u32;
            let ok = QueryInformationJobObject(self.handle, JobObjectBasicAccountingInformation, &mut info as *mut _ as *mut core::ffi::c_void, size, std::ptr::null_mut());
            // (Windows counts in steps of 100 ns.)
            if ok == 0 { 0 } else { info.TotalUserTime.saturating_add(info.TotalKernelTime).max(0) as u64 / 10_000 }
        }
        #[cfg(not(windows))]
        0
    }

    /// Notes that in its diary.
    pub fn note(&self) -> Option<(SystemTime, Done)> {
        let (done, at) = (self.done()?, SystemTime::now());
        lock(&self.diary).add(at, done);
        Some((at, done))
    }

    /// What was noted of it so far, and will be.
    pub fn diary(&self) -> Arc<Mutex<Diary>> {
        self.diary.clone()
    }

    /// The process ids and program files of the processes in the job.
    #[cfg(windows)]
    pub fn programs(&self) -> Vec<(u32, PathBuf)> {
        use std::os::windows::ffi::OsStringExt;
        use windows_sys::Win32::Foundation::CloseHandle;
        use windows_sys::Win32::System::JobObjects::*;
        use windows_sys::Win32::System::Threading::{OpenProcess, QueryFullProcessImageNameW, PROCESS_QUERY_LIMITED_INFORMATION};
        // Room for 500 processes; when there are more the first ones are told.
        let mut buf = [0usize; 512];
        let list = buf.as_mut_ptr() as *mut JOBOBJECT_BASIC_PROCESS_ID_LIST;
        let mut out = Vec::new();
        unsafe {
            QueryInformationJobObject(self.handle, JobObjectBasicProcessIdList, list as *mut core::ffi::c_void, std::mem::size_of_val(&buf) as u32, std::ptr::null_mut());
            let ids = std::slice::from_raw_parts(std::ptr::addr_of!((*list).ProcessIdList) as *const usize, ((*list).NumberOfProcessIdsInList as usize).min(500));
            for id in ids {
                let process = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, *id as u32);
                if process.is_null() {
                    continue;
                }
                let mut name = [0u16; 1024];
                let mut len = name.len() as u32;
                if QueryFullProcessImageNameW(process, 0, name.as_mut_ptr(), &mut len) != 0 {
                    out.push((*id as u32, std::ffi::OsString::from_wide(&name[..len as usize]).into()));
                }
                CloseHandle(process);
            }
        }
        out
    }

    /// Kill every process in the job.
    pub fn terminate(&self) {
        #[cfg(windows)]
        unsafe {
            windows_sys::Win32::System::JobObjects::TerminateJobObject(self.handle, 1);
        }
    }
}

/// The watch over a job. Windows posts a message to a completion port for
/// every process that comes into the job, about 0.2 ms after it was made and
/// before its first thread has run: whoever made it is still busy with it. A
/// thread that comes before all others stops it there, and does nothing else:
/// asking about one of them may take a while (a file on a server that is
/// away), and no other may slip by meanwhile. That is done by a second thread.
#[cfg(windows)]
mod watch {
    use super::{Born, Fate, Warden};
    use std::collections::HashSet;
    use std::os::windows::io::RawHandle;
    use std::path::PathBuf;
    use std::sync::mpsc::{channel, Receiver, RecvTimeoutError, Sender};
    use std::sync::Arc;
    use std::time::{Duration, Instant};
    use windows_sys::Win32::Foundation::{CloseHandle, GetLastError, HANDLE, INVALID_HANDLE_VALUE, WAIT_TIMEOUT};
    use windows_sys::Win32::System::JobObjects::{JobObjectAssociateCompletionPortInformation, SetInformationJobObject, JOBOBJECT_ASSOCIATE_COMPLETION_PORT};
    use windows_sys::Win32::System::Threading::*;
    use windows_sys::Win32::System::IO::{CreateIoCompletionPort, GetQueuedCompletionStatusEx, OVERLAPPED_ENTRY};

    #[link(name = "ntdll", kind = "raw-dylib")]
    extern "system" {
        fn NtSuspendProcess(process: HANDLE) -> i32;
        fn NtResumeProcess(process: HANDLE) -> i32;
        fn NtQueryInformationProcess(process: HANDLE, class: i32, out: *mut core::ffi::c_void, size: u32, got: *mut u32) -> i32;
    }

    const NONE_LEFT: u32 = 4;
    const NEW_PROCESS: u32 = 6;
    const EXITED: u32 = 7;
    const CRASHED: u32 = 8;
    /// How long a process is held for the folder it runs in, for what it is
    /// called with, without which nothing can be said of it, and how often that
    /// is tried.
    const PATIENCE: Duration = Duration::from_millis(150);
    const LONG: Duration = Duration::from_secs(5);
    const OFTEN: Duration = Duration::from_millis(2);

    struct Handle(HANDLE);

    // Only used through thread-safe Win32 calls.
    unsafe impl Send for Handle {}

    impl Drop for Handle {
        fn drop(&mut self) {
            unsafe {
                CloseHandle(self.0);
            }
        }
    }

    impl Handle {
        fn open(pid: u32, rights: u32) -> Option<Self> {
            let h = unsafe { OpenProcess(rights, 0, pid) };
            (!h.is_null()).then_some(Self(h))
        }
    }

    /// Sets a process that was made suspended going.
    pub fn go_on(process: RawHandle) -> bool {
        unsafe { NtResumeProcess(process as _) >= 0 }
    }

    /// Where the messages of a job arrive.
    pub struct Port(Handle);

    impl Port {
        pub fn of(job: HANDLE) -> Option<Self> {
            unsafe {
                let port = CreateIoCompletionPort(INVALID_HANDLE_VALUE, std::ptr::null_mut(), 0, 1);
                if port.is_null() {
                    return None;
                }
                let port = Self(Handle(port));
                let info = JOBOBJECT_ASSOCIATE_COMPLETION_PORT { CompletionKey: std::ptr::null_mut(), CompletionPort: port.0 .0 };
                let set = SetInformationJobObject(job, JobObjectAssociateCompletionPortInformation, &info as *const _ as *const core::ffi::c_void, std::mem::size_of::<JOBOBJECT_ASSOCIATE_COMPLETION_PORT>() as u32);
                (set != 0).then_some(port)
            }
        }

        /// Reads the messages on threads of its own, which end with the last
        /// process of the job. Returns once nothing but new processes can come:
        /// what is typed into a shell a moment later may start one that has
        /// done its work before a busy thread gets to it.
        pub fn keep(self, warden: Arc<dyn Warden>, run: &[u32]) -> bool {
            let thread = |name: &str| std::thread::Builder::new().name(name.into());
            let ((to, from), (ready, begun)) = (channel(), channel());
            let run: HashSet<u32> = run.iter().copied().collect();
            thread("puni-judge").spawn(move || judge(from, &*warden)).is_ok()
                && thread("puni-watch").spawn(move || self.read(to, ready, run)).is_ok()
                && begun.recv_timeout(Duration::from_secs(5)).is_ok()
        }

        /// `run`: Windows tells of the processes that are in the job already as
        /// if they were new. Nobody has to hold those.
        fn read(self, to: Sender<News>, ready: Sender<()>, mut run: HashSet<u32>) {
            unsafe {
                SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_TIME_CRITICAL);
            }
            let mut ready = Some(ready);
            let mut alive: HashSet<u32> = HashSet::new();
            // One has ended: when the job is let go of, no message tells of the
            // last of them.
            let mut ending = false;
            loop {
                let mut told: [OVERLAPPED_ENTRY; 32] = unsafe { std::mem::zeroed() };
                let mut n = 0u32;
                let wait = if ready.is_some() { 0 } else if ending { 2_000 } else { 60_000 };
                if unsafe { GetQueuedCompletionStatusEx(self.0 .0, told.as_mut_ptr(), told.len() as u32, &mut n, wait, 0) } == 0 {
                    n = 0;
                    if unsafe { GetLastError() } != WAIT_TIMEOUT {
                        return;
                    }
                }
                let mut over = false;
                for m in &told[..n as usize] {
                    let pid = m.lpOverlapped as usize as u32;
                    // (Where nobody listens any more it goes on at once.)
                    match m.dwNumberOfBytesTransferred {
                        NEW_PROCESS => {
                            alive.insert(pid);
                            if run.remove(&pid) {
                                continue;
                            }
                            if let Some(p) = Still::at_birth(pid) {
                                let _ = to.send(News::Born(p));
                            }
                        }
                        EXITED | CRASHED => {
                            alive.remove(&pid);
                            ending = true;
                            let _ = to.send(News::Ended(pid));
                        }
                        NONE_LEFT => over = true,
                        _ => {}
                    }
                }
                // All that was there has been told: from here on a process of
                // the same number is another one.
                if let Some(ready) = ready.take_if(|_| n == 0) {
                    run.clear();
                    let _ = ready.send(());
                    continue;
                }
                // Windows does not promise that every message arrives.
                if n == 0 {
                    alive.retain(|pid| runs(*pid));
                    over = alive.is_empty();
                    ending = false;
                }
                if over {
                    return;
                }
            }
        }
    }

    enum News {
        Born(Still),
        Ended(u32),
    }

    /// Asks the warden about each process that is held.
    fn judge(from: Receiver<News>, warden: &dyn Warden) {
        unsafe {
            SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_HIGHEST);
        }
        let mut held: Vec<Still> = Vec::new();
        loop {
            let first = if held.is_empty() { from.recv().map_err(|_| RecvTimeoutError::Disconnected) } else { from.recv_timeout(OFTEN) };
            match first {
                Err(RecvTimeoutError::Disconnected) if held.is_empty() => return,
                Err(RecvTimeoutError::Disconnected) => std::thread::sleep(OFTEN),
                Err(RecvTimeoutError::Timeout) => {}
                Ok(first) => {
                    for news in std::iter::once(first).chain(from.try_iter()) {
                        match news {
                            News::Born(mut p) => {
                                if !p.settled(warden) {
                                    held.push(p);
                                }
                            }
                            News::Ended(pid) => warden.ended(pid),
                        }
                    }
                }
            }
            held.retain_mut(|p| !p.settled(warden));
        }
    }

    fn runs(pid: u32) -> bool {
        let mut code = 0u32;
        Handle::open(pid, PROCESS_QUERY_LIMITED_INFORMATION).is_some_and(|h| unsafe { GetExitCodeProcess(h.0, &mut code) } != 0 && code == 259)
    }

    /// A process held still. It goes on when this is dropped, whatever
    /// happened meanwhile.
    struct Still {
        process: Handle,
        born: Born,
        since: Instant,
    }

    impl Drop for Still {
        fn drop(&mut self) {
            unsafe {
                NtResumeProcess(self.process.0);
            }
        }
    }

    impl Still {
        fn at_birth(pid: u32) -> Option<Self> {
            let process = Handle::open(pid, PROCESS_SUSPEND_RESUME | PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_TERMINATE)?;
            if unsafe { NtSuspendProcess(process.0) } < 0 {
                return None;
            }
            Some(Self { process, born: Born { pid, ..Default::default() }, since: Instant::now() })
        }

        /// Asks the warden; false: once more in a moment.
        fn settled(&mut self, warden: &dyn Warden) -> bool {
            let last = self.since.elapsed() > if self.born.line.is_empty() { LONG } else { PATIENCE };
            if last && self.born.folder.is_none() {
                // Most programs start where the one that started them stands.
                self.born.folder = folder(self.born.pid).or_else(|| folder(self.born.parent));
            }
            if self.born.line.is_empty() {
                let line = line(&self.process);
                // (What it was called by says it as well.)
                let program = Some(program(&self.process)).filter(|p| !p.as_os_str().is_empty()).unwrap_or_else(|| first_word(&line).into());
                self.born = Born { pid: self.born.pid, parent: basics(&self.process).map_or(0, |b| b[5] as u32), program, line, folder: self.born.folder.take() };
                if self.born.line.is_empty() && !last {
                    return false;
                }
            }
            loop {
                let fate = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| warden.born(&self.born, last))).unwrap_or(Fate::Go);
                match fate {
                    Fate::Go => return true,
                    Fate::End => {
                        unsafe {
                            TerminateProcess(self.process.0, 1);
                        }
                        return true;
                    }
                    Fate::Wait if last || self.born.folder.is_some() => return true,
                    Fate::Wait => {
                        self.born.folder = folder(self.born.pid);
                        if self.born.folder.is_none() {
                            return false;
                        }
                    }
                }
            }
        }
    }

    fn first_word(line: &str) -> &str {
        let line = line.trim_start();
        match line.strip_prefix('"') {
            Some(rest) => rest.split('"').next().unwrap_or(rest),
            None => line.split_whitespace().next().unwrap_or(line),
        }
    }

    /// PROCESS_BASIC_INFORMATION: [1] the PEB's address, [5] the parent's id.
    fn basics(process: &Handle) -> Option<[usize; 6]> {
        let mut b = [0usize; 6];
        (unsafe { NtQueryInformationProcess(process.0, 0, b.as_mut_ptr().cast(), std::mem::size_of_val(&b) as u32, std::ptr::null_mut()) } >= 0).then_some(b)
    }

    fn program(process: &Handle) -> PathBuf {
        use std::os::windows::ffi::OsStringExt;
        let mut name = [0u16; 1024];
        let mut len = name.len() as u32;
        if unsafe { QueryFullProcessImageNameW(process.0, 0, name.as_mut_ptr(), &mut len) } == 0 {
            return PathBuf::new();
        }
        std::ffi::OsString::from_wide(&name[..len as usize]).into()
    }

    /// The command line (ProcessCommandLineInformation: a UNICODE_STRING with
    /// its text behind it).
    fn line(process: &Handle) -> String {
        let mut buf = vec![0u64; 8_300];
        let ok = unsafe { NtQueryInformationProcess(process.0, 60, buf.as_mut_ptr().cast(), (buf.len() * 8) as u32, std::ptr::null_mut()) } >= 0;
        if !ok {
            return String::new();
        }
        let bytes = (buf[0] & 0xFFFF) as usize;
        let text = unsafe { std::slice::from_raw_parts(buf.as_ptr().add(2).cast::<u16>(), (bytes / 2).min((buf.len() - 2) * 4)) };
        String::from_utf16_lossy(text)
    }

    #[cfg(target_pointer_width = "64")]
    pub fn folder(pid: u32) -> Option<PathBuf> {
        use windows_sys::Win32::System::Diagnostics::Debug::ReadProcessMemory;
        let process = Handle::open(pid, PROCESS_QUERY_INFORMATION | PROCESS_VM_READ)?;
        let read = |at: usize, out: &mut [u16]| {
            let mut got = 0usize;
            let size = std::mem::size_of_val(out);
            at != 0 && unsafe { ReadProcessMemory(process.0, at as *const _, out.as_mut_ptr().cast(), size, &mut got) } != 0 && got == size
        };
        let word = |at: usize| {
            let mut w = [0u16; 4];
            read(at, &mut w).then(|| w.iter().rev().fold(0usize, |v, x| v << 16 | *x as usize))
        };
        // PEB.ProcessParameters, and in there CurrentDirectory.DosPath: its
        // length in bytes and where it stands.
        let params = word(basics(&process)?[1].checked_add(0x20)?).filter(|p| *p != 0)?;
        let (len, at) = (word(params + 0x38)? & 0xFFFF, word(params + 0x40)?);
        let mut text = vec![0u16; len / 2];
        if text.is_empty() || !read(at, &mut text) {
            return None;
        }
        let text = String::from_utf16_lossy(&text);
        let short = text.trim_end_matches('\\');
        Some(PathBuf::from(if short.ends_with(':') { &text } else { short }))
    }

    #[cfg(not(target_pointer_width = "64"))]
    fn folder(_pid: u32) -> Option<PathBuf> {
        None
    }
}

#[cfg(windows)]
fn is_console_host(program: &std::path::Path) -> bool {
    program.file_name().is_some_and(|n| n.eq_ignore_ascii_case("conhost.exe") || n.eq_ignore_ascii_case("OpenConsole.exe"))
}

/// Whether a program file asks for the Windows subsystem rather than a console.
pub(crate) fn made_for_windows(exe: &std::path::Path) -> bool {
    use std::io::Read;
    let mut head = Vec::new();
    let _ = std::fs::File::open(exe).map(|f| f.take(8192).read_to_end(&mut head));
    let at = |i: usize, n: usize| head.get(i..i + n).map(|b| b.iter().rev().fold(0usize, |v, b| v << 8 | *b as usize));
    // The PE header's place stands at 0x3C; Subsystem is 68 bytes into the
    // optional header, which follows 24 bytes of signature and file header.
    at(0x3C, 4).and_then(|pe| at(pe + 24 + 68, 2)) == Some(2)
}

impl Drop for Job {
    fn drop(&mut self) {
        #[cfg(windows)]
        unsafe {
            windows_sys::Win32::Foundation::CloseHandle(self.handle);
        }
    }
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;

    /// Ends every process whose command line holds a word, and takes its time
    /// over some.
    struct Strict {
        slow: &'static str,
        ends: &'static str,
        seen: std::sync::Mutex<Vec<String>>,
    }

    impl Warden for Strict {
        fn born(&self, p: &Born, _last: bool) -> Fate {
            self.seen.lock().unwrap().push(p.line.clone());
            if !self.slow.is_empty() && p.line.contains(self.slow) && !p.line.contains(self.ends) {
                std::thread::sleep(std::time::Duration::from_millis(1_500));
            }
            if p.line.contains(self.ends) && !p.line.contains("start") { Fate::End } else { Fate::Go }
        }
    }

    #[tokio::test]
    async fn no_process_slips_by_while_another_is_looked_at() {
        let file = std::env::temp_dir().join(format!("puni-watch-{}.txt", uuid::Uuid::new_v4().simple()));
        let warden = Arc::new(Strict { slow: "echo first", ends: "echo second", seen: Default::default() });
        let mut cmd = tokio::process::Command::new("cmd");
        // The first one is started beside the second one.
        cmd.raw_arg(format!("/d /s /c \"start /b cmd /d /c echo first & cmd /d /c echo second> \"{}\" & echo end\"", file.display()));
        let out = output(&mut cmd, Some(warden.clone())).await.unwrap();
        let (out, seen) = (String::from_utf8_lossy(&out.stdout).into_owned(), warden.seen.lock().unwrap().join("\n"));
        assert!(out.contains("first") && out.contains("end") && seen.contains("echo second"), "{out}\n{seen}");
        // (The shell made the file; nothing was ever written into it.)
        assert_eq!(std::fs::read_to_string(&file).unwrap_or_default(), "", "{seen}");
        let _ = std::fs::remove_file(&file);
    }

    #[tokio::test]
    async fn a_job_can_be_watched_from_the_middle_on() {
        let mut cmd = tokio::process::Command::new("cmd");
        cmd.raw_arg("/d /q /k").stdin(std::process::Stdio::piped()).stdout(std::process::Stdio::piped()).kill_on_drop(true);
        let (mut child, job) = start(&mut cmd, None).unwrap();
        let warden = Arc::new(Strict { slow: "", ends: "echo second", seen: Default::default() });
        assert!(job.as_ref().unwrap().watch(warden.clone(), &job.as_ref().unwrap().ids()));
        let mut to = child.stdin.take().unwrap();
        tokio::io::AsyncWriteExt::write_all(&mut to, b"cmd /d /c echo second\r\ncmd /d /c echo third\r\nexit\r\n").await.unwrap();
        let out = String::from_utf8_lossy(&child.wait_with_output().await.unwrap().stdout).into_owned();
        let seen = warden.seen.lock().unwrap();
        assert!(!out.contains("second") && out.contains("third"), "{out}\n{seen:?}");
        // The shell itself was there before: nobody held it.
        assert!(!seen.iter().any(|l| l.contains("/q /k")), "{seen:?}");
    }

    /// Whoever looks at the processes of a job knows what they did as well.
    #[tokio::test]
    async fn a_job_shares_what_it_notes() {
        #[derive(Default)]
        struct Reader(Mutex<Vec<Arc<Mutex<Diary>>>>);
        impl Warden for Reader {
            fn born(&self, _p: &Born, _last: bool) -> Fate {
                Fate::Go
            }
            fn diary(&self, its: Arc<Mutex<Diary>>) {
                lock(&self.0).push(its);
            }
        }
        let reader = Arc::new(Reader::default());
        let mut cmd = tokio::process::Command::new("cmd");
        cmd.raw_arg("/d /c echo x").stdout(std::process::Stdio::null());
        let (mut child, job) = start(&mut cmd, Some(reader.clone())).unwrap();
        child.wait().await.unwrap();
        let mut own = Diary::default();
        own.note(job.as_ref().unwrap());
        let its = lock(&reader.0).first().cloned().unwrap();
        let told = lock(&its).clone().told().unwrap();
        assert!(told.total().acts > 0 && told.total() == own.total(), "{told:?}\n{own:?}");
    }

    #[test]
    fn a_diary_tells_until_its_last_note() {
        let at = |ms: u64| SystemTime::UNIX_EPOCH + Duration::from_millis(ms);
        let mut d = Diary::default();
        assert!(!d.knows(at(0)) && d.clone().told().is_none());
        for (i, bytes) in (0u64..).zip([0, 5_000, 5_000, 5_100, 90_000]) {
            d.add(at(500 * i), Done { bytes, writes: i, acts: i });
        }
        assert!(d.knows(at(1_900)) && !d.knows(at(1_990)) && !d.knows(at(2_500)));
        assert_eq!((d.during(at(700), at(1_700)).bytes, d.total().bytes), (85_000, 90_000));
    }

    #[test]
    fn program_files_tell_what_they_are_made_for() {
        let windows = std::path::PathBuf::from(std::env::var("SystemRoot").unwrap());
        assert!(made_for_windows(&windows.join("explorer.exe")));
        assert!(!made_for_windows(&windows.join("System32\\cmd.exe")));
        assert!(!made_for_windows(&windows.join("win.ini")) && !made_for_windows(&windows.join("nothing.exe")));
    }
}
