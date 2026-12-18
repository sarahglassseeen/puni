//! Child-process helpers: no console window for any child, and Windows Job
//! Objects so killing a command also kills everything it started.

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

/// A job object that kills its processes when terminated or dropped, unless it
/// is released.
pub struct Job {
    #[cfg(windows)]
    handle: windows_sys::Win32::Foundation::HANDLE,
}

// The handle is only used through thread-safe Win32 calls.
unsafe impl Send for Job {}
unsafe impl Sync for Job {}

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
        unsafe {
            use windows_sys::Win32::Foundation::CloseHandle;
            use windows_sys::Win32::System::JobObjects::*;
            let job = CreateJobObjectW(std::ptr::null(), std::ptr::null());
            if job.is_null() {
                return None;
            }
            let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = std::mem::zeroed();
            info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
            let set = SetInformationJobObject(
                job,
                JobObjectExtendedLimitInformation,
                &info as *const _ as *const core::ffi::c_void,
                std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
            );
            if set == 0 || AssignProcessToJobObject(job, raw as _) == 0 {
                CloseHandle(job);
                return None;
            }
            Some(Job { handle: job })
        }
    }

    /// Lets go of the processes in the job: what is still running goes on
    /// without us.
    pub fn release(self) {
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
            self.programs().iter().any(|p| !p.file_name().is_some_and(|n| n.eq_ignore_ascii_case("conhost.exe") || n.eq_ignore_ascii_case("OpenConsole.exe")) && made_for_windows(p))
        }
        #[cfg(not(windows))]
        false
    }

    /// The program files of the processes in the job.
    #[cfg(windows)]
    fn programs(&self) -> Vec<std::path::PathBuf> {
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
                    out.push(std::ffi::OsString::from_wide(&name[..len as usize]).into());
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

/// Whether a program file asks for the Windows subsystem rather than a console.
#[cfg(windows)]
fn made_for_windows(exe: &std::path::Path) -> bool {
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

    #[test]
    fn program_files_tell_what_they_are_made_for() {
        let windows = std::path::PathBuf::from(std::env::var("SystemRoot").unwrap());
        assert!(made_for_windows(&windows.join("explorer.exe")));
        assert!(!made_for_windows(&windows.join("System32\\cmd.exe")));
        assert!(!made_for_windows(&windows.join("win.ini")) && !made_for_windows(&windows.join("nothing.exe")));
    }
}
