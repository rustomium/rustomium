//! Standard handles and native message boxes.
//!
//! On Windows `rustomium.exe` is a GUI-subsystem program (no console window
//! opens when it is started from Explorer or a shortcut). Started from a
//! terminal, its standard handles are whatever the shell passed: pipes or
//! files when the output is redirected (these just work), console handles,
//! or nothing. For command-line modes [`attach_parent_console`] attaches to
//! the terminal's console so `--version`, `--help`, `--screenshot` and
//! errors are visible.
//!
//! On Linux the handles are inherited; standard error "is missing" when it
//! is closed or a socket (the session journal when started from
//! a desktop launcher), so such starts write a log file as on Windows, and
//! message boxes are zenity or kdialog dialogs when one is installed.

#[cfg(windows)]
pub(crate) use imp::*;

#[cfg(not(any(windows, target_os = "linux")))]
mod stub {
    /// Whether standard error goes somewhere (always true outside Windows).
    pub(crate) fn has_stderr() -> bool {
        true
    }

    /// No-op outside Windows (the terminal's handles are inherited).
    pub(crate) fn attach_parent_console() -> bool {
        true
    }

    /// No-op outside Windows.
    pub(crate) fn redirect_output(_file: std::fs::File) {}

    /// No-op outside Windows (errors go to standard error).
    pub(crate) fn message_box(_title: &str, _text: &str, _error: bool) {}
}

#[cfg(not(any(windows, target_os = "linux")))]
pub(crate) use stub::*;

#[cfg(target_os = "linux")]
#[allow(unsafe_code)]
mod linux {
    use std::fs::File;
    use std::os::fd::IntoRawFd;
    use std::process::{Command, Stdio};

    /// Whether `fd` is open and not a socket. A socket is what desktop
    /// launchers connect it to (the session journal), where few users look;
    /// `/dev/null` counts as open, as `NUL` does on Windows.
    fn usable(fd: libc::c_int) -> bool {
        // SAFETY: an all-zero `stat` is a valid value to be overwritten.
        let mut st: libc::stat = unsafe { std::mem::zeroed() };
        // SAFETY: fstat writes into `st`; any descriptor number is allowed.
        if unsafe { libc::fstat(fd, &mut st) } != 0 {
            return false;
        }
        st.st_mode & libc::S_IFMT != libc::S_IFSOCK
    }

    /// Whether standard error goes to a terminal, file or pipe.
    pub(crate) fn has_stderr() -> bool {
        usable(libc::STDERR_FILENO)
    }

    /// The terminal's handles are inherited; returns whether standard
    /// error is usable.
    pub(crate) fn attach_parent_console() -> bool {
        has_stderr()
    }

    /// Sends standard output and error (when they are not usable) to
    /// `file`, for the rest of the process. Child processes inherit it.
    pub(crate) fn redirect_output(file: File) {
        let fd = file.into_raw_fd();
        for which in [libc::STDOUT_FILENO, libc::STDERR_FILENO] {
            if !usable(which) {
                // SAFETY: `fd` stays open (leaked above) for the rest of the
                // process; dup2 replaces the standard descriptor atomically.
                unsafe { libc::dup2(fd, which) };
            }
        }
    }

    /// Shows a modal dialog through zenity or kdialog when one is installed
    /// and a display is available (blocks until dismissed); otherwise
    /// nothing (the text is in the log already).
    pub(crate) fn message_box(title: &str, text: &str, error: bool) {
        let display = ["WAYLAND_DISPLAY", "DISPLAY"]
            .iter()
            .any(|v| std::env::var_os(v).is_some_and(|d| !d.is_empty()));
        if !display {
            return;
        }
        let zenity = Command::new("zenity")
            .arg(if error { "--error" } else { "--info" })
            .args(["--no-markup", "--title", title, "--text", text])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
        if zenity.is_ok() {
            return;
        }
        let _ = Command::new("kdialog")
            .args(["--title", title])
            .arg(if error { "--error" } else { "--msgbox" })
            .arg(text)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
}

#[cfg(target_os = "linux")]
pub(crate) use linux::*;
#[cfg(windows)]
#[allow(unsafe_code)]
mod imp {
    use std::fs::File;
    use std::os::windows::io::IntoRawHandle;
    use std::ptr;

