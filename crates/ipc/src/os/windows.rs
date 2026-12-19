//! Windows implementation: anonymous pipes, pagefile-backed file mappings,
//! `DuplicateHandle` into child processes and `CreateProcess[AsUser]W` with
//! an explicit inherited-handle list.
//!
//! This is one of the few modules allowed to use `unsafe`: every block calls
//! a documented Win32 API with arguments whose validity is stated in its
//! `// SAFETY:` comment. Handles are owned by [`OwnedHandle`] as soon as an
//! API returns them, so they are closed exactly once.

use std::ffi::OsString;
use std::fs::File;
use std::io;
use std::os::windows::ffi::OsStrExt;
use std::os::windows::io::{
    AsHandle, AsRawHandle, BorrowedHandle, FromRawHandle, OwnedHandle, RawHandle,
};
use std::path::Path;
use std::ptr;
use std::sync::Arc;
use std::time::Duration;

use windows_sys::Win32::Foundation::{
    DUPLICATE_SAME_ACCESS, DuplicateHandle, HANDLE, INVALID_HANDLE_VALUE, WAIT_OBJECT_0,
    WAIT_TIMEOUT,
};
use windows_sys::Win32::System::Console::{GetStdHandle, STD_ERROR_HANDLE};
use windows_sys::Win32::System::Memory::{
    CreateFileMappingW, FILE_MAP_ALL_ACCESS, FILE_MAP_READ, MEMORY_MAPPED_VIEW_ADDRESS,
    MapViewOfFile, PAGE_READONLY, PAGE_READWRITE, SECTION_MAP_READ, SECTION_QUERY, UnmapViewOfFile,
};
use windows_sys::Win32::System::Pipes::CreatePipe;
use windows_sys::Win32::System::Threading::{
    CREATE_NO_WINDOW, CREATE_SUSPENDED, CREATE_UNICODE_ENVIRONMENT, CreateProcessAsUserW,
    CreateProcessW, DeleteProcThreadAttributeList, EXTENDED_STARTUPINFO_PRESENT, GetCurrentProcess,
    GetExitCodeProcess, GetProcessId, INFINITE, InitializeProcThreadAttributeList,
    LPPROC_THREAD_ATTRIBUTE_LIST, PROC_THREAD_ATTRIBUTE_HANDLE_LIST, PROCESS_INFORMATION,
    ResumeThread, STARTF_USESTDHANDLES, STARTUPINFOEXW, STARTUPINFOW, TerminateProcess,
    WaitForSingleObject,
};

use super::CHANNEL_ENV;

/// Pipe buffer size: large enough that frames move in few round trips.
const PIPE_BUFFER: u32 = 1024 * 1024;

fn last_error() -> io::Error {
    io::Error::last_os_error()
}

fn check(ok: i32) -> io::Result<()> {
    if ok != 0 { Ok(()) } else { Err(last_error()) }
}

/// Wraps a handle returned by a successful Win32 call.
///
/// # Safety
/// `h` must be a valid, open handle that nothing else owns.
unsafe fn own(h: HANDLE) -> OwnedHandle {
    // SAFETY: guaranteed by the caller.
    unsafe { OwnedHandle::from_raw_handle(h as RawHandle) }
}

/// One end of a link: a read pipe and a write pipe.
#[derive(Debug)]
pub(crate) struct RawLink {
    read: OwnedHandle,
    write: OwnedHandle,
}

fn pipe() -> io::Result<(OwnedHandle, OwnedHandle)> {
    let mut r: HANDLE = ptr::null_mut();
    let mut w: HANDLE = ptr::null_mut();
    // SAFETY: both out-pointers are valid; null security attributes create
    // non-inheritable handles.
    check(unsafe { CreatePipe(&mut r, &mut w, ptr::null(), PIPE_BUFFER) })?;
    // SAFETY: CreatePipe succeeded, so both handles are fresh and owned by us.
    Ok(unsafe { (own(r), own(w)) })
}

pub(crate) fn raw_link_pair() -> io::Result<(RawLink, RawLink)> {
    let (a_read, b_write) = pipe()?;
    let (b_read, a_write) = pipe()?;
    Ok((
        RawLink {
            read: a_read,
            write: a_write,
        },
        RawLink {
            read: b_read,
            write: b_write,
        },
    ))
}

impl RawLink {
    pub(crate) fn split(self) -> io::Result<(File, File)> {
        Ok((File::from(self.read), File::from(self.write)))
    }
}

/// Duplicates `h` into `process` (or this process when `None`), returning
/// the new handle's value there.
fn duplicate(
    h: BorrowedHandle<'_>,
    process: Option<&OwnedHandle>,
    inherit: bool,
) -> io::Result<u64> {
    duplicate_with(h, process, inherit, None)
}

/// [`duplicate`] with the same access (`None`) or only `access`.
fn duplicate_with(
    h: BorrowedHandle<'_>,
    process: Option<&OwnedHandle>,
    inherit: bool,
    access: Option<u32>,
) -> io::Result<u64> {
    let mut out: HANDLE = ptr::null_mut();
    // SAFETY: GetCurrentProcess returns a pseudo-handle that needs no closing.
    let current = unsafe { GetCurrentProcess() };
    let target = process.map_or(current, |p| p.as_raw_handle() as HANDLE);
    // SAFETY: `h` is a valid handle of this process (borrowed for the call),
    // `target` is this process or a process handle we own with
    // PROCESS_DUP_HANDLE access (we created it), `out` is a valid pointer.
    check(unsafe {
        DuplicateHandle(
            current,
            h.as_raw_handle() as HANDLE,
            target,
            &mut out,
            access.unwrap_or(0),
            i32::from(inherit),
            if access.is_some() {
                0
            } else {
                DUPLICATE_SAME_ACCESS
            },
        )
    })?;
    Ok(out as u64)
}

/// Keeps the token of the first AppContainer child started by this process
/// for the rest of its life. Windows deletes a container's object
/// directory once no token of the container is left, and until that
/// deletion completes, starting a process into the container fails with
/// "file not found": a browser whose renderers all exited (a navigation
/// swapping the last one) would race its next launch against the
/// deletion. The token only refers to the container; nothing runs with it
/// and it is never used for access checks or impersonation.
fn keep_appcontainer_alive(process: &OwnedHandle) {
    use std::sync::OnceLock;
    use windows_sys::Win32::Security::TOKEN_QUERY;
    use windows_sys::Win32::System::Threading::OpenProcessToken;
    static TOKEN: OnceLock<Option<OwnedHandle>> = OnceLock::new();
    TOKEN.get_or_init(|| {
        let mut token: HANDLE = ptr::null_mut();
        // SAFETY: `process` is a valid process handle we created (full
        // access); `token` is a valid out-pointer.
        let ok =
            unsafe { OpenProcessToken(process.as_raw_handle() as HANDLE, TOKEN_QUERY, &mut token) };
        // SAFETY: OpenProcessToken succeeded, so the handle is fresh and ours.
        (ok != 0).then(|| unsafe { own(token) })
    });
}

