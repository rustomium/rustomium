//! Unix implementation: `socketpair` links, `memfd`/`shm_open` shared
//! memory, descriptor passing with `SCM_RIGHTS` over a per-child "courier"
//! socket, and `fork`/`exec` through `std::process::Command`.
//!
//! The child receives its link on descriptor 3 and its courier on
//! descriptor 4 (standard input and output stay untouched). Every `unsafe`
//! block carries a `// SAFETY:` comment.

use std::collections::HashMap;
use std::io::{self, IoSlice, IoSliceMut, Read};
use std::mem::MaybeUninit;
use std::os::fd::{AsFd, AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use rustix::net::{
    RecvAncillaryBuffer, RecvAncillaryMessage, RecvFlags, SendAncillaryBuffer,
    SendAncillaryMessage, SendFlags, recvmsg, sendmsg,
};

use super::CHANNEL_ENV;

#[cfg(any(target_os = "linux", target_os = "android", target_os = "freebsd"))]
const RECV_FLAGS: RecvFlags = RecvFlags::CMSG_CLOEXEC;
#[cfg(not(any(target_os = "linux", target_os = "android", target_os = "freebsd")))]
const RECV_FLAGS: RecvFlags = RecvFlags::empty();

/// Descriptor numbers of the link and the courier in a child.
const CHILD_LINK_FD: RawFd = 3;
const CHILD_COURIER_FD: RawFd = 4;

/// One end of a link: a connected stream socket.
#[derive(Debug)]
pub(crate) struct RawLink {
    sock: OwnedFd,
}

/// Serializes the creation of descriptors that are not close-on-exec from
/// the start with process spawning.
///
/// Where `socketpair` has no `SOCK_CLOEXEC` (macOS), the standard library
/// sets the flag right after creating the pair. A child spawned by another
/// thread in between inherits both ends, and as long as it lives the peer
/// never sees end-of-file: a renderer that crashed or was killed would not
/// be noticed. Creating such descriptors holds this lock shared, spawning
/// holds it exclusively.
#[cfg(not(any(target_os = "linux", target_os = "android", target_os = "freebsd")))]
static SPAWN_LOCK: std::sync::RwLock<()> = std::sync::RwLock::new(());

/// Held while creating descriptors (see `SPAWN_LOCK`).
fn creating_descriptors() -> impl Sized {
    #[cfg(not(any(target_os = "linux", target_os = "android", target_os = "freebsd")))]
    {
        SPAWN_LOCK.read().unwrap_or_else(PoisonError::into_inner)
    }
}

/// Held while spawning a child (see `SPAWN_LOCK`).
fn spawning() -> impl Sized {
    #[cfg(not(any(target_os = "linux", target_os = "android", target_os = "freebsd")))]
    {
        SPAWN_LOCK.write().unwrap_or_else(PoisonError::into_inner)
    }
}

pub(crate) fn raw_link_pair() -> io::Result<(RawLink, RawLink)> {
    let guard = creating_descriptors();
    let (a, b) = UnixStream::pair()?;
    drop(guard);
    Ok((RawLink { sock: a.into() }, RawLink { sock: b.into() }))
}

impl RawLink {
    pub(crate) fn split(self) -> io::Result<(UnixStream, LinkWriter)> {
        let read = UnixStream::from(self.sock);
        let write = read.try_clone()?;
        Ok((read, LinkWriter(write)))
    }
}

/// The write half of a link. Both halves are descriptors of one socket, and
/// this end's reader thread keeps its descriptor open while it waits for
/// data, so closing the writer alone would not tell the peer anything:
/// dropping it shuts the socket's sending direction down (the peer reads
/// what is queued, then end-of-file), like closing the write pipe on
/// Windows.
#[derive(Debug)]
pub(crate) struct LinkWriter(UnixStream);

impl io::Write for LinkWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0.write(buf)
    }

    fn write_vectored(&mut self, bufs: &[IoSlice<'_>]) -> io::Result<usize> {
        self.0.write_vectored(bufs)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.0.flush()
    }
}

impl Drop for LinkWriter {
    fn drop(&mut self) {
        let _ = self.0.shutdown(std::net::Shutdown::Write);
    }
}

