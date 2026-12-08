//! Starts one sandboxed renderer child of this executable and reports
//! whether it came up: a reproduction of children that fail to start when
//! the browser runs in a console window (STATUS_DLL_INIT_FAILED,
//! 0xC0000142). Like `rustomium.exe`, a GUI-subsystem program that attaches
//! to its parent's console.
//!
//! ```text
//! conhost.exe cmd.exe /c target\debug\examples\console_child.exe <report file>
//! ```
#![cfg_attr(windows, windows_subsystem = "windows")]

use std::time::Duration;

use rustomium_ipc::{Endpoint, ProcessKind, ProcessLauncher, os};
use rustomium_sandbox::OsProcessLauncher;

fn main() {
    let args: Vec<String> = std::env::args().collect();
    if args.get(1).map(String::as_str) == Some("--child") {
        let link = os::child_link().expect("bootstrap link");
        let report = match rustomium_sandbox::lockdown(ProcessKind::Renderer) {
            Ok(r) => format!("child up, sandbox {:?} {:?}", r.level, r.applied),
            Err(e) => format!("child up, lockdown failed: {e}"),
        };
        eprintln!("console_child: {report}");
        let ep: Endpoint<String, ()> = link.into_endpoint().expect("endpoint");
        let _ = ep.sender.send(report);
        std::thread::sleep(Duration::from_millis(200));
        return;
    }
    attach_console();
    let out = args.get(1).cloned();
    let launcher = OsProcessLauncher::current_exe()
        .expect("exe")
        .with_args(vec!["--child".into()]);
    let result = match launcher.launch::<(), String>(ProcessKind::Renderer, |_| {}) {
        Ok(child) => match child
            .endpoint
            .receiver
            .recv_timeout(Duration::from_secs(20))
        {
            Ok(Some(r)) => format!("OK: {r}"),
            other => format!("FAILED: {other:?}: {:?}", child.join()),
        },
        Err(e) => format!("FAILED: launch: {e}"),
    };
    eprintln!("console_child: {result}");
    if let Some(out) = out {
        let _ = std::fs::write(out, &result);
    }
}

/// What `rustomium.exe` does for command-line modes: attach to the
/// parent's console and reopen `CONOUT$` as standard output and error.
#[cfg(windows)]
#[allow(unsafe_code)]
fn attach_console() {
    use windows_sys::Win32::Foundation::{GENERIC_READ, GENERIC_WRITE, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::Storage::FileSystem::{
        CreateFileW, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
    };
    use windows_sys::Win32::System::Console::{
        ATTACH_PARENT_PROCESS, AttachConsole, STD_ERROR_HANDLE, STD_OUTPUT_HANDLE, SetStdHandle,
    };
    if std::env::var_os("CONSOLE_CHILD_NO_ATTACH").is_some() {
        return;
    }
    // SAFETY: no preconditions; fails if the parent has no console.
    if unsafe { AttachConsole(ATTACH_PARENT_PROCESS) } == 0 {
        return;
    }
    let name: Vec<u16> = "CONOUT$".encode_utf16().chain([0]).collect();
    // SAFETY: NUL-terminated name; plain flags; null optional pointers.
    let h = unsafe {
        CreateFileW(
            name.as_ptr(),
            GENERIC_READ | GENERIC_WRITE,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            std::ptr::null(),
            OPEN_EXISTING,
            0,
            std::ptr::null_mut(),
        )
    };
    if h != INVALID_HANDLE_VALUE {
        // SAFETY: `h` stays open for the rest of the process.
        unsafe {
            SetStdHandle(STD_OUTPUT_HANDLE, h);
            SetStdHandle(STD_ERROR_HANDLE, h);
        }
    }
}

#[cfg(not(windows))]
fn attach_console() {}