/// The target of handle transfers: a child process.
#[derive(Debug)]
pub(crate) struct Target {
    process: Arc<OwnedHandle>,
}

pub(crate) fn transfer_link(target: &Target, link: RawLink) -> io::Result<(u64, u64)> {
    let r = duplicate(link.read.as_handle(), Some(&target.process), false)?;
    let w = duplicate(link.write.as_handle(), Some(&target.process), false)?;
    // Our copies close when `link` drops here.
    Ok((r, w))
}

pub(crate) fn transfer_mapping(target: &Target, mapping: &Mapping) -> io::Result<u64> {
    duplicate(mapping.handle.as_handle(), Some(&target.process), false)
}

/// Gives the child a handle to `section` that can only map it for reading.
pub(crate) fn transfer_file(target: &Target, section: &FileSection) -> io::Result<u64> {
    duplicate_with(
        section.handle.as_handle(),
        Some(&target.process),
        false,
        Some(SECTION_QUERY | SECTION_MAP_READ),
    )
}

/// Gives the child a duplicate of an open file's handle, with the same
/// access (read and write for an origin private file a dedicated worker
/// accesses synchronously).
pub(crate) fn transfer_open_file(target: &Target, file: &File) -> io::Result<u64> {
    duplicate(file.as_handle(), Some(&target.process), false)
}

/// Takes the file handle the parent duplicated for one token.
pub(crate) fn claim_open_file(value: u64) -> io::Result<File> {
    // SAFETY: tokens are only produced by `transfer_open_file` in the
    // parent and claimed once (see `super::claim_once`).
    let handle = unsafe { claim_handle(value)? };
    Ok(File::from(handle))
}

/// Sets the started event the parent passed in `super::STARTED_ENV`, if
/// any (once: the handle is closed).
pub(crate) fn signal_started() {
    use std::sync::Once;
    use windows_sys::Win32::System::Threading::SetEvent;
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        let Some(v) = std::env::var_os(super::STARTED_ENV) else {
            return;
        };
        let Some(h) = v.to_str().and_then(|v| v.parse::<usize>().ok()) else {
            return;
        };
        // SAFETY: the parent duplicated an event handle with this value
        // into this process for this purpose; nothing else owns it, and it
        // is taken once (`ONCE`).
        let event = unsafe { own(h as HANDLE) };
        // SAFETY: a valid event handle.
        unsafe { SetEvent(event.as_raw_handle() as HANDLE) };
    });
}

/// Takes ownership of a handle value that the parent process duplicated
/// into this process for one transfer token.
///
/// # Safety
/// `value` must be a handle the parent duplicated into this process for
/// this purpose, not owned by anything else here (the caller checks that a
/// token is claimed at most once).
pub(crate) unsafe fn claim_handle(value: u64) -> io::Result<OwnedHandle> {
    if value == 0 || value as HANDLE == INVALID_HANDLE_VALUE {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "invalid handle value",
        ));
    }
    // SAFETY: guaranteed by the caller.
    Ok(unsafe { own(value as HANDLE) })
}

pub(crate) fn claim_link(a: u64, b: u64) -> io::Result<RawLink> {
    // SAFETY: tokens are only produced by `transfer_link` in the parent and
    // claimed once (see `super::claim_once`).
    let read = unsafe { claim_handle(a)? };
    // SAFETY: as above.
    let write = unsafe { claim_handle(b)? };
    Ok(RawLink { read, write })
}

/// A mapped, pagefile-backed shared memory section.
#[derive(Debug)]
pub(crate) struct Mapping {
    handle: OwnedHandle,
    ptr: *mut u8,
    len: usize,
}

// SAFETY: the view is plain memory owned by this struct; it is only accessed
// through raw-pointer copies (never references), so sharing it between
// threads is no different from sharing a `*mut u8` behind a lock-free copy API.
unsafe impl Send for Mapping {}
// SAFETY: see `Send`; all access goes through `ptr::copy_nonoverlapping`.
unsafe impl Sync for Mapping {}

impl Mapping {
    pub(crate) fn create(len: usize) -> io::Result<Mapping> {
        if len == 0 {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "empty mapping"));
        }
        let size = len as u64;
        // SAFETY: INVALID_HANDLE_VALUE requests a pagefile-backed section; a
        // null name creates an unnamed one; null security attributes make the
        // handle non-inheritable.
        let h = unsafe {
            CreateFileMappingW(
                INVALID_HANDLE_VALUE,
                ptr::null(),
                PAGE_READWRITE,
                (size >> 32) as u32,
                size as u32,
                ptr::null(),
            )
        };
        if h.is_null() {
            return Err(last_error());
        }
        // SAFETY: CreateFileMappingW succeeded.
        let handle = unsafe { own(h) };
        Self::map(handle, len)
    }

    fn map(handle: OwnedHandle, len: usize) -> io::Result<Mapping> {
        // SAFETY: `handle` is a file-mapping handle with read/write access;
        // mapping `len` bytes from offset 0 fails cleanly if the section is
        // smaller.
        let view = unsafe {
            MapViewOfFile(
                handle.as_raw_handle() as HANDLE,
                FILE_MAP_ALL_ACCESS,
                0,
                0,
                len,
            )
        };
        if view.Value.is_null() {
            return Err(last_error());
        }
        Ok(Mapping {
            handle,
            ptr: view.Value.cast(),
            len,
        })
    }

    pub(crate) fn claim(value: u64, len: u64) -> io::Result<Mapping> {
        let len = usize::try_from(len)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "mapping too large"))?;
        // SAFETY: tokens are only produced by `transfer_mapping` in the parent
        // and claimed once (see `super::claim_once`).
        let handle = unsafe { claim_handle(value)? };
        Self::map(handle, len)
    }

    pub(crate) fn len(&self) -> usize {
        self.len
    }

    pub(crate) fn ptr(&self) -> *mut u8 {
        self.ptr
    }

    pub(crate) fn duplicate_local(&self) -> io::Result<Mapping> {
        let value = duplicate(self.handle.as_handle(), None, false)?;
        // SAFETY: `duplicate` just created this handle in our process.
        let handle = unsafe { own(value as HANDLE) };
        Self::map(handle, self.len)
    }
}

impl Drop for Mapping {
    fn drop(&mut self) {
        // SAFETY: `ptr` is the base address returned by MapViewOfFile and is
        // unmapped exactly once.
        unsafe {
            UnmapViewOfFile(MEMORY_MAPPED_VIEW_ADDRESS {
                Value: self.ptr.cast(),
            });
        }
    }
}