/// Passes descriptors to (or receives them from) the other process, each
/// tagged with a sequence number so receivers can claim them in any order.
#[derive(Debug)]
pub(crate) struct Courier {
    sock: Mutex<OwnedFd>,
    next: AtomicU64,
    received: Mutex<HashMap<u64, OwnedFd>>,
}

impl Courier {
    fn new(sock: OwnedFd) -> Courier {
        Courier {
            sock: Mutex::new(sock),
            next: AtomicU64::new(1),
            received: Mutex::new(HashMap::new()),
        }
    }

    fn send(&self, fd: impl AsFd) -> io::Result<u64> {
        let seq = self.next.fetch_add(1, Ordering::Relaxed);
        let fds = [fd.as_fd()];
        let mut space = [MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(1))];
        let mut control = SendAncillaryBuffer::new(&mut space);
        if !control.push(SendAncillaryMessage::ScmRights(&fds)) {
            return Err(io::Error::other("ancillary buffer too small"));
        }
        let bytes = seq.to_le_bytes();
        let sock = self.sock.lock().unwrap_or_else(PoisonError::into_inner);
        let sent = sendmsg(
            &*sock,
            &[IoSlice::new(&bytes)],
            &mut control,
            SendFlags::empty(),
        )?;
        if sent != bytes.len() {
            // The descriptor went with the first byte; finish the tag.
            let mut rest = &bytes[sent..];
            while !rest.is_empty() {
                let n = rustix::io::write(&*sock, rest)?;
                rest = &rest[n..];
            }
        }
        Ok(seq)
    }

    fn receive(&self, seq: u64) -> io::Result<OwnedFd> {
        let sock = self.sock.lock().unwrap_or_else(PoisonError::into_inner);
        loop {
            if let Some(fd) = self
                .received
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .remove(&seq)
            {
                return Ok(fd);
            }
            let mut tag = [0u8; 8];
            let mut space = [MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(4))];
            let mut control = RecvAncillaryBuffer::new(&mut space);
            let got = recvmsg(
                &*sock,
                &mut [IoSliceMut::new(&mut tag)],
                &mut control,
                RECV_FLAGS,
            )?;
            if got.bytes == 0 {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "courier closed",
                ));
            }
            let mut fds: Vec<OwnedFd> = Vec::new();
            for msg in control.drain() {
                if let RecvAncillaryMessage::ScmRights(received) = msg {
                    fds.extend(received);
                }
            }
            for fd in &fds {
                // Where MSG_CMSG_CLOEXEC does not exist, set it now (no
                // process is spawned from a child concurrently).
                rustix::io::fcntl_setfd(fd, rustix::io::FdFlags::CLOEXEC)?;
            }
            if got.bytes < tag.len() {
                let mut stream = UnixStream::from(sock.try_clone()?);
                stream.read_exact(&mut tag[got.bytes..])?;
            }
            let tagged = u64::from_le_bytes(tag);
            let mut fds = fds.into_iter();
            let (Some(fd), None) = (fds.next(), fds.next()) else {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "courier message without exactly one descriptor",
                ));
            };
            self.received
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .insert(tagged, fd);
        }
    }
}

/// The target of transfers: a child's courier.
#[derive(Debug)]
pub(crate) struct Target {
    courier: Arc<Courier>,
}

pub(crate) fn transfer_link(target: &Target, link: RawLink) -> io::Result<(u64, u64)> {
    let seq = target.courier.send(&link.sock)?;
    Ok((seq, 0))
}

pub(crate) fn transfer_mapping(target: &Target, mapping: &Mapping) -> io::Result<u64> {
    target.courier.send(&mapping.fd)
}

/// Gives the child the file's descriptor (opened read-only).
pub(crate) fn transfer_file(target: &Target, file: &FileSection) -> io::Result<u64> {
    target.courier.send(&file.fd)
}

/// Gives the child a duplicate of an open file's descriptor (same open
/// file description: same access and offset).
pub(crate) fn transfer_open_file(target: &Target, file: &std::fs::File) -> io::Result<u64> {
    target.courier.send(file)
}

/// Takes the file descriptor the parent sent for one token.
pub(crate) fn claim_open_file(seq: u64) -> io::Result<std::fs::File> {
    Ok(std::fs::File::from(child_courier()?.receive(seq)?))
}

/// A file opened read-only to share with children (a font file the
/// browser shares with renderers).
#[derive(Debug)]
pub(crate) struct FileSection {
    fd: OwnedFd,
    len: usize,
}

