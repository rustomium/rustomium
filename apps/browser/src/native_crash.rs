//! Native crashes of the browser process (Windows): an access violation or
//! other structured exception that nothing handles — typically inside a GPU
//! driver — ends the process without a Rust panic, so nothing would reach
//! the log. The last-chance filter writes the exception code, the faulting
//! address and the module that holds it to standard error (the log file
//! when there is no terminal), then shows a message box when no terminal
//! shows the output, and lets Windows end the process as before.
//!
//! The filter runs in a crashed process: it does not allocate (the heap may
//! be corrupt) and formats into a fixed buffer.

#[cfg(windows)]
pub(crate) use imp::install;

#[cfg(not(windows))]
pub(crate) fn install(_silent: bool) {}

/// Test hook (`RUSTOMIUM_TEST_CRASH=native`): an access violation.
#[allow(unsafe_code)]
pub(crate) fn fault() {
    // SAFETY: deliberately not: writing through a null pointer crashes the
    // process, which is what the test hook is for.
    unsafe { std::ptr::write_volatile(std::ptr::without_provenance_mut::<u32>(16), 1) };
}

#[cfg(windows)]
#[allow(unsafe_code)]
mod imp {
    use std::fmt::Write as _;
    use std::ptr;
    use std::sync::atomic::{AtomicBool, Ordering};

    use windows_sys::Win32::Foundation::{HMODULE, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::Storage::FileSystem::WriteFile;
    use windows_sys::Win32::System::Console::{GetStdHandle, STD_ERROR_HANDLE};
    use windows_sys::Win32::System::Diagnostics::Debug::{
        EXCEPTION_POINTERS, SetUnhandledExceptionFilter,
    };
    use windows_sys::Win32::System::LibraryLoader::{
        GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS, GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT,
        GetModuleFileNameW, GetModuleHandleExW,
    };
    use windows_sys::Win32::System::Threading::GetCurrentThreadId;
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        MB_ICONERROR, MB_OK, MB_SETFOREGROUND, MessageBoxW,
    };

    /// `EXCEPTION_CONTINUE_SEARCH`: let Windows end the process.
    const CONTINUE_SEARCH: i32 = 0;

    static SILENT: AtomicBool = AtomicBool::new(false);
    static ENTERED: AtomicBool = AtomicBool::new(false);

    /// Installs the filter. `silent`: no terminal shows standard error, so
    /// a message box reports the crash too.
    pub(crate) fn install(silent: bool) {
        SILENT.store(silent, Ordering::Relaxed);
        // SAFETY: the filter is a plain function valid for the whole process.
        unsafe { SetUnhandledExceptionFilter(Some(filter)) };
    }

    /// A fixed-size, non-allocating formatting buffer (truncates).
    struct Buf {
        bytes: [u8; 1024],
        len: usize,
    }

    impl std::fmt::Write for Buf {
        fn write_str(&mut self, s: &str) -> std::fmt::Result {
            let room = self.bytes.len() - self.len;
            let n = s.len().min(room);
            self.bytes[self.len..self.len + n].copy_from_slice(&s.as_bytes()[..n]);
            self.len += n;
            Ok(())
        }
    }

    fn describe(code: u32) -> &'static str {
        match code {
            0xC000_0005 => "access violation",
            0xC000_001D => "illegal instruction",
            0xC000_0094 => "integer division by zero",
            0xC000_00FD => "stack overflow",
            0xC000_0409 => "stack buffer overrun / fail-fast",
            0xC000_0374 => "heap corruption",
            0x8000_0003 => "breakpoint",
            _ => "exception",
        }
    }

    unsafe extern "system" fn filter(info: *const EXCEPTION_POINTERS) -> i32 {
        // A second fault inside the filter: give up at once.
        if ENTERED.swap(true, Ordering::AcqRel) {
            return CONTINUE_SEARCH;
        }
        let mut buf = Buf {
            bytes: [0; 1024],
            len: 0,
        };
        // SAFETY: Windows passes valid exception pointers to the filter.
        let record = unsafe { info.as_ref().and_then(|i| i.ExceptionRecord.as_ref()) };
        let (code, address, params) = match record {
            Some(r) => (
                r.ExceptionCode as u32,
                r.ExceptionAddress as usize,
                &r.ExceptionInformation[..(r.NumberParameters as usize).min(2)],
            ),
            None => (0, 0, &[][..]),
        };
        let _ = write!(
            buf,
            "rustomium: native crash: {} (0x{code:08X}) at 0x{address:X}",
            describe(code)
        );
        // The module holding the faulting address, e.g. a GPU driver DLL.
        let mut module: HMODULE = ptr::null_mut();
        // SAFETY: with FROM_ADDRESS the "name" is any address; the module's
        // reference count is not changed.
        let found = unsafe {
            GetModuleHandleExW(
                GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS
                    | GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT,
                address as *const u16,
                &mut module,
            )
        } != 0;
        if found {
            let mut name = [0u16; 260];
            // SAFETY: the buffer length is passed.
            let n = unsafe { GetModuleFileNameW(module, name.as_mut_ptr(), name.len() as u32) };
            let _ = buf.write_str(" in ");
            for c in char::decode_utf16(name[..n as usize].iter().copied()) {
                let _ = buf.write_char(c.unwrap_or('?'));
            }
            let _ = write!(buf, "+0x{:X}", address.wrapping_sub(module as usize));
        }
        if code == 0xC000_0005 && params.len() == 2 {
            let op = match params[0] {
                0 => "reading",
                1 => "writing",
                8 => "executing",
                _ => "accessing",
            };
            let _ = write!(buf, " ({op} 0x{:X})", params[1]);
        }
        // SAFETY: GetCurrentThreadId has no preconditions.
        let _ = write!(buf, ", thread {}\r\n", unsafe { GetCurrentThreadId() });
        // SAFETY: the handle is checked; the buffer is valid for `len` bytes.
        unsafe {
            let h = GetStdHandle(STD_ERROR_HANDLE);
            if !h.is_null() && h != INVALID_HANDLE_VALUE {
                let mut written = 0u32;
                WriteFile(
                    h,
                    buf.bytes.as_ptr(),
                    buf.len as u32,
                    &mut written,
                    ptr::null_mut(),
                );
            }
        }
        if SILENT.load(Ordering::Relaxed) {
            let mut text = [0u16; 1200];
            let mut n = 0;
            let line = std::str::from_utf8(&buf.bytes[..buf.len]).unwrap_or("");
            let line = line.strip_prefix("rustomium: ").unwrap_or(line).trim_end();
            let intro = "rustOmium crashed.\n\n";
            let outro = "\n\nThe log in %LOCALAPPDATA%\\rustOmium\\logs has this line. \
                         If the module is a graphics driver, start with --disable-gpu.";
            for u in intro
                .encode_utf16()
                .chain(line.encode_utf16())
                .chain(outro.encode_utf16())
            {
                if n + 1 >= text.len() {
                    break;
                }
                text[n] = u;
                n += 1;
            }
            text[n] = 0;
            let mut title = [0u16; 10];
            for (t, u) in title.iter_mut().zip("rustOmium".encode_utf16()) {
                *t = u;
            }
            // SAFETY: both strings are NUL-terminated stack buffers.
            unsafe {
                MessageBoxW(
                    ptr::null_mut(),
                    text.as_ptr(),
                    title.as_ptr(),
                    MB_OK | MB_ICONERROR | MB_SETFOREGROUND,
                );
            }
        }
        CONTINUE_SEARCH
    }
}