/// A read-only section backed by a file (a font file the browser shares
/// with renderers): views of it share the file's pages with the system
/// cache, and the file cannot be truncated while a view exists.
#[derive(Debug)]
pub(crate) struct FileSection {
    handle: OwnedHandle,
    len: usize,
}

impl FileSection {
    pub(crate) fn open(path: &Path) -> io::Result<FileSection> {
        let file = File::open(path)?;
        let len = usize::try_from(file.metadata()?.len())
            .ok()
            .filter(|&l| l > 0 && l <= isize::MAX as usize)
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "bad file size"))?;
        // SAFETY: `file` is an open file handle with read access; a null
        // name creates an unnamed section; size 0 means the file's size;
        // null security attributes make the handle non-inheritable.
        let h = unsafe {
            CreateFileMappingW(
                file.as_raw_handle() as HANDLE,
                ptr::null(),
                PAGE_READONLY,
                0,
                0,
                ptr::null(),
            )
        };
        if h.is_null() {
            return Err(last_error());
        }
        // The section keeps the file open on its own; `file` closes here.
        // SAFETY: CreateFileMappingW succeeded, so `h` is a fresh handle.
        let handle = unsafe { own(h) };
        Ok(FileSection { handle, len })
    }

    pub(crate) fn len(&self) -> usize {
        self.len
    }

    /// A view of the section in this process.
    pub(crate) fn view(&self) -> io::Result<ReadOnlyView> {
        ReadOnlyView::map(self.handle.as_handle(), self.len)
    }
}

/// A read-only view of a section. Nothing in any process can write the
/// bytes through the section (it was created `PAGE_READONLY` over a file
/// opened for reading), so handing out references into it is sound.
#[derive(Debug)]
pub(crate) struct ReadOnlyView {
    ptr: *const u8,
    len: usize,
}

// SAFETY: the view is immutable memory owned by this struct.
unsafe impl Send for ReadOnlyView {}
// SAFETY: see `Send`: shared references to immutable bytes.
unsafe impl Sync for ReadOnlyView {}

impl ReadOnlyView {
    fn map(section: BorrowedHandle<'_>, len: usize) -> io::Result<ReadOnlyView> {
        // SAFETY: `section` is a section handle with (at least) map-read
        // access; mapping `len` bytes fails cleanly if the section is
        // smaller.
        let view =
            unsafe { MapViewOfFile(section.as_raw_handle() as HANDLE, FILE_MAP_READ, 0, 0, len) };
        if view.Value.is_null() {
            return Err(last_error());
        }
        Ok(ReadOnlyView {
            ptr: view.Value.cast::<u8>().cast_const(),
            len,
        })
    }

    pub(crate) fn claim(value: u64, len: u64) -> io::Result<ReadOnlyView> {
        let len = usize::try_from(len)
            .ok()
            .filter(|&l| l > 0 && l <= isize::MAX as usize)
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "bad section size"))?;
        // SAFETY: tokens are only produced by `transfer_file` in the parent
        // and claimed once (see `super::claim_once`).
        let handle = unsafe { claim_handle(value)? };
        // The view keeps the section alive; the handle closes here.
        Self::map(handle.as_handle(), len)
    }

    pub(crate) fn bytes(&self) -> &[u8] {
        // SAFETY: `ptr`/`len` describe a mapped view that lives as long as
        // `self` and whose bytes never change (see the type's docs).
        unsafe { std::slice::from_raw_parts(self.ptr, self.len) }
    }
}

impl Drop for ReadOnlyView {
    fn drop(&mut self) {
        // SAFETY: `ptr` is the base address returned by MapViewOfFile and is
        // unmapped exactly once; references into it borrow `self`.
        unsafe {
            UnmapViewOfFile(MEMORY_MAPPED_VIEW_ADDRESS {
                Value: self.ptr.cast_mut().cast(),
            });
        }
    }
}

/// The bootstrap link of a child process, from [`CHANNEL_ENV`] (`w:<read>,<write>`).
pub(crate) fn child_link() -> io::Result<RawLink> {
    let value = std::env::var(CHANNEL_ENV)
        .map_err(|_| io::Error::new(io::ErrorKind::NotFound, "no IPC channel"))?;
    let bad = || io::Error::new(io::ErrorKind::InvalidData, "malformed IPC channel");
    let (r, w) = value
        .strip_prefix("w:")
        .and_then(|v| v.split_once(','))
        .ok_or_else(bad)?;
    let r: u64 = r.parse().map_err(|_| bad())?;
    let w: u64 = w.parse().map_err(|_| bad())?;
    claim_link(r, w)
}

#[link(name = "ntdll", kind = "raw-dylib")]
unsafe extern "system" {
    // `NtQueryInformationProcess` (winternl.h), for `ProcessBasicInformation`.
    fn NtQueryInformationProcess(
        process: HANDLE,
        class: u32,
        info: *mut core::ffi::c_void,
        len: u32,
        returned: *mut u32,
    ) -> i32;
}

/// `PROCESS_BASIC_INFORMATION` (winternl.h).
#[repr(C)]
struct ProcessBasicInformation {
    exit_status: isize,
    peb: *mut core::ffi::c_void,
    affinity: usize,
    base_priority: isize,
    pid: usize,
    parent_pid: usize,
}

/// Offset of `PEB::ProcessParameters` and of
/// `RTL_USER_PROCESS_PARAMETERS::LoaderThreads` (64-bit layouts, stable
/// since Windows 10; the loader reads the latter at start-up, like the
/// `MaxLoaderThreads` image execution option).
#[cfg(target_pointer_width = "64")]
const PEB_PROCESS_PARAMETERS: usize = 0x20;
#[cfg(target_pointer_width = "64")]
const PARAMETERS_LOADER_THREADS: usize = 0x40c;

/// Makes the suspended child load its DLLs on its main thread only (no
/// parallel loader workers).
#[cfg(target_pointer_width = "64")]
fn serial_loader(process: &OwnedHandle) -> io::Result<()> {
    use windows_sys::Win32::System::Diagnostics::Debug::{ReadProcessMemory, WriteProcessMemory};
    let h = process.as_raw_handle() as HANDLE;
    let mut info = ProcessBasicInformation {
        exit_status: 0,
        peb: ptr::null_mut(),
        affinity: 0,
        base_priority: 0,
        pid: 0,
        parent_pid: 0,
    };
    let mut returned = 0u32;
    // SAFETY: valid process handle (full access, we created it); class 0
    // (ProcessBasicInformation) fills a structure of exactly this size.
    let status = unsafe {
        NtQueryInformationProcess(
            h,
            0,
            (&raw mut info).cast(),
            size_of::<ProcessBasicInformation>() as u32,
            &mut returned,
        )
    };
    if status < 0 || info.peb.is_null() {
        return Err(io::Error::other(format!(
            "NtQueryInformationProcess: {status:#x}"
        )));
    }
    let mut params: usize = 0;
    // SAFETY: reads a pointer-sized field of the child's PEB into `params`.
    check(unsafe {
        ReadProcessMemory(
            h,
            info.peb
                .cast::<u8>()
                .wrapping_add(PEB_PROCESS_PARAMETERS)
                .cast(),
            (&raw mut params).cast(),
            size_of::<usize>(),
            ptr::null_mut(),
        )
    })?;
    if params == 0 {
        return Err(io::Error::other("child has no process parameters"));
    }
    let one: u32 = 1;
    // SAFETY: writes a u32 into the child's (suspended, not yet started)
    // process parameters, at the `LoaderThreads` field.
    check(unsafe {
        WriteProcessMemory(
            h,
            (params + PARAMETERS_LOADER_THREADS) as *const core::ffi::c_void,
            (&raw const one).cast(),
            size_of::<u32>(),
            ptr::null_mut(),
        )
    })
}

