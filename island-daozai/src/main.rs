#![cfg_attr(windows, windows_subsystem = "windows")]
//! Daozai's own exe: everything lives in the library (`daozai::shell`), so PUNI can run it too.

fn main() -> std::process::ExitCode {
    daozai::shell::main()
}