impl FileSection {
    pub(crate) fn open(path: &Path) -> io::Result<FileSection> {
        let file = std::fs::File::open(path)?;
        let len = usize::try_from(file.metadata()?.len())
            .ok()
            .filter(|&l| l > 0 && l <= isize::MAX as usize)
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "bad file size"))?;
        Ok(FileSection {
            fd: file.into(),
            len,
        })
    }

    pub(crate) fn len(&self) -> usize {
        self.len
    }

    /// A view of the file in this process.
    pub(crate) fn view(&self) -> io::Result<ReadOnlyView> {
        ReadOnlyView::map(self.fd.as_fd(), self.len)
    }
}

/// A private read-only mapping of a font file. The descriptor was opened
/// read-only, so this process cannot change the bytes; installed font
/// files are not rewritten in place (a package update replaces the file,
/// which leaves existing mappings intact).
#[derive(Debug)]
pub(crate) struct ReadOnlyView {
    ptr: *const u8,
    len: usize,
}

// SAFETY: the mapping is immutable memory owned by this struct.
unsafe impl Send for ReadOnlyView {}
// SAFETY: see `Send`.
unsafe impl Sync for ReadOnlyView {}

impl ReadOnlyView {
    fn map(fd: std::os::fd::BorrowedFd<'_>, len: usize) -> io::Result<ReadOnlyView> {
        let size = rustix::fs::fstat(fd)?.st_size;
        if u64::try_from(size).unwrap_or(0) < len as u64 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "file smaller than announced",
            ));
        }
        // SAFETY: a fresh private read-only mapping of `len` bytes of a file
        // at least that large, at an address chosen by the kernel; it does
        // not alias any Rust object.
        let ptr = unsafe {
            rustix::mm::mmap(
                std::ptr::null_mut(),
                len,
                rustix::mm::ProtFlags::READ,
                rustix::mm::MapFlags::PRIVATE,
                fd,
                0,
            )?
        };
        Ok(ReadOnlyView {
            ptr: ptr.cast::<u8>().cast_const(),
            len,
        })
    }

    pub(crate) fn claim(seq: u64, len: u64) -> io::Result<ReadOnlyView> {
        let len = usize::try_from(len)
            .ok()
            .filter(|&l| l > 0 && l <= isize::MAX as usize)
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "bad file size"))?;
        let fd = child_courier()?.receive(seq)?;
        // The mapping keeps the file; the descriptor closes here.
        Self::map(fd.as_fd(), len)
    }

    pub(crate) fn bytes(&self) -> &[u8] {
        // SAFETY: `ptr`/`len` describe a read-only mapping that lives as
        // long as `self`.
        unsafe { std::slice::from_raw_parts(self.ptr, self.len) }
    }
}

impl Drop for ReadOnlyView {
    fn drop(&mut self) {
        // SAFETY: `ptr`/`len` describe a mapping created by `mmap` above,
        // unmapped exactly once; references into it borrow `self`.
        let _ = unsafe { rustix::mm::munmap(self.ptr.cast_mut().cast(), self.len) };
    }
}

static CHILD_COURIER: std::sync::OnceLock<Courier> = std::sync::OnceLock::new();

fn child_courier() -> io::Result<&'static Courier> {
    CHILD_COURIER
        .get()
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "not a child process"))
}

pub(crate) fn claim_link(a: u64, _b: u64) -> io::Result<RawLink> {
    Ok(RawLink {
        sock: child_courier()?.receive(a)?,
    })
}

/// A mapped shared memory object.
#[derive(Debug)]
pub(crate) struct Mapping {
    fd: OwnedFd,
    ptr: *mut u8,
    len: usize,
}

// SAFETY: the mapping is plain memory owned by this struct and only accessed
// through raw-pointer copies (never references).
unsafe impl Send for Mapping {}
// SAFETY: see `Send`.
unsafe impl Sync for Mapping {}