#[cfg(not(target_pointer_width = "64"))]
fn serial_loader(_process: &OwnedHandle) -> io::Result<()> {
    Ok(())
}

/// Platform options for [`super::Command`].
#[derive(Debug, Default)]
pub(crate) struct PlatformOptions {
    /// Primary token for `CreateProcessAsUserW` (a restricted token).
    pub(crate) token: Option<OwnedHandle>,
    /// Run the child in this AppContainer (SID bytes) with no capabilities.
    pub(crate) appcontainer: Option<Vec<u8>>,
    /// Impersonation token for the main thread until the child calls
    /// `RevertToSelf`.
    pub(crate) thread_token: Option<OwnedHandle>,
    /// Job object the child is assigned to before it runs. Kept open for
    /// the child's lifetime (kill-on-close jobs end the child with it).
    pub(crate) job: Option<OwnedHandle>,
    /// Give the child an event to set once it runs (see
    /// [`Child::wait_started`]).
    pub(crate) started_event: bool,
}

/// A running child process.
#[derive(Debug)]
pub(crate) struct Child {
    process: Arc<OwnedHandle>,
    id: u32,
    _job: Option<OwnedHandle>,
    /// Completion port receiving the job's notifications (see
    /// [`Child::memory_limit_hit`]).
    job_port: Option<OwnedHandle>,
    /// The job reported that the child hit its memory limit.
    memory_limit: std::sync::atomic::AtomicBool,
    /// The event the child sets once it runs (`super::signal_started`).
    started: Option<OwnedHandle>,
}

/// What `Child::wait_started` saw first.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Started {
    /// The child reached its `main` and said so.
    Yes,
    /// The child exited first, with this exit code.
    Exited(u32),
    /// Neither happened in time (or the child was not given the event).
    Unknown,
}

/// `JOB_OBJECT_MSG_PROCESS_MEMORY_LIMIT` and `JOB_OBJECT_MSG_JOB_MEMORY_LIMIT`.
const JOB_MSG_MEMORY_LIMITS: [u32; 2] = [9, 10];

/// A completion port associated with `job`, so that its notifications
/// (such as a process reaching its memory limit) can be read. `None` if
/// it cannot be set up (the notifications are only diagnostics).
fn job_port(job: &OwnedHandle) -> Option<OwnedHandle> {
    use windows_sys::Win32::System::IO::CreateIoCompletionPort;
    use windows_sys::Win32::System::JobObjects::{
        JOBOBJECT_ASSOCIATE_COMPLETION_PORT, JobObjectAssociateCompletionPortInformation,
        SetInformationJobObject,
    };
    // SAFETY: creates a new port not associated with any file.
    let port = unsafe { CreateIoCompletionPort(INVALID_HANDLE_VALUE, ptr::null_mut(), 0, 1) };
    if port.is_null() {
        return None;
    }
    // SAFETY: CreateIoCompletionPort succeeded; the handle is ours.
    let port = unsafe { own(port) };
    let info = JOBOBJECT_ASSOCIATE_COMPLETION_PORT {
        CompletionKey: ptr::null_mut(),
        CompletionPort: port.as_raw_handle() as HANDLE,
    };
    // SAFETY: valid job handle; `info` is fully initialized and sized.
    let ok = unsafe {
        SetInformationJobObject(
            job.as_raw_handle() as HANDLE,
            JobObjectAssociateCompletionPortInformation,
            (&raw const info).cast(),
            std::mem::size_of::<JOBOBJECT_ASSOCIATE_COMPLETION_PORT>() as u32,
        )
    };
    (ok != 0).then_some(port)
}

/// Quotes one argument for `CommandLineToArgvW` / the MSVC runtime.
fn quote_arg(arg: &str, out: &mut String) {
    if !arg.is_empty() && !arg.contains([' ', '\t', '\n', '\u{b}', '"']) {
        out.push_str(arg);
        return;
    }
    out.push('"');
    let mut backslashes = 0;
    for c in arg.chars() {
        match c {
            '\\' => backslashes += 1,
            '"' => {
                out.extend(std::iter::repeat_n('\\', backslashes * 2 + 1));
                out.push('"');
                backslashes = 0;
            }
            c => {
                out.extend(std::iter::repeat_n('\\', backslashes));
                out.push(c);
                backslashes = 0;
            }
        }
    }
    out.extend(std::iter::repeat_n('\\', backslashes * 2));
    out.push('"');
}

fn wide(s: &std::ffi::OsStr) -> Vec<u16> {
    s.encode_wide().chain(std::iter::once(0)).collect()
}

/// The write end of a pipe whose output a background thread reads (it
/// ends when every writer has closed the pipe) and copies to this
/// process's standard error (`forward`) or discards.
fn relay_pipe(forward: bool) -> io::Result<OwnedHandle> {
    let (read, write) = pipe()?;
    std::thread::Builder::new()
        .name("child-stderr".into())
        .spawn(move || {
            let mut r = std::fs::File::from(read);
            if forward {
                // `io::stderr` writes to a console with `WriteConsoleW`.
                let _ = io::copy(&mut r, &mut io::stderr());
            } else {
                let _ = io::copy(&mut r, &mut io::sink());
            }
        })?;
    Ok(write)
}

/// Whether `h` is the `NUL` device: a character device that is not a
/// console (consoles answer `GetConsoleMode`).
fn is_nul_device(h: HANDLE) -> bool {
    use windows_sys::Win32::Storage::FileSystem::{FILE_TYPE_CHAR, GetFileType};
    use windows_sys::Win32::System::Console::GetConsoleMode;
    // SAFETY: GetFileType accepts any handle value (FILE_TYPE_UNKNOWN for
    // invalid ones); GetConsoleMode only writes the mode to a valid local.
    unsafe {
        let mut mode = 0u32;
        GetFileType(h) == FILE_TYPE_CHAR && GetConsoleMode(h, &mut mode) == 0
    }
}

