//! Native crashes of the browser process: on Windows an access violation
//! or other structured exception that nothing handles (on Linux a SIGSEGV,
//! SIGBUS, SIGILL, SIGFPE or SIGABRT) — typically inside a GPU
//! driver — ends the process without a Rust panic, so nothing would reach
//! the log. The last-chance filter writes the exception code, the faulting
//! address and the module that holds it to standard error (the log file
//! when there is no terminal); on Windows it then shows a message box when
//! no terminal shows the output. The process then ends as before (Linux:
//! the previous handler runs, e.g. Rust's stack overflow report, or the
//! default action with its core dump).
//!
//! The handler runs in a crashed process: it does not allocate (the heap may
//! be corrupt) and formats into a fixed buffer.

#[cfg(windows)]
pub(crate) use imp::install;

#[cfg(target_os = "linux")]
pub(crate) use linux::install;

#[cfg(not(any(windows, target_os = "linux")))]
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

#[cfg(target_os = "linux")]
#[allow(unsafe_code)]
mod linux {
    use std::fmt::Write as _;
    use std::sync::OnceLock;
    use std::sync::atomic::{AtomicBool, Ordering};

    /// The signals of a native crash.
    const SIGNALS: [libc::c_int; 5] = [
        libc::SIGSEGV,
        libc::SIGBUS,
        libc::SIGILL,
        libc::SIGFPE,
        libc::SIGABRT,
    ];

    static ENTERED: AtomicBool = AtomicBool::new(false);

    /// A saved `sigaction` (plain data, written once before our handler is
    /// installed and only read afterwards).
    #[derive(Clone, Copy)]
    struct Saved(libc::sigaction);
    // SAFETY: plain data (a function address, flags and a signal mask).
    unsafe impl Send for Saved {}
    // SAFETY: as above; never mutated after it is set.
    unsafe impl Sync for Saved {}

    /// The actions that were installed before ours (Rust's stack overflow
    /// handler for SIGSEGV and SIGBUS), restored when we are done.
    static PREVIOUS: OnceLock<[Option<Saved>; 5]> = OnceLock::new();

    /// Installs the handler. On Linux a crash never shows a dialog (starting
    /// a helper from a crashed process is not safe); the line goes to
    /// standard error, which is the log file when there is no terminal.
    pub(crate) fn install(_silent: bool) {
        let mut previous = [None; 5];
        for (slot, &sig) in previous.iter_mut().zip(&SIGNALS) {
            // SAFETY: an all-zero sigaction is valid (default action, empty
            // mask); the current action is only read.
            let mut old: libc::sigaction = unsafe { std::mem::zeroed() };
            // SAFETY: a null new action queries the current one.
            if unsafe { libc::sigaction(sig, std::ptr::null(), &mut old) } == 0 {
                *slot = Some(Saved(old));
            }
        }
        if PREVIOUS.set(previous).is_err() {
            return;
        }
        for &sig in &SIGNALS {
            // SAFETY: as above.
            let mut action: libc::sigaction = unsafe { std::mem::zeroed() };
            action.sa_sigaction = handler as *const () as usize;
            // On the alternate stack Rust sets up for its threads, so a
            // stack overflow is reported too.
            action.sa_flags = libc::SA_SIGINFO | libc::SA_ONSTACK;
            // SAFETY: a valid handler function for the whole process.
            unsafe { libc::sigaction(sig, &action, std::ptr::null_mut()) };
        }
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

    fn describe(sig: libc::c_int) -> &'static str {
        match sig {
            libc::SIGSEGV => "SIGSEGV (invalid memory access)",
            libc::SIGBUS => "SIGBUS (bus error)",
            libc::SIGILL => "SIGILL (illegal instruction)",
            libc::SIGFPE => "SIGFPE (arithmetic error)",
            libc::SIGABRT => "SIGABRT (abort)",
            _ => "signal",
        }
    }