fn anonymous_shm() -> io::Result<OwnedFd> {
    #[cfg(any(target_os = "linux", target_os = "android", target_os = "freebsd"))]
    {
        Ok(rustix::fs::memfd_create(
            "rustomium-shm",
            rustix::fs::MemfdFlags::CLOEXEC,
        )?)
    }
    #[cfg(not(any(target_os = "linux", target_os = "android", target_os = "freebsd")))]
    {
        use rustix::fs::Mode;
        use rustix::shm::OFlags;
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.subsec_nanos());
        // macOS limits shm names to 31 bytes.
        let name = format!(
            "/rom{:x}.{:x}.{:x}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed),
            nanos
        );
        let guard = creating_descriptors();
        let fd = rustix::shm::open(
            name.as_str(),
            OFlags::CREATE | OFlags::EXCL | OFlags::RDWR,
            Mode::RUSR | Mode::WUSR,
        )?;
        rustix::io::fcntl_setfd(&fd, rustix::io::FdFlags::CLOEXEC)?;
        drop(guard);
        rustix::shm::unlink(name.as_str())?;
        Ok(fd)
    }
}

impl Mapping {
    pub(crate) fn create(len: usize) -> io::Result<Mapping> {
        if len == 0 {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "empty mapping"));
        }
        let fd = anonymous_shm()?;
        rustix::fs::ftruncate(&fd, len as u64)?;
        Self::map(fd, len)
    }

    fn map(fd: OwnedFd, len: usize) -> io::Result<Mapping> {
        let size = rustix::fs::fstat(&fd)?.st_size;
        if u64::try_from(size).unwrap_or(0) < len as u64 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "shared memory object smaller than expected",
            ));
        }
        // SAFETY: a fresh shared mapping of `len` bytes of a shared memory
        // object at least that large, at an address chosen by the kernel;
        // it does not alias any Rust object.
        let ptr = unsafe {
            rustix::mm::mmap(
                std::ptr::null_mut(),
                len,
                rustix::mm::ProtFlags::READ | rustix::mm::ProtFlags::WRITE,
                rustix::mm::MapFlags::SHARED,
                &fd,
                0,
            )?
        };
        Ok(Mapping {
            fd,
            ptr: ptr.cast(),
            len,
        })
    }

    pub(crate) fn claim(seq: u64, len: u64) -> io::Result<Mapping> {
        let len = usize::try_from(len)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "mapping too large"))?;
        Self::map(child_courier()?.receive(seq)?, len)
    }

    pub(crate) fn len(&self) -> usize {
        self.len
    }

    pub(crate) fn ptr(&self) -> *mut u8 {
        self.ptr
    }

    pub(crate) fn duplicate_local(&self) -> io::Result<Mapping> {
        Self::map(self.fd.try_clone()?, self.len)
    }
}

impl Drop for Mapping {
    fn drop(&mut self) {
        // SAFETY: `ptr`/`len` describe a mapping created by `mmap` above,
        // unmapped exactly once; no references into it exist.
        let _ = unsafe { rustix::mm::munmap(self.ptr.cast(), self.len) };
    }
}

/// Takes the inherited descriptor `fd`.
///
/// # Safety
/// `fd` must be open and owned by nothing else in this process.
unsafe fn take_inherited(fd: RawFd) -> io::Result<OwnedFd> {
    // SAFETY: guaranteed by the caller.
    let owned = unsafe { OwnedFd::from_raw_fd(fd) };
    // Do not leak it into processes we might start.
    rustix::io::fcntl_setfd(&owned, rustix::io::FdFlags::CLOEXEC)?;
    Ok(owned)
}

/// The bootstrap link of a child process ([`CHANNEL_ENV`] is `u:3,4`).
pub(crate) fn child_link() -> io::Result<RawLink> {
    let value = std::env::var(CHANNEL_ENV)
        .map_err(|_| io::Error::new(io::ErrorKind::NotFound, "no IPC channel"))?;
    if value != format!("u:{CHILD_LINK_FD},{CHILD_COURIER_FD}") {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "malformed IPC channel",
        ));
    }
    if CHILD_COURIER.get().is_some() {
        return Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            "IPC channel already claimed",
        ));
    }
    // SAFETY: the parent placed the link and the courier on these
    // descriptors before exec (see `spawn`), and the check above ensures
    // they are taken once.
    let (link, courier) = unsafe {
        (
            take_inherited(CHILD_LINK_FD)?,
            take_inherited(CHILD_COURIER_FD)?,
        )
    };
    let _ = CHILD_COURIER.set(Courier::new(courier));
    Ok(RawLink { sock: link })
}