/// Whether `h` is a console handle (`CONOUT$`, or the standard handles of a
/// program started in a console window).
fn is_console(h: HANDLE) -> bool {
    use windows_sys::Win32::System::Console::GetConsoleMode;
    let mut mode = 0u32;
    // SAFETY: GetConsoleMode accepts any handle value (it fails for
    // non-console ones) and only writes the mode to a valid local.
    unsafe { GetConsoleMode(h, &mut mode) != 0 }
}

/// What a child's standard output and error are, given ours.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ChildStderr {
    /// Our handle, inherited as is (a file or pipe).
    Inherit,
    /// A pipe whose output we copy to our standard error: ours is a
    /// console. A console handle must never reach a child: in an
    /// AppContainer child, kernel32's process initialization raises
    /// STATUS_INVALID_HANDLE on it and the child dies before `main` with
    /// STATUS_DLL_INIT_FAILED (0xC0000142), and only when the browser was
    /// started from a classic console window (cmd.exe or PowerShell in
    /// conhost; shells with pipes, such as Git Bash, never pass one).
    Forward,
    /// A pipe whose output is discarded: we have no usable standard error
    /// (missing, or `NUL`, which an AppContainer child cannot write to; a
    /// child without any standard error fails too).
    Discard,
}

/// [`ChildStderr`] for our standard error handle `h`.
pub(crate) fn child_stderr(h: HANDLE) -> ChildStderr {
    if h.is_null() || h == INVALID_HANDLE_VALUE || is_nul_device(h) {
        ChildStderr::Discard
    } else if is_console(h) {
        ChildStderr::Forward
    } else {
        ChildStderr::Inherit
    }
}