    use windows_sys::Win32::Foundation::{
        GENERIC_READ, GENERIC_WRITE, HANDLE, INVALID_HANDLE_VALUE,
    };
    use windows_sys::Win32::Storage::FileSystem::{
        CreateFileW, FILE_SHARE_READ, FILE_SHARE_WRITE, FILE_TYPE_CHAR, FILE_TYPE_UNKNOWN,
        GetFileType, OPEN_EXISTING,
    };
    use windows_sys::Win32::System::Console::{
        ATTACH_PARENT_PROCESS, AttachConsole, GetStdHandle, STD_ERROR_HANDLE, STD_HANDLE,
        STD_INPUT_HANDLE, STD_OUTPUT_HANDLE, SetStdHandle,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        MB_ICONERROR, MB_ICONINFORMATION, MB_OK, MB_SETFOREGROUND, MessageBoxW,
    };

    /// The kind of a standard handle: `None` if it is missing or invalid.
    fn handle_type(which: STD_HANDLE) -> Option<u32> {
        // SAFETY: GetStdHandle has no preconditions.
        let h = unsafe { GetStdHandle(which) };
        if h.is_null() || h == INVALID_HANDLE_VALUE {
            return None;
        }
        // SAFETY: GetFileType accepts any handle value and reports
        // FILE_TYPE_UNKNOWN for invalid ones.
        let kind = unsafe { GetFileType(h) };
        (kind != FILE_TYPE_UNKNOWN).then_some(kind)
    }

    /// Whether standard error goes to a file, pipe or console.
    pub(crate) fn has_stderr() -> bool {
        handle_type(STD_ERROR_HANDLE).is_some()
    }

    /// Makes standard output and error visible in the terminal that started
    /// us: redirected handles (files, pipes) are kept; missing or console
    /// handles are replaced by the parent's console (`AttachConsole`).
    /// Returns whether standard error is usable afterwards.
    pub(crate) fn attach_parent_console() -> bool {
        let needs = |which| handle_type(which).is_none_or(|t| t == FILE_TYPE_CHAR);
        if !needs(STD_OUTPUT_HANDLE) && !needs(STD_ERROR_HANDLE) {
            return true;
        }
        // SAFETY: no preconditions; fails if the parent has no console.
        if unsafe { AttachConsole(ATTACH_PARENT_PROCESS) } == 0 {
            return has_stderr();
        }
        for (which, name) in [
            (STD_OUTPUT_HANDLE, "CONOUT$"),
            (STD_ERROR_HANDLE, "CONOUT$"),
            (STD_INPUT_HANDLE, "CONIN$"),
        ] {
            if !needs(which) {
                continue;
            }
            let wide: Vec<u16> = name.encode_utf16().chain([0]).collect();
            // SAFETY: `wide` is NUL-terminated; the other arguments are
            // plain flags and null optional pointers.
            let h = unsafe {
                CreateFileW(
                    wide.as_ptr(),
                    GENERIC_READ | GENERIC_WRITE,
                    FILE_SHARE_READ | FILE_SHARE_WRITE,
                    ptr::null(),
                    OPEN_EXISTING,
                    0,
                    ptr::null_mut(),
                )
            };
            if h != INVALID_HANDLE_VALUE {
                // SAFETY: `h` is a valid handle owned by this process for
                // the rest of its life (standard handles are never closed).
                unsafe { SetStdHandle(which, h) };
            }
        }
        has_stderr()
    }

    /// Sends standard output and error (when they are missing) to `file`,
    /// for the rest of the process. Child processes inherit it.
    pub(crate) fn redirect_output(file: File) {
        let h = file.into_raw_handle() as HANDLE;
        for which in [STD_OUTPUT_HANDLE, STD_ERROR_HANDLE] {
            if handle_type(which).is_none() {
                // SAFETY: `h` stays open (leaked above) for the rest of the
                // process.
                unsafe { SetStdHandle(which, h) };
            }
        }
    }

    /// Shows a modal message box (blocks until dismissed).
    pub(crate) fn message_box(title: &str, text: &str, error: bool) {
        let wide = |s: &str| -> Vec<u16> { s.encode_utf16().chain([0]).collect() };
        let (title, text) = (wide(title), wide(text));
        let icon = if error {
            MB_ICONERROR
        } else {
            MB_ICONINFORMATION
        };
        // SAFETY: both strings are NUL-terminated and outlive the call; a
        // null owner window is allowed.
        unsafe {
            MessageBoxW(
                ptr::null_mut(),
                text.as_ptr(),
                title.as_ptr(),
                MB_OK | icon | MB_SETFOREGROUND,
            )
        };
    }
}