/// Platform options for [`super::Command`] (none on Unix: the sandbox is
/// entered by the child itself).
#[derive(Debug, Default)]
pub(crate) struct PlatformOptions {}

/// A running child process.
#[derive(Debug)]
pub(crate) struct Child {
    child: Mutex<std::process::Child>,
    id: u32,
}

pub(crate) fn spawn(
    program: &Path,
    args: &[String],
    env: &[(String, String)],
    link: RawLink,
    _options: PlatformOptions,
) -> io::Result<(Child, Target)> {
    let guard = creating_descriptors();
    let (courier, courier_child) = UnixStream::pair()?;
    drop(guard);
    let link_fd = link.sock.as_raw_fd();
    let courier_fd = courier_child.as_raw_fd();
    let mut cmd = std::process::Command::new(program);
    cmd.args(args)
        .envs(env.iter().map(|(k, v)| (k, v)))
        .env(CHANNEL_ENV, format!("u:{CHILD_LINK_FD},{CHILD_COURIER_FD}"))
        .stdin(Stdio::null());
    // SAFETY: the closure runs in the forked child before exec and only
    // calls async-signal-safe functions (fcntl, dup2) on descriptors that
    // are open in the child (the parent keeps `link` and `courier_child`
    // alive until `spawn` returns). Duplicating to high numbers first
    // avoids clobbering one source with the other's target.
    unsafe {
        cmd.pre_exec(move || {
            let a = libc::fcntl(link_fd, libc::F_DUPFD, 10);
            let b = libc::fcntl(courier_fd, libc::F_DUPFD, 10);
            if a < 0
                || b < 0
                || libc::dup2(a, CHILD_LINK_FD) < 0
                || libc::dup2(b, CHILD_COURIER_FD) < 0
            {
                return Err(io::Error::last_os_error());
            }
            libc::close(a);
            libc::close(b);
            Ok(())
        });
    }
    let guard = spawning();
    let child = cmd.spawn();
    drop(guard);
    let child = child?;
    drop(link);
    drop(courier_child);
    let id = child.id();
    Ok((
        Child {
            child: Mutex::new(child),
            id,
        },
        Target {
            courier: Arc::new(Courier::new(courier.into())),
        },
    ))
}

impl Child {
    pub(crate) fn id(&self) -> u32 {
        self.id
    }

    /// Waits for the exit status (`None` on timeout).
    pub(crate) fn wait(&self, timeout: Option<Duration>) -> Option<std::process::ExitStatus> {
        let mut child = self.child.lock().unwrap_or_else(PoisonError::into_inner);
        let Some(timeout) = timeout else {
            return child.wait().ok();
        };
        let deadline = Instant::now() + timeout;
        loop {
            match child.try_wait() {
                Ok(Some(status)) => return Some(status),
                Ok(None) if Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(5));
                }
                Ok(None) => return None,
                Err(_) => return child.wait().ok(),
            }
        }
    }

    pub(crate) fn kill(&self) {
        let _ = self
            .child
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .kill();
    }
}

/// Clock ticks per second (`sysconf(_SC_CLK_TCK)`; 100 if unknown), the
/// unit of the CPU times in `/proc/<pid>/stat`.
#[cfg(target_os = "linux")]
pub(crate) fn clock_ticks_per_second() -> u64 {
    // SAFETY: `sysconf` takes no pointers and only reads a constant.
    let hz = unsafe { libc::sysconf(libc::_SC_CLK_TCK) };
    u64::try_from(hz).ok().filter(|&h| h > 0).unwrap_or(100)
}

/// The calling thread's id (Linux: the kernel's; elsewhere: the pthread id).
/// Timers are fine-grained already.
pub(super) fn set_fine_timers(_on: bool) {}

pub(super) fn sleep_precise(d: std::time::Duration) {
    // `nanosleep`: precise to the timer slack (50 µs by default).
    std::thread::sleep(d);
}

pub(super) fn current_thread_id() -> u64 {
    #[cfg(target_os = "linux")]
    {
        // SAFETY: gettid has no preconditions.
        u64::try_from(unsafe { libc::gettid() }).unwrap_or(0)
    }
    #[cfg(not(target_os = "linux"))]
    {
        // SAFETY: pthread_self has no preconditions.
        (unsafe { libc::pthread_self() }) as u64
    }
}