/// Spawns `program` suspended with only the listed handles inherited,
/// applies the job, and resumes it.
pub(crate) fn spawn(
    program: &Path,
    args: &[String],
    env: &[(String, String)],
    link: RawLink,
    options: PlatformOptions,
) -> io::Result<(Child, Target)> {
    // Inheritable copies of the child's handles; ours close when this returns.
    let dup_inheritable = |h: BorrowedHandle<'_>| -> io::Result<OwnedHandle> {
        let v = duplicate(h, None, true)?;
        // SAFETY: `duplicate` just created this handle in our process.
        Ok(unsafe { own(v as HANDLE) })
    };
    let read = dup_inheritable(link.read.as_handle())?;
    let write = dup_inheritable(link.write.as_handle())?;
    drop(link);
    // Standard output and error both go to our standard error (stdout of a
    // child must not interfere with anything), if we have one.
    // SAFETY: GetStdHandle has no preconditions; the returned handle is
    // borrowed (not owned) and only duplicated.
    let stderr = unsafe { GetStdHandle(STD_ERROR_HANDLE) };
    let stderr = match child_stderr(stderr) {
        ChildStderr::Inherit => {
            // SAFETY: a valid standard handle stays open for this call.
            dup_inheritable(unsafe { BorrowedHandle::borrow_raw(stderr as RawHandle) }).ok()
        }
        mode => relay_pipe(mode == ChildStderr::Forward)
            .and_then(|w| dup_inheritable(w.as_handle()))
            .ok(),
    };

    let mut inherit: Vec<HANDLE> = vec![
        read.as_raw_handle() as HANDLE,
        write.as_raw_handle() as HANDLE,
    ];
    if let Some(e) = &stderr {
        inherit.push(e.as_raw_handle() as HANDLE);
    }
    // The started event: ours, and the child's inheritable copy.
    let started = if options.started_event {
        use windows_sys::Win32::System::Threading::CreateEventW;
        // SAFETY: null attributes and name: an unnamed, non-inheritable,
        // manual-reset event, initially not set.
        let h = unsafe { CreateEventW(ptr::null(), 1, 0, ptr::null()) };
        if h.is_null() {
            return Err(last_error());
        }
        // SAFETY: CreateEventW succeeded; the handle is ours.
        let ours = unsafe { own(h) };
        let theirs = dup_inheritable(ours.as_handle())?;
        inherit.push(theirs.as_raw_handle() as HANDLE);
        Some((ours, theirs))
    } else {
        None
    };

    let mut cmdline = String::new();
    quote_arg(&program.to_string_lossy(), &mut cmdline);
    for a in args {
        cmdline.push(' ');
        quote_arg(a, &mut cmdline);
    }
    let mut cmdline: Vec<u16> = wide(OsString::from(cmdline).as_os_str());
    let program_w = wide(program.as_os_str());

    // Environment: ours, plus the channel (overriding any inherited value).
    let mut block: Vec<u16> = Vec::new();
    let channel = format!(
        "w:{},{}",
        read.as_raw_handle() as usize,
        write.as_raw_handle() as usize
    );
    let mut vars: Vec<(OsString, OsString)> = std::env::vars_os()
        .filter(|(k, _)| {
            !k.eq_ignore_ascii_case(CHANNEL_ENV)
                && !env.iter().any(|(e, _)| k.eq_ignore_ascii_case(e.as_str()))
        })
        .collect();
    vars.extend(env.iter().map(|(k, v)| (k.into(), v.into())));
    vars.push((CHANNEL_ENV.into(), channel.into()));
    vars.retain(|(k, _)| !k.eq_ignore_ascii_case(super::STARTED_ENV));
    if let Some((_, theirs)) = &started {
        vars.push((
            super::STARTED_ENV.into(),
            (theirs.as_raw_handle() as usize).to_string().into(),
        ));
    }
    for (k, v) in &vars {
        block.extend(k.encode_wide());
        block.push(u16::from(b'='));
        block.extend(v.encode_wide());
        block.push(0);
    }
    block.push(0);

    // The attribute list restricting inheritance to `inherit`.
    let mut size = 0usize;
    let attributes = if options.appcontainer.is_some() { 2 } else { 1 };
    // SAFETY: a null list with a size pointer queries the required size; the
    // documented failure (ERROR_INSUFFICIENT_BUFFER) is expected.
    unsafe { InitializeProcThreadAttributeList(ptr::null_mut(), attributes, 0, &mut size) };
    let mut attr_buf = vec![0usize; size.div_ceil(size_of::<usize>()).max(1)];
    let list: LPPROC_THREAD_ATTRIBUTE_LIST = attr_buf.as_mut_ptr().cast();
    // SAFETY: `list` points to at least `size` writable, pointer-aligned bytes.
    check(unsafe { InitializeProcThreadAttributeList(list, attributes, 0, &mut size) })?;
    struct ListGuard(LPPROC_THREAD_ATTRIBUTE_LIST);
    impl Drop for ListGuard {
        fn drop(&mut self) {
            // SAFETY: the list was initialized and is deleted once.
            unsafe { DeleteProcThreadAttributeList(self.0) };
        }
    }
    let _guard = ListGuard(list);
    // SAFETY: `inherit` outlives the CreateProcess call below (the list
    // stores the pointer, not a copy); the size matches the array.
    check(unsafe {
        windows_sys::Win32::System::Threading::UpdateProcThreadAttribute(
            list,
            0,
            PROC_THREAD_ATTRIBUTE_HANDLE_LIST as usize,
            inherit.as_ptr().cast(),
            inherit.len() * size_of::<HANDLE>(),
            ptr::null_mut(),
            ptr::null(),
        )
    })?;

    // The AppContainer SID and capabilities must outlive CreateProcess too.
    let mut ac_sid = options.appcontainer.clone().unwrap_or_default();
    let capabilities = windows_sys::Win32::Security::SECURITY_CAPABILITIES {
        AppContainerSid: ac_sid.as_mut_ptr().cast(),
        Capabilities: ptr::null_mut(),
        CapabilityCount: 0,
        Reserved: 0,
    };
    if options.appcontainer.is_some() {
        // SAFETY: `capabilities` (and the SID it points to) outlive the
        // CreateProcess call; the size matches the structure.
        check(unsafe {
            windows_sys::Win32::System::Threading::UpdateProcThreadAttribute(
                list,
                0,
                windows_sys::Win32::System::Threading::PROC_THREAD_ATTRIBUTE_SECURITY_CAPABILITIES
                    as usize,
                (&raw const capabilities).cast(),
                size_of::<windows_sys::Win32::Security::SECURITY_CAPABILITIES>(),
                ptr::null_mut(),
                ptr::null(),
            )
        })?;
    }

    let err = stderr
        .as_ref()
        .map_or(ptr::null_mut(), |e| e.as_raw_handle() as HANDLE);
    // SAFETY: zero is a valid bit pattern for these plain C structs.
    let mut si: STARTUPINFOEXW = unsafe { std::mem::zeroed() };
    si.StartupInfo = STARTUPINFOW {
        cb: size_of::<STARTUPINFOEXW>() as u32,
        dwFlags: STARTF_USESTDHANDLES,
        hStdInput: ptr::null_mut(),
        hStdOutput: err,
        hStdError: err,
        // SAFETY: as above.
        ..unsafe { std::mem::zeroed() }
    };
    si.lpAttributeList = list;
    // SAFETY: as above.
    let mut pi: PROCESS_INFORMATION = unsafe { std::mem::zeroed() };
    // CREATE_NO_WINDOW: a console-subsystem child never opens a console
    // window (the browser executable is GUI-subsystem on Windows, so this
    // only matters for other programs); output goes to the handles above.
    let flags = CREATE_SUSPENDED
        | CREATE_UNICODE_ENVIRONMENT
        | EXTENDED_STARTUPINFO_PRESENT
        | CREATE_NO_WINDOW;
    let ok = match &options.token {
        // SAFETY: all string buffers are NUL-terminated and live across the
        // call; `cmdline` is mutable as required; `si` is a fully initialized
        // STARTUPINFOEXW whose attribute list lists only inheritable handles;
        // `token` is a primary token derived from our own (assignable without
        // extra privileges).
        Some(token) => unsafe {
            CreateProcessAsUserW(
                token.as_raw_handle() as HANDLE,
                program_w.as_ptr(),
                cmdline.as_mut_ptr(),
                ptr::null(),
                ptr::null(),
                1,
                flags,
                block.as_ptr().cast(),
                ptr::null(),
                &si.StartupInfo,
                &mut pi,
            )
        },
        // SAFETY: as above, without a token.
        None => unsafe {
            CreateProcessW(
                program_w.as_ptr(),
                cmdline.as_mut_ptr(),
                ptr::null(),
                ptr::null(),
                1,
                flags,
                block.as_ptr().cast(),
                ptr::null(),
                &si.StartupInfo,
                &mut pi,
            )
        },
    };
    check(ok)?;
    // SAFETY: CreateProcess succeeded; both handles are ours.
    let (process, thread) = unsafe { (own(pi.hProcess), own(pi.hThread)) };
    if options.appcontainer.is_some() {
        keep_appcontainer_alive(&process);
    }
    let job_port = options.job.as_ref().and_then(job_port);
    if let Some(job) = &options.job {
        // SAFETY: both handles are valid; the process has not run yet.
        let assigned = unsafe {
            windows_sys::Win32::System::JobObjects::AssignProcessToJobObject(
                job.as_raw_handle() as HANDLE,
                process.as_raw_handle() as HANDLE,
            )
        };
        if assigned == 0 {
            let e = last_error();
            // SAFETY: valid process handle; the suspended child never runs.
            unsafe { TerminateProcess(process.as_raw_handle() as HANDLE, 1) };
            return Err(e);
        }
    }
    if let Some(imp) = &options.thread_token {
        // Only the main thread has the initial token: the loader must not
        // map the imports on worker threads, which run with the primary
        // token (that may not open the DLL files at all).
        if let Err(e) = serial_loader(&process) {
            // SAFETY: valid process handle; the suspended child never runs.
            unsafe { TerminateProcess(process.as_raw_handle() as HANDLE, 1) };
            return Err(e);
        }
        let th = thread.as_raw_handle() as HANDLE;
        // SAFETY: `th` is the suspended main thread (a valid handle with
        // THREAD_SET_THREAD_TOKEN access), `imp` an impersonation token.
        let set = unsafe {
            windows_sys::Win32::System::Threading::SetThreadToken(
                &th,
                imp.as_raw_handle() as HANDLE,
            )
        };
        if set == 0 {
            let e = io::Error::new(
                last_error().kind(),
                format!("SetThreadToken: {}", last_error()),
            );
            // SAFETY: valid process handle; the suspended child never runs.
            unsafe { TerminateProcess(process.as_raw_handle() as HANDLE, 1) };
            return Err(e);
        }
    }
    // SAFETY: valid thread handle of the suspended main thread.
    if unsafe { ResumeThread(thread.as_raw_handle() as HANDLE) } == u32::MAX {
        let e = last_error();
        // SAFETY: valid process handle.
        unsafe { TerminateProcess(process.as_raw_handle() as HANDLE, 1) };
        return Err(e);
    }
    drop(thread);
    // SAFETY: valid process handle.
    let id = unsafe { GetProcessId(process.as_raw_handle() as HANDLE) };
    let process = Arc::new(process);
    Ok((
        Child {
            process: process.clone(),
            id,
            _job: options.job,
            job_port,
            memory_limit: std::sync::atomic::AtomicBool::new(false),
            started: started.map(|(ours, _)| ours),
        },
        Target { process },
    ))
}

impl Child {
    pub(crate) fn id(&self) -> u32 {
        self.id
    }