    /// The instruction pointer at the fault.
    ///
    /// # Safety
    ///
    /// `context` must be null or the `ucontext_t` the kernel passed to the
    /// handler.
    unsafe fn instruction_pointer(context: *mut libc::c_void) -> usize {
        let uc = context.cast::<libc::ucontext_t>();
        if uc.is_null() {
            return 0;
        }
        #[cfg(target_arch = "x86_64")]
        {
            // SAFETY: a valid ucontext per the caller.
            unsafe { (*uc).uc_mcontext.gregs[libc::REG_RIP as usize] as usize }
        }
        #[cfg(target_arch = "aarch64")]
        {
            // SAFETY: a valid ucontext per the caller.
            unsafe { (*uc).uc_mcontext.pc as usize }
        }
        #[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
        {
            0
        }
    }

    /// Appends ` in <module>+0x<offset>` for the module holding `address`.
    fn module(buf: &mut Buf, address: usize) {
        if address == 0 {
            return;
        }
        // SAFETY: an all-zero Dl_info is valid (null pointers).
        let mut info: libc::Dl_info = unsafe { std::mem::zeroed() };
        // SAFETY: dladdr only reads the loader's tables. It is not formally
        // async-signal-safe (it may take the loader's lock, which a fault
        // while loading a library would hold), a risk crash handlers
        // commonly accept.
        if unsafe { libc::dladdr(address as *const libc::c_void, &mut info) } == 0
            || info.dli_fname.is_null()
        {
            return;
        }
        // SAFETY: a NUL-terminated path from the loader.
        let name = unsafe { std::ffi::CStr::from_ptr(info.dli_fname) };
        let _ = buf.write_str(" in ");
        for chunk in name.to_bytes().utf8_chunks() {
            let _ = buf.write_str(chunk.valid());
            if !chunk.invalid().is_empty() {
                let _ = buf.write_char('?');
            }
        }
        let _ = write!(
            buf,
            "+0x{:X}",
            address.wrapping_sub(info.dli_fbase as usize)
        );
    }

    extern "C" fn handler(
        sig: libc::c_int,
        info: *mut libc::siginfo_t,
        context: *mut libc::c_void,
    ) {
        if !ENTERED.swap(true, Ordering::AcqRel) {
            let mut buf = Buf {
                bytes: [0; 1024],
                len: 0,
            };
            // SAFETY: the kernel passes a valid ucontext to SA_SIGINFO
            // handlers.
            let ip = unsafe { instruction_pointer(context) };
            let _ = write!(
                buf,
                "rustomium: native crash: {} at 0x{ip:X}",
                describe(sig)
            );
            module(&mut buf, ip);
            if matches!(sig, libc::SIGSEGV | libc::SIGBUS) && !info.is_null() {
                // SAFETY: a valid siginfo for a fault signal.
                let addr = unsafe { (*info).si_addr() } as usize;
                let _ = write!(buf, " (accessing 0x{addr:X})");
            }
            // SAFETY: gettid has no preconditions.
            let tid = unsafe { libc::syscall(libc::SYS_gettid) };
            let _ = writeln!(buf, ", thread {tid}");
            // SAFETY: write(2) is async-signal-safe; the buffer is valid
            // for `len` bytes.
            unsafe { libc::write(libc::STDERR_FILENO, buf.bytes.as_ptr().cast(), buf.len) };
        }
        // Hand the signal on: restore the previous action (Rust's stack
        // overflow report, or the default: terminate with a core dump) and
        // return, so the faulting instruction runs again and faults again.
        let index = SIGNALS.iter().position(|&s| s == sig);
        let previous = PREVIOUS
            .get()
            .and_then(|p| index.and_then(|i| p[i]))
            .map(|s| s.0);
        // SAFETY: restores a valid previously installed action, or the
        // default one.
        unsafe {
            match previous {
                Some(old) => libc::sigaction(sig, &old, std::ptr::null_mut()),
                None => {
                    let mut dfl: libc::sigaction = std::mem::zeroed();
                    dfl.sa_sigaction = libc::SIG_DFL;
                    libc::sigaction(sig, &dfl, std::ptr::null_mut())
                }
            };
            // Sent by abort/kill/raise rather than by a fault: it would not
            // recur, so raise it again.
            if sig == libc::SIGABRT || (!info.is_null() && (*info).si_code <= 0) {
                libc::raise(sig);
            }
        }
    }
}