    /// Whether the child's job reported that it reached its memory limit
    /// (an allocation failed: the child aborts).
    pub(crate) fn memory_limit_hit(&self) -> bool {
        use std::sync::atomic::Ordering;
        use windows_sys::Win32::System::IO::{GetQueuedCompletionStatus, OVERLAPPED};
        let Some(port) = &self.job_port else {
            return false;
        };
        loop {
            let (mut msg, mut key, mut overlapped) = (0u32, 0usize, ptr::null_mut::<OVERLAPPED>());
            // SAFETY: valid port handle and out-pointers; zero timeout.
            let ok = unsafe {
                GetQueuedCompletionStatus(
                    port.as_raw_handle() as HANDLE,
                    &mut msg,
                    &mut key,
                    &mut overlapped,
                    0,
                )
            };
            if ok == 0 {
                break;
            }
            if JOB_MSG_MEMORY_LIMITS.contains(&msg) {
                self.memory_limit.store(true, Ordering::Relaxed);
            }
        }
        self.memory_limit.load(Ordering::Relaxed)
    }

    /// Waits until the child set its started event or exited, at most
    /// `timeout`.
    pub(crate) fn wait_started(&self, timeout: Duration) -> Started {
        use windows_sys::Win32::System::Threading::WaitForMultipleObjects;
        let Some(event) = &self.started else {
            return Started::Unknown;
        };
        let handles = [
            event.as_raw_handle() as HANDLE,
            self.process.as_raw_handle() as HANDLE,
        ];
        let ms = timeout.as_millis().min(u128::from(INFINITE - 1)) as u32;
        // SAFETY: two valid handles (event, process) in a local array;
        // wait for any of them.
        let r = unsafe { WaitForMultipleObjects(2, handles.as_ptr(), 0, ms) };
        if r == WAIT_OBJECT_0 {
            Started::Yes
        } else if r == WAIT_OBJECT_0 + 1 {
            Started::Exited(self.wait(Some(Duration::ZERO)).unwrap_or(u32::MAX))
        } else {
            Started::Unknown
        }
    }

    /// Waits for the exit code (`None` on timeout).
    pub(crate) fn wait(&self, timeout: Option<Duration>) -> Option<u32> {
        let ms = timeout.map_or(INFINITE, |t| {
            t.as_millis().min(u128::from(INFINITE - 1)) as u32
        });
        let h = self.process.as_raw_handle() as HANDLE;
        // SAFETY: valid process handle.
        match unsafe { WaitForSingleObject(h, ms) } {
            WAIT_OBJECT_0 => {
                let mut code = 0u32;
                // SAFETY: valid process handle and out-pointer.
                if unsafe { GetExitCodeProcess(h, &mut code) } == 0 {
                    code = u32::MAX;
                }
                Some(code)
            }
            WAIT_TIMEOUT => None,
            _ => Some(u32::MAX),
        }
    }

    pub(crate) fn kill(&self) {
        // SAFETY: valid process handle; terminating an exited process fails
        // harmlessly.
        unsafe { TerminateProcess(self.process.as_raw_handle() as HANDLE, 0xDEAD) };
    }
}

/// CPU time and memory of process `pid` (see `super::usage`); `None` if it
/// cannot be opened or has exited.
/// Installed physical memory in bytes (`GetPerformanceInfo`).
pub(crate) fn os_build() -> Option<u32> {
    use windows_sys::Wdk::System::SystemServices::RtlGetVersion;
    use windows_sys::Win32::System::SystemInformation::OSVERSIONINFOW;
    // SAFETY: all-zero is a valid value of this plain C struct.
    let mut info: OSVERSIONINFOW = unsafe { std::mem::zeroed() };
    info.dwOSVersionInfoSize = std::mem::size_of::<OSVERSIONINFOW>() as u32;
    // SAFETY: `info` is a valid, writable struct with its size set; unlike
    // `GetVersionExW`, `RtlGetVersion` reports the real version whatever
    // the application manifest says.
    if unsafe { RtlGetVersion(&mut info) } != 0 {
        return None;
    }
    Some(info.dwBuildNumber)
}

pub(crate) fn power_status() -> Option<super::PowerStatus> {
    use windows_sys::Win32::System::Power::{GetSystemPowerStatus, SYSTEM_POWER_STATUS};
    // SAFETY: all-zero is a valid value of this plain C struct.
    let mut s: SYSTEM_POWER_STATUS = unsafe { std::mem::zeroed() };
    // SAFETY: `s` is a valid, writable struct.
    if unsafe { GetSystemPowerStatus(&mut s) } == 0 {
        return None;
    }
    Some(super::PowerStatus {
        ac_line: s.ACLineStatus,
        battery_flag: s.BatteryFlag,
        life_percent: s.BatteryLifePercent,
        life_seconds: s.BatteryLifeTime,
    })
}

pub(crate) fn keyboard_layouts(scan_codes: &[u16]) -> Vec<Vec<Option<char>>> {
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
        GetKeyboardLayout, GetKeyboardLayoutList, HKL, MAPVK_VSC_TO_VK_EX, MapVirtualKeyExW,
        ToUnicodeEx,
    };
    /// `ToUnicodeEx` flag: leave the keyboard state (pending dead keys)
    /// unchanged (Windows 10 1607 and later).
    const NO_STATE_CHANGE: u32 = 1 << 2;
    let chars = |hkl: HKL| -> Vec<Option<char>> {
        let state = [0u8; 256];
        scan_codes
            .iter()
            .map(|&scan| {
                // SAFETY: plain values; `hkl` came from the system (an
                // unknown one makes the call return 0).
                let vk = unsafe { MapVirtualKeyExW(u32::from(scan), MAPVK_VSC_TO_VK_EX, hkl) };
                if vk == 0 {
                    return None;
                }
                let mut buf = [0u16; 8];
                // SAFETY: `state` is the 256-byte key state the call reads;
                // `buf` is writable for the length passed.
                let n = unsafe {
                    ToUnicodeEx(
                        vk,
                        u32::from(scan),
                        state.as_ptr(),
                        buf.as_mut_ptr(),
                        buf.len() as i32,
                        NO_STATE_CHANGE,
                        hkl,
                    )
                };
                // -1: a dead key (its spacing character is in `buf`).
                let len = match n {
                    -1 => 1,
                    n if n >= 1 => (n as usize).min(buf.len()),
                    _ => return None,
                };
                char::decode_utf16(buf[..len].iter().copied())
                    .next()?
                    .ok()
                    .filter(|c| !c.is_control())
            })
            .collect()
    };
    // SAFETY: plain call (0: the calling thread).
    let active = unsafe { GetKeyboardLayout(0) };
    let mut out = vec![chars(active)];
    let mut list: [HKL; 32] = [ptr::null_mut(); 32];
    // SAFETY: `list` is writable for the count passed.
    let n = unsafe { GetKeyboardLayoutList(list.len() as i32, list.as_mut_ptr()) };
    for &hkl in list.iter().take(usize::try_from(n).unwrap_or(0)) {
        if hkl != active {
            out.push(chars(hkl));
        }
    }
    out
}

pub(crate) fn physical_memory() -> Option<u64> {
    use windows_sys::Win32::System::ProcessStatus::{
        K32GetPerformanceInfo, PERFORMANCE_INFORMATION,
    };
    let size = std::mem::size_of::<PERFORMANCE_INFORMATION>() as u32;
    // SAFETY: all-zero is a valid value of this plain C struct.
    let mut info: PERFORMANCE_INFORMATION = unsafe { std::mem::zeroed() };
    info.cb = size;
    // SAFETY: `info` is a valid, writable struct of the size passed.
    if unsafe { K32GetPerformanceInfo(&mut info, size) } == 0 {
        return None;
    }
    (info.PhysicalTotal as u64).checked_mul(info.PageSize as u64)
}

pub(crate) fn disable_power_throttling() -> bool {
    use windows_sys::Win32::System::Threading::{
        GetCurrentProcess, PROCESS_POWER_THROTTLING_CURRENT_VERSION,
        PROCESS_POWER_THROTTLING_EXECUTION_SPEED, PROCESS_POWER_THROTTLING_STATE,
        ProcessPowerThrottling, SetProcessInformation,
    };
    let state = PROCESS_POWER_THROTTLING_STATE {
        Version: PROCESS_POWER_THROTTLING_CURRENT_VERSION,
        ControlMask: PROCESS_POWER_THROTTLING_EXECUTION_SPEED,
        StateMask: 0,
    };
    // SAFETY: the pseudo-handle of this process; `state` is a valid
    // PROCESS_POWER_THROTTLING_STATE whose size is passed.
    unsafe {
        SetProcessInformation(
            GetCurrentProcess(),
            ProcessPowerThrottling,
            std::ptr::from_ref(&state).cast(),
            std::mem::size_of::<PROCESS_POWER_THROTTLING_STATE>() as u32,
        ) != 0
    }
}

pub(crate) fn process_usage(pid: u32) -> Option<super::ProcessUsage> {
    use windows_sys::Win32::Foundation::FILETIME;
    use windows_sys::Win32::System::ProcessStatus::{
        K32GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS, PROCESS_MEMORY_COUNTERS_EX,
    };
    use windows_sys::Win32::System::Threading::{
        GetProcessTimes, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
    };
    /// `GetExitCodeProcess`'s code of a running process.
    const STILL_ACTIVE: u32 = 259;
    // SAFETY: plain values; a null handle (failure) is checked below.
    let raw = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
    if raw.is_null() {
        return None;
    }
    // SAFETY: `raw` was just returned by `OpenProcess` and nothing else owns it.
    let process = unsafe { own(raw) };
    let h = process.as_raw_handle() as HANDLE;
    let mut code = 0u32;
    // SAFETY: valid process handle (opened with query rights) and out-pointer.
    if unsafe { GetExitCodeProcess(h, &mut code) } == 0 || code != STILL_ACTIVE {
        return None;
    }
    let (mut creation, mut exit, mut kernel, mut user) = (
        FILETIME::default(),
        FILETIME::default(),
        FILETIME::default(),
        FILETIME::default(),
    );
    // SAFETY: valid process handle; the four out-pointers are distinct
    // local `FILETIME`s.
    check(unsafe { GetProcessTimes(h, &mut creation, &mut exit, &mut kernel, &mut user) }).ok()?;
    let hundred_ns = |t: FILETIME| u64::from(t.dwHighDateTime) << 32 | u64::from(t.dwLowDateTime);
    let cpu = hundred_ns(kernel) + hundred_ns(user);
    let mut counters = PROCESS_MEMORY_COUNTERS_EX {
        cb: std::mem::size_of::<PROCESS_MEMORY_COUNTERS_EX>() as u32,
        ..PROCESS_MEMORY_COUNTERS_EX::default()
    };
    // SAFETY: valid process handle; `counters` is a writable
    // PROCESS_MEMORY_COUNTERS_EX whose size is passed as `cb` (the API
    // takes the base struct's pointer type for both layouts).
    check(unsafe {
        K32GetProcessMemoryInfo(
            h,
            (&raw mut counters).cast::<PROCESS_MEMORY_COUNTERS>(),
            counters.cb,
        )
    })
    .ok()?;
    Some(super::ProcessUsage {
        cpu_time: Duration::from_nanos(cpu.saturating_mul(100)),
        private_bytes: counters.PrivateUsage as u64,
        working_set: counters.WorkingSetSize as u64,
    })
}

/// The calling thread's id.
pub(super) fn set_fine_timers(on: bool) {
    use windows_sys::Win32::Media::{timeBeginPeriod, timeEndPeriod};
    // SAFETY: plain calls without pointers; the caller balances them.
    unsafe {
        if on {
            timeBeginPeriod(1);
        } else {
            timeEndPeriod(1);
        }
    }
}

/// Sleeps `d` on a high-resolution waitable timer (one per thread, made on
/// first use; Windows 10 1803+). Without one (older systems), a plain
/// sleep.
pub(super) fn sleep_precise(d: Duration) {
    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::System::Threading::{
        CREATE_WAITABLE_TIMER_HIGH_RESOLUTION, CreateWaitableTimerExW, SetWaitableTimer,
        TIMER_ALL_ACCESS,
    };

    struct Timer(HANDLE);
    impl Drop for Timer {
        fn drop(&mut self) {
            if !self.0.is_null() {
                // SAFETY: a timer handle this thread created and owns.
                unsafe { CloseHandle(self.0) };
            }
        }
    }
    thread_local! {
        static TIMER: Timer = Timer(
            // SAFETY: no attributes and no name (both may be null); the
            // handle is owned by `Timer`.
            unsafe {
                CreateWaitableTimerExW(
                    ptr::null(),
                    ptr::null(),
                    CREATE_WAITABLE_TIMER_HIGH_RESOLUTION,
                    TIMER_ALL_ACCESS,
                )
            },
        );
    }
    let waited = TIMER.with(|t| {
        if t.0.is_null() {
            return false;
        }
        // Relative due time: negative, in 100 ns units.
        let due = -(i64::try_from(d.as_nanos() / 100).unwrap_or(i64::MAX).max(1));
        // SAFETY: a valid timer handle; `due` outlives the call; no
        // completion routine.
        unsafe {
            SetWaitableTimer(t.0, &due, 0, None, ptr::null(), 0) != 0
                && WaitForSingleObject(t.0, INFINITE) == WAIT_OBJECT_0
        }
    });
    if !waited {
        std::thread::sleep(d);
    }
}

pub(super) fn current_thread_id() -> u64 {
    // SAFETY: GetCurrentThreadId has no preconditions.
    u64::from(unsafe { windows_sys::Win32::System::Threading::GetCurrentThreadId() })
}
