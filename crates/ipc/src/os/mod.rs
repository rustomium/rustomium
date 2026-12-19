//! The out-of-process transport (phase P3): links over OS pipes, shared
//! memory for bulk data, transfer of both into child processes, and
//! spawning of child processes.
//!
//! # Design
//!
//! - A **link** is a bidirectional byte pipe between two processes:
//!   two anonymous pipes on Windows (one per direction, so a blocked read
//!   never stalls a write), a `socketpair` on Unix. Messages travel in
//!   length-prefixed frames (`u32` little-endian length, then the
//!   [`wire`](crate::wire) encoding); each receiving end has a reader thread
//!   that reassembles frames, so [`crate::Receiver`]'s
//!   `try_recv`/`recv_timeout` work exactly as for in-process channels.
//!   [`LinkEnd::into_endpoint`] turns an end into a typed
//!   [`Endpoint`].
//! - [`SharedMemory`] is an unnamed, pagefile/`memfd`-backed section mapped
//!   in both processes. Its API copies bytes in and out and never hands out
//!   references into the mapping, because the other process may change it
//!   at any time (receivers must copy, then validate).
//! - Links and shared memory reach a child either at launch (the bootstrap
//!   link) or later through a [`Transferer`], which turns them into a
//!   serializable [`TransferToken`] to embed in a message; the child claims
//!   it with [`LinkEnd::claim`] / [`SharedMemory::claim`]. On Windows the
//!   parent duplicates the handles into the child (`DuplicateHandle`, the
//!   privileged side does all handle work); on Unix descriptors travel with
//!   `SCM_RIGHTS` over a per-child courier socket. For children that are
//!   threads ([`crate::ThreadLauncher`]) tokens refer to an in-process
//!   registry, so the same code works in `--single-process` mode.
//! - [`Command`] + [`spawn`] start a child with only its bootstrap link
//!   inherited (Windows: `PROC_THREAD_ATTRIBUTE_HANDLE_LIST`, optionally a
//!   restricted token and a job object supplied by `rustomium-sandbox`;
//!   Unix: descriptors 3 and 4). The child finds its link through
//!   [`CHANNEL_ENV`] and [`child_link`].
//!
//! Only trusted processes create tokens: a child claims the tokens its
//! parent sends, and a service must only honour tokens from its parent's
//! control connection.

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError, mpsc};
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::channel::{Message, Receiver, Sender};
use crate::process::{ChildControl, ChildExit, Endpoint};
use crate::wire::MAX_MESSAGE_SIZE;

#[cfg(unix)]
mod unix;
mod usage;
#[cfg(windows)]
mod windows;

pub use usage::{ProcessUsage, disable_power_throttling, physical_memory, process_usage};

/// The operating system's build number (Windows: e.g. 26100 for Windows 11
/// 24H2; `None` elsewhere).
pub fn os_build() -> Option<u32> {
    #[cfg(windows)]
    {
        windows::os_build()
    }
    #[cfg(not(windows))]
    {
        None
    }
}

/// The power status the OS reports (Windows: `GetSystemPowerStatus`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PowerStatus {
    /// AC power: 0 offline, 1 online, 255 unknown.
    pub ac_line: u8,
    /// Battery flags: 128 no system battery, 255 unknown.
    pub battery_flag: u8,
    /// The charge in percent (255: unknown).
    pub life_percent: u8,
    /// Seconds of battery life left (`u32::MAX`: unknown or on AC power).
    pub life_seconds: u32,
}

/// The system's power status (`None`: not available, or not Windows).
pub fn power_status() -> Option<PowerStatus> {
    #[cfg(windows)]
    {
        windows::power_status()
    }
    #[cfg(not(windows))]
    {
        None
    }
}

/// The keyboard layouts of the user: the calling thread's active layout
/// first, then every installed one. For each key of `scan_codes` (PC/AT
/// set 1), the character it types without modifiers (a dead key: its
/// spacing character; `None`: no character). Empty where the OS layout is
/// not available (not Windows).
pub fn keyboard_layouts(scan_codes: &[u16]) -> Vec<Vec<Option<char>>> {
    #[cfg(windows)]
    {
        windows::keyboard_layouts(scan_codes)
    }
    #[cfg(not(windows))]
    {
        let _ = scan_codes;
        Vec::new()
    }
}

#[cfg(unix)]
use unix as sys;
#[cfg(windows)]
use windows as sys;

#[cfg(windows)]
use crate::process::OUT_OF_MEMORY;

/// Environment variable through which a child finds its bootstrap link.
pub const CHANNEL_ENV: &str = "RUSTOMIUM_IPC_CHANNEL";

/// Environment variable with the handle of the event a child sets once it
/// runs (Windows, see `Command::started_signal` and [`signal_started`]).
pub const STARTED_ENV: &str = "RUSTOMIUM_IPC_STARTED";

#[cfg(windows)]
pub use windows::Started;

/// Tells the parent that this child got as far as its `main` (sets the
/// event of `Command::started_signal`; a no-op without one, and outside
/// Windows).
pub fn signal_started() {
    #[cfg(windows)]
    windows::signal_started();
}

/// Writes length-prefixed frames to a pipe; shared by cloned senders.
pub(crate) struct FrameWriter {
    out: Mutex<Box<dyn Write + Send>>,
}

impl FrameWriter {
    pub(crate) fn write_frame(&self, bytes: &[u8]) -> io::Result<()> {
        let len = u32::try_from(bytes.len())
            .ok()
            .filter(|&l| l as usize <= MAX_MESSAGE_SIZE)
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "frame too large"))?;
        let mut out = self.out.lock().unwrap_or_else(PoisonError::into_inner);
        if bytes.len() <= 64 * 1024 {
            let mut buf = Vec::with_capacity(bytes.len() + 4);
            buf.extend_from_slice(&len.to_le_bytes());
            buf.extend_from_slice(bytes);
            out.write_all(&buf)?;
        } else {
            out.write_all(&len.to_le_bytes())?;
            out.write_all(bytes)?;
        }
        out.flush()
    }
}

/// Reads frames on a background thread until EOF, an error, a malformed
/// length, or until the receiver is dropped.
fn spawn_reader(mut input: Box<dyn Read + Send>) -> io::Result<mpsc::Receiver<Vec<u8>>> {
    let (tx, rx) = mpsc::channel();
    std::thread::Builder::new()
        .name("rustomium-ipc-reader".into())
        .spawn(move || {
            loop {
                let mut len = [0u8; 4];
                if input.read_exact(&mut len).is_err() {
                    return;
                }
                let len = u32::from_le_bytes(len) as usize;
                if len > MAX_MESSAGE_SIZE {
                    // A corrupt or hostile stream: stop reading (disconnect).
                    return;
                }
                // Grow with the data actually received instead of trusting
                // the announced length for the allocation.
                let mut buf = Vec::with_capacity(len.min(1024 * 1024));
                match (&mut input).take(len as u64).read_to_end(&mut buf) {
                    Ok(n) if n == len => {}
                    _ => return,
                }
                if tx.send(buf).is_err() {
                    return;
                }
            }
        })?;
    Ok(rx)
}

enum LinkInner {
    /// Both ends in this process (single-process mode, tests).
    Local {
        tx: mpsc::Sender<Vec<u8>>,
        rx: mpsc::Receiver<Vec<u8>>,
    },
    /// An OS pipe end.
    Os(sys::RawLink),
}

/// One end of an unconnected, untyped bidirectional link. Turn it into a
/// typed [`Endpoint`] with [`LinkEnd::into_endpoint`], or move it to a
/// child with a [`Transferer`].
pub struct LinkEnd {
    inner: LinkInner,
}

impl fmt::Debug for LinkEnd {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LinkEnd")
            .field("os", &self.is_os())
            .finish()
    }
}

/// A link whose ends both live in this process. Messages are always
/// serialized, exactly as between processes.
pub fn local_link() -> (LinkEnd, LinkEnd) {
    let (a_tx, b_rx) = mpsc::channel();
    let (b_tx, a_rx) = mpsc::channel();
    (
        LinkEnd {
            inner: LinkInner::Local { tx: a_tx, rx: a_rx },
        },
        LinkEnd {
            inner: LinkInner::Local { tx: b_tx, rx: b_rx },
        },
    )
}

/// A link over OS pipes, whose ends can be moved to other processes.
pub fn os_link() -> io::Result<(LinkEnd, LinkEnd)> {
    let (a, b) = sys::raw_link_pair()?;
    Ok((
        LinkEnd {
            inner: LinkInner::Os(a),
        },
        LinkEnd {
            inner: LinkInner::Os(b),
        },
    ))
}

impl LinkEnd {
    /// Whether this end is an OS pipe (can cross a process boundary).
    pub fn is_os(&self) -> bool {
        matches!(self.inner, LinkInner::Os(_))
    }

    /// A typed endpoint sending `Out` and receiving `In` over this link.
    pub fn into_endpoint<Out: Message, In: Message>(self) -> io::Result<Endpoint<Out, In>> {
        match self.inner {
            LinkInner::Local { tx, rx } => Ok(Endpoint {
                sender: Sender::from_bytes(tx),
                receiver: Receiver::from_bytes(rx),
            }),
            LinkInner::Os(raw) => {
                let (read, write) = raw.split()?;
                let rx = spawn_reader(Box::new(read))?;
                Ok(Endpoint {
                    sender: Sender::from_writer(Arc::new(FrameWriter {
                        out: Mutex::new(Box::new(write)),
                    })),
                    receiver: Receiver::from_bytes(rx),
                })
            }
        }
    }

    /// Claims a link that the parent process (or, in single-process mode,
    /// another thread) transferred with a [`Transferer`]. Each token can be
    /// claimed once.
    pub fn claim(token: TransferToken) -> io::Result<LinkEnd> {
        claim_once(token)?;
        if token.local {
            return match unpark(token.a)? {
                Parked::Link(end) => Ok(end),
                Parked::Shm(_) | Parked::File(_) | Parked::OpenFile(_) => Err(wrong_kind()),
            };
        }
        Ok(LinkEnd {
            inner: LinkInner::Os(sys::claim_link(token.a, token.b)?),
        })
    }
}

/// A shared memory section mapped into this process. Cheap to clone (the
/// clones share one mapping).
#[derive(Clone)]
pub struct SharedMemory {
    map: Arc<sys::Mapping>,
}

impl fmt::Debug for SharedMemory {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SharedMemory")
            .field("len", &self.len())
            .finish()
    }
}

/// An access outside a [`SharedMemory`] section.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OutOfBounds;

impl fmt::Display for OutOfBounds {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("access outside the shared memory section")
    }
}

impl std::error::Error for OutOfBounds {}

impl SharedMemory {
    /// Creates a zero-filled section of `len` bytes.
    pub fn create(len: usize) -> io::Result<SharedMemory> {
        Ok(SharedMemory {
            map: Arc::new(sys::Mapping::create(len)?),
        })
    }

    /// Size in bytes.
    pub fn len(&self) -> usize {
        self.map.len()
    }

    /// Whether the section is empty (never: sections have a size).
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    fn range(&self, offset: usize, len: usize) -> Result<(), OutOfBounds> {
        match offset.checked_add(len) {
            Some(end) if end <= self.len() => Ok(()),
            _ => Err(OutOfBounds),
        }
    }

    /// Copies `data` into the section at `offset`.
    pub fn write(&self, offset: usize, data: &[u8]) -> Result<(), OutOfBounds> {
        self.range(offset, data.len())?;
        // SAFETY: the range check above keeps the destination inside the
        // mapping, which stays mapped while `self.map` is alive; the source
        // is a Rust slice that cannot overlap the mapping (no references
        // into the mapping are ever created).
        unsafe {
            std::ptr::copy_nonoverlapping(data.as_ptr(), self.map.ptr().add(offset), data.len());
        }
        Ok(())
    }

    /// Copies `buf.len()` bytes at `offset` out of the section.
    pub fn read_into(&self, offset: usize, buf: &mut [u8]) -> Result<(), OutOfBounds> {
        self.range(offset, buf.len())?;
        // SAFETY: as in `write`, with source and destination swapped. The
        // other process may write concurrently; the bytes are treated as
        // untrusted input by callers.
        unsafe {
            std::ptr::copy_nonoverlapping(self.map.ptr().add(offset), buf.as_mut_ptr(), buf.len());
        }
        Ok(())
    }

    /// Copies `len` bytes at `offset` out of the section.
    pub fn read(&self, offset: usize, len: usize) -> Result<Vec<u8>, OutOfBounds> {
        self.range(offset, len)?;
        let mut out = vec![0u8; len];
        self.read_into(offset, &mut out)?;
        Ok(out)
    }

    /// Claims a section transferred with a [`Transferer`]. Each token can
    /// be claimed once.
    pub fn claim(token: TransferToken) -> io::Result<SharedMemory> {
        claim_once(token)?;
        if token.local {
            return match unpark(token.a)? {
                Parked::Shm(shm) => Ok(shm),
                Parked::Link(_) | Parked::File(_) | Parked::OpenFile(_) => Err(wrong_kind()),
            };
        }
        Ok(SharedMemory {
            map: Arc::new(sys::Mapping::claim(token.a, token.b)?),
        })
    }
}

/// A file opened read-only that children may map (a font file the browser
/// shares with renderers, which cannot open it themselves). Cheap to clone.
#[derive(Clone)]
pub struct SharedFile {
    section: Arc<sys::FileSection>,
}

impl fmt::Debug for SharedFile {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SharedFile")
            .field("len", &self.len())
            .finish()
    }
}

impl SharedFile {
    /// Opens the file at `path` for reading (empty files are refused).
    pub fn open(path: &Path) -> io::Result<SharedFile> {
        Ok(SharedFile {
            section: Arc::new(sys::FileSection::open(path)?),
        })
    }

    /// Size in bytes.
    pub fn len(&self) -> usize {
        self.section.len()
    }

    /// Whether the file is empty (never: empty files are refused).
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Maps the file in this process.
    pub fn view(&self) -> io::Result<FileView> {
        Ok(FileView {
            view: self.section.view()?,
        })
    }
}

/// A read-only mapping of a [`SharedFile`]. Unlike [`SharedMemory`] it
/// hands out references to its bytes: no process can write them (the file
/// was opened for reading and is mapped read-only), so they cannot change
/// under a reader.
#[derive(Debug)]
pub struct FileView {
    view: sys::ReadOnlyView,
}

impl FileView {
    /// Maps a file transferred with [`Transferer::shared_file`]. Each token
    /// can be claimed once.
    pub fn claim(token: TransferToken) -> io::Result<FileView> {
        claim_once(token)?;
        if token.local {
            return match unpark(token.a)? {
                Parked::File(f) => f.view(),
                Parked::Link(_) | Parked::Shm(_) | Parked::OpenFile(_) => Err(wrong_kind()),
            };
        }
        Ok(FileView {
            view: sys::ReadOnlyView::claim(token.a, token.b)?,
        })
    }

    /// The bytes.
    pub fn bytes(&self) -> &[u8] {
        self.view.bytes()
    }
}

impl AsRef<[u8]> for FileView {
    fn as_ref(&self) -> &[u8] {
        self.bytes()
    }
}

/// A serializable reference to a link end or shared memory section in
/// transit to another process (or thread). See [`Transferer`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct TransferToken {
    local: bool,
    a: u64,
    b: u64,
    /// Unique per token in the creating process. Handle values are reused
    /// once closed, so `a`/`b` alone cannot tell two transfers apart.
    serial: u64,
}

static NEXT_SERIAL: AtomicU64 = AtomicU64::new(1);

fn serial() -> u64 {
    NEXT_SERIAL.fetch_add(1, Ordering::Relaxed)
}

enum Parked {
    Link(LinkEnd),
    Shm(SharedMemory),
    File(SharedFile),
    OpenFile(std::fs::File),
}

static NEXT_PARKED: AtomicU64 = AtomicU64::new(1);
static PARKED: Mutex<Option<HashMap<u64, Parked>>> = Mutex::new(None);
static CLAIMED: Mutex<Option<HashSet<TransferToken>>> = Mutex::new(None);

fn park(item: Parked) -> TransferToken {
    let id = NEXT_PARKED.fetch_add(1, Ordering::Relaxed);
    PARKED
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .get_or_insert_with(HashMap::new)
        .insert(id, item);
    TransferToken {
        local: true,
        a: id,
        b: 0,
        serial: serial(),
    }
}

fn unpark(id: u64) -> io::Result<Parked> {
    PARKED
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .as_mut()
        .and_then(|m| m.remove(&id))
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "unknown transfer token"))
}

/// Ensures an OS token is claimed at most once in this process (claiming
/// takes ownership of a handle value; the serial keeps tokens distinct when
/// the parent transfers a handle that reuses a closed handle value).
fn claim_once(token: TransferToken) -> io::Result<()> {
    if token.local {
        return Ok(());
    }
    let fresh = CLAIMED
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .get_or_insert_with(HashSet::new)
        .insert(token);
    if fresh {
        Ok(())
    } else {
        Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            "transfer token already claimed",
        ))
    }
}

fn wrong_kind() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidInput,
        "transfer token of another kind",
    )
}

#[derive(Clone)]
enum TransfererKind {
    Local,
    Os(Arc<sys::Target>),
}

/// Moves link ends and shared memory to one child.
#[derive(Clone)]
pub struct Transferer {
    kind: TransfererKind,
}

impl fmt::Debug for Transferer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self.kind {
            TransfererKind::Local => "Transferer(in-process)",
            TransfererKind::Os(_) => "Transferer(os)",
        })
    }
}

impl Transferer {
    /// A transferer to a thread of this process.
    pub fn local() -> Transferer {
        Transferer {
            kind: TransfererKind::Local,
        }
    }

    /// Whether the target is another OS process.
    pub fn is_os(&self) -> bool {
        matches!(self.kind, TransfererKind::Os(_))
    }

    /// Moves `end` to the target. In-process link ends cannot be moved to
    /// another process.
    pub fn link(&self, end: LinkEnd) -> io::Result<TransferToken> {
        match (&self.kind, end.inner) {
            (TransfererKind::Local, inner) => Ok(park(Parked::Link(LinkEnd { inner }))),
            (TransfererKind::Os(target), LinkInner::Os(raw)) => {
                let (a, b) = sys::transfer_link(target, raw)?;
                Ok(TransferToken {
                    local: false,
                    a,
                    b,
                    serial: serial(),
                })
            }
            (TransfererKind::Os(_), LinkInner::Local { .. }) => Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "an in-process link cannot cross a process boundary",
            )),
        }
    }

    /// Lets the target map `file` read-only (this process keeps it).
    pub fn shared_file(&self, file: &SharedFile) -> io::Result<TransferToken> {
        match &self.kind {
            TransfererKind::Local => Ok(park(Parked::File(file.clone()))),
            TransfererKind::Os(target) => {
                let a = sys::transfer_file(target, &file.section)?;
                Ok(TransferToken {
                    local: false,
                    a,
                    b: file.len() as u64,
                    serial: serial(),
                })
            }
        }
    }

    /// Gives the target its own handle to the open file `file` (same
    /// access; this process keeps `file`). Used to broker an origin private
    /// file to the sandboxed renderer of a dedicated worker
    /// (`createSyncAccessHandle()`), which cannot open files itself.
    pub fn open_file(&self, file: &std::fs::File) -> io::Result<TransferToken> {
        match &self.kind {
            TransfererKind::Local => Ok(park(Parked::OpenFile(file.try_clone()?))),
            TransfererKind::Os(target) => Ok(TransferToken {
                local: false,
                a: sys::transfer_open_file(target, file)?,
                b: 0,
                serial: serial(),
            }),
        }
    }

    /// Shares `shm` with the target (this process keeps its mapping).
    pub fn shared_memory(&self, shm: &SharedMemory) -> io::Result<TransferToken> {
        match &self.kind {
            TransfererKind::Local => Ok(park(Parked::Shm(shm.clone()))),
            TransfererKind::Os(target) => {
                let a = sys::transfer_mapping(target, &shm.map)?;
                Ok(TransferToken {
                    local: false,
                    a,
                    b: shm.len() as u64,
                    serial: serial(),
                })
            }
        }
    }
}

/// Claims a file transferred with [`Transferer::open_file`]. Each token can
/// be claimed once.
pub fn claim_open_file(token: TransferToken) -> io::Result<std::fs::File> {
    claim_once(token)?;
    if token.local {
        return match unpark(token.a)? {
            Parked::OpenFile(f) => Ok(f),
            Parked::Link(_) | Parked::Shm(_) | Parked::File(_) => Err(wrong_kind()),
        };
    }
    sys::claim_open_file(token.a)
}

/// Duplicates a section's mapping in this process (a second, independent
/// view of the same memory; used by tests).
pub fn duplicate_mapping(shm: &SharedMemory) -> io::Result<SharedMemory> {
    Ok(SharedMemory {
        map: Arc::new(shm.map.duplicate_local()?),
    })
}

/// The bootstrap link of this process, if it was started by [`spawn`].
/// Can be claimed once.
pub fn child_link() -> io::Result<LinkEnd> {
    Ok(LinkEnd {
        inner: LinkInner::Os(sys::child_link()?),
    })
}

/// Asks the OS for 1 ms timer resolution (`on`), or gives the request
/// back. On Windows, waits otherwise end on the 15.6 ms system tick: a
/// renderer waiting 16 ms for its next frame woke after 31 ms, so
/// `requestAnimationFrame` ran at 32 Hz. Calls must be balanced; elsewhere
/// a no-op.
pub fn set_fine_timers(on: bool) {
    sys::set_fine_timers(on);
}

/// Blocks the calling thread until `deadline`, waking as close to it as
/// the OS allows (a fraction of a millisecond), whatever the process's
/// timer resolution: on Windows a high-resolution waitable timer (plain
/// waits end on the timer tick, 1 ms at best, or 15.6 ms when the
/// resolution request is not granted, as for processes without a visible
/// window on Windows 11); elsewhere `nanosleep` already is that precise.
/// For the renderer's frame clock: the frame length a page measures must
/// stay within 0.57 ms of 16.67 ms (MotionMark's 58 fps threshold).
/// Never returns before `deadline` (a timer that fires a few microseconds
/// early, on a clock other than `Instant`'s, is waited out again).
pub fn sleep_until_precise(deadline: std::time::Instant) {
    loop {
        let now = std::time::Instant::now();
        if deadline <= now {
            return;
        }
        sys::sleep_precise(deadline - now);
    }
}

/// The calling thread's OS id (for traces: `rustomium_base::trace`
/// takes it through `set_thread_id_source`).
pub fn current_thread_id() -> u64 {
    sys::current_thread_id()
}

/// Whether this process was started by [`spawn`] (has a bootstrap link).
pub fn is_child() -> bool {
    std::env::var_os(CHANNEL_ENV).is_some()
}

/// What to start. See [`spawn`].
#[derive(Debug)]
pub struct Command {
    program: PathBuf,
    args: Vec<String>,
    env: Vec<(String, String)>,
    platform: sys::PlatformOptions,
}

impl Command {
    /// Starts `program`.
    pub fn new(program: impl Into<PathBuf>) -> Command {
        Command {
            program: program.into(),
            args: Vec::new(),
            env: Vec::new(),
            platform: sys::PlatformOptions::default(),
        }
    }

    /// Adds an argument.
    pub fn arg(&mut self, arg: impl Into<String>) -> &mut Command {
        self.args.push(arg.into());
        self
    }

    /// Sets an environment variable for the child (it inherits ours).
    pub fn env(&mut self, key: impl Into<String>, value: impl Into<String>) -> &mut Command {
        self.env.push((key.into(), value.into()));
        self
    }

    /// The program.
    pub fn program(&self) -> &Path {
        &self.program
    }

    /// Runs the child with this primary token (`CreateProcessAsUserW`),
    /// e.g. a restricted, low-integrity token from `rustomium-sandbox`.
    #[cfg(windows)]
    pub fn token(&mut self, token: std::os::windows::io::OwnedHandle) -> &mut Command {
        self.platform.token = Some(token);
        self
    }

    /// Runs the child in the AppContainer with this SID (raw bytes) and no
    /// capabilities: no network, file access only where granted to the
    /// container or to "ALL APPLICATION PACKAGES".
    #[cfg(windows)]
    pub fn appcontainer(&mut self, sid: Vec<u8>) -> &mut Command {
        self.platform.appcontainer = Some(sid);
        self
    }

    /// Makes the child's main thread start impersonating this token (an
    /// impersonation token, set before the thread runs). The child drops it
    /// with `RevertToSelf` once initialized (`rustomium_sandbox::lockdown`).
    #[cfg(windows)]
    pub fn thread_token(&mut self, token: std::os::windows::io::OwnedHandle) -> &mut Command {
        self.platform.thread_token = Some(token);
        self
    }

    /// Gives the child an event that [`signal_started`] sets, so that the
    /// parent can tell a child that died before its `main` (such as a
    /// process the OS could not initialize in its sandbox) from one that
    /// runs: [`OsChild::wait_started`].
    #[cfg(windows)]
    pub fn started_signal(&mut self) -> &mut Command {
        self.platform.started_event = true;
        self
    }

    /// Assigns the child to this job object before it runs. The job handle
    /// is kept open as long as the [`OsChild`] lives.
    #[cfg(windows)]
    pub fn job(&mut self, job: std::os::windows::io::OwnedHandle) -> &mut Command {
        self.platform.job = Some(job);
        self
    }
}

/// A child process started by [`spawn`].
#[derive(Debug)]
pub struct OsChild {
    child: sys::Child,
}

impl OsChild {
    /// Waits at most `timeout` until the child calls [`signal_started`]
    /// or exits (see [`Command::started_signal`]).
    #[cfg(windows)]
    pub fn wait_started(&self, timeout: Duration) -> Started {
        self.child.wait_started(timeout)
    }
}

impl ChildControl for OsChild {
    fn wait_timeout(&self, timeout: Option<Duration>) -> Option<ChildExit> {
        #[cfg(windows)]
        {
            self.child.wait(timeout).map(|code| match code {
                0 => ChildExit::Normal,
                _ if self.child.memory_limit_hit() => ChildExit::Crashed(format!(
                    "{OUT_OF_MEMORY}: the process reached its memory limit (exit code {code:#x})"
                )),
                0xDEAD => ChildExit::Crashed("terminated by the browser".into()),
                code => ChildExit::Crashed(format!("exit code {code:#x}")),
            })
        }
        #[cfg(unix)]
        {
            use std::os::unix::process::ExitStatusExt;
            self.child.wait(timeout).map(|status| {
                if status.success() {
                    ChildExit::Normal
                } else if let Some(signal) = status.signal() {
                    ChildExit::Crashed(format!("signal {signal}"))
                } else {
                    ChildExit::Crashed(format!("exit code {}", status.code().unwrap_or(-1)))
                }
            })
        }
    }

    fn kill(&self) {
        self.child.kill();
    }

    fn id(&self) -> u32 {
        self.child.id()
    }
}

/// Starts `cmd` with `link` as its bootstrap link. Returns the child and a
/// [`Transferer`] to it.
pub fn spawn(cmd: Command, link: LinkEnd) -> io::Result<(OsChild, Transferer)> {
    let LinkInner::Os(raw) = link.inner else {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "a child process needs an OS link",
        ));
    };
    let (child, target) = sys::spawn(&cmd.program, &cmd.args, &cmd.env, raw, cmd.platform)?;
    Ok((
        OsChild { child },
        Transferer {
            kind: TransfererKind::Os(Arc::new(target)),
        },
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Debug, PartialEq, Serialize, Deserialize)]
    enum Msg {
        Text(String),
        Blob(Vec<u8>),
        Link(TransferToken),
        Shm(TransferToken),
        File(TransferToken),
        OpenFile(TransferToken),
    }

    fn temp_file(name: &str, data: &[u8]) -> PathBuf {
        let path =
            std::env::temp_dir().join(format!("rustomium-ipc-{}-{name}", std::process::id()));
        std::fs::write(&path, data).unwrap();
        path
    }

    #[test]
    fn shared_files_map_read_only() {
        let data: Vec<u8> = (0..100_000u32).map(|i| (i % 251) as u8).collect();
        let path = temp_file("shared", &data);
        let file = SharedFile::open(&path).unwrap();
        assert_eq!(file.len(), data.len());
        assert_eq!(file.view().unwrap().bytes(), &data[..]);
        let token = Transferer::local().shared_file(&file).unwrap();
        let view = FileView::claim(token).unwrap();
        assert!(FileView::claim(token).is_err());
        assert!(SharedMemory::claim(token).is_err());
        assert_eq!(view.as_ref(), &data[..]);
        drop(file);
        assert_eq!(view.bytes()[99_999], data[99_999]);
        let empty = temp_file("empty", b"");
        assert!(SharedFile::open(&empty).is_err());
        drop(view);
        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_file(&empty);
    }

    #[test]
    fn open_files_transfer_in_process() {
        use std::io::{Read, Write};
        let path = temp_file("open-local", b"12345");
        let file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&path)
            .unwrap();
        let token = Transferer::local().open_file(&file).unwrap();
        assert!(FileView::claim(token).is_err());
        // The parked file was taken by the wrong-kind claim; a fresh one works.
        let token = Transferer::local().open_file(&file).unwrap();
        let mut f = claim_open_file(token).unwrap();
        let mut s = String::new();
        f.read_to_string(&mut s).unwrap();
        assert_eq!(s, "12345");
        f.write_all(b"6").unwrap();
        drop((f, file));
        assert_eq!(std::fs::read(&path).unwrap(), b"123456");
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn os_link_round_trip_in_process() {
        let (a, b) = os_link().unwrap();
        let a = a.into_endpoint::<Msg, Msg>().unwrap();
        let b = b.into_endpoint::<Msg, Msg>().unwrap();
        a.sender.send(Msg::Text("hello".into())).unwrap();
        // Larger than the pipe buffer, so the frame needs several reads.
        let big: Vec<u8> = (0..3_000_000u32).map(|i| i as u8).collect();
        a.sender.send(Msg::Blob(big.clone())).unwrap();
        assert_eq!(b.receiver.recv().unwrap(), Msg::Text("hello".into()));
        assert_eq!(b.receiver.recv().unwrap(), Msg::Blob(big));
        b.sender.send(Msg::Text("back".into())).unwrap();
        assert_eq!(
            a.receiver.recv_timeout(Duration::from_secs(5)).unwrap(),
            Some(Msg::Text("back".into()))
        );
        drop(a);
        assert!(b.receiver.recv().is_err());
    }

    #[test]
    fn local_link_and_local_transfer() {
        let (a, b) = local_link();
        let token = Transferer::local().link(b).unwrap();
        let b = LinkEnd::claim(token).unwrap();
        assert!(LinkEnd::claim(token).is_err());
        let a = a.into_endpoint::<u32, u32>().unwrap();
        let b = b.into_endpoint::<u32, u32>().unwrap();
        a.sender.send(7).unwrap();
        assert_eq!(b.receiver.recv().unwrap(), 7);

        let shm = SharedMemory::create(4096).unwrap();
        let token = Transferer::local().shared_memory(&shm).unwrap();
        let other = SharedMemory::claim(token).unwrap();
        shm.write(10, b"abc").unwrap();
        assert_eq!(other.read(10, 3).unwrap(), b"abc");
    }

    #[test]
    fn shared_memory_bounds_and_views() {
        let shm = SharedMemory::create(100).unwrap();
        assert_eq!(shm.len(), 100);
        assert_eq!(shm.write(98, b"xyz"), Err(OutOfBounds));
        assert_eq!(shm.write(usize::MAX, b"x"), Err(OutOfBounds));
        assert!(shm.read(0, 101).is_err());
        shm.write(97, b"xyz").unwrap();
        let view = duplicate_mapping(&shm).unwrap();
        assert_eq!(view.read(97, 3).unwrap(), b"xyz");
        view.write(0, b"q").unwrap();
        assert_eq!(shm.read(0, 1).unwrap(), b"q");
        assert_eq!(shm.read(1, 2).unwrap(), [0, 0]);
    }

    /// Role of this test binary when started by [`spawn`] from a test.
    const ROLE_ENV: &str = "RUSTOMIUM_IPC_TEST_ROLE";

    /// Runs as a child (the test harness re-executes this binary, filtered to
    /// this test): echoes messages, adopts transferred links and shared memory.
    #[test]
    fn child_role() {
        if std::env::var(ROLE_ENV).as_deref() != Ok("echo") {
            return;
        }
        let ep = child_link().unwrap().into_endpoint::<Msg, Msg>().unwrap();
        while let Ok(msg) = ep.receiver.recv() {
            match msg {
                Msg::Text(t) if t == "exit" => return,
                Msg::Text(t) if t == "crash" => std::process::exit(3),
                Msg::Text(t) => ep.sender.send(Msg::Text(format!("echo {t}"))).unwrap(),
                Msg::Blob(b) => ep.sender.send(Msg::Blob(b)).unwrap(),
                Msg::Link(token) => {
                    let side = LinkEnd::claim(token)
                        .unwrap()
                        .into_endpoint::<Msg, Msg>()
                        .unwrap();
                    side.sender.send(Msg::Text("side channel".into())).unwrap();
                }
                Msg::Shm(token) => {
                    let shm = SharedMemory::claim(token).unwrap();
                    let data = shm.read(0, 5).unwrap();
                    shm.write(5, b"world").unwrap();
                    ep.sender.send(Msg::Blob(data)).unwrap();
                }
                Msg::File(token) => {
                    let view = FileView::claim(token).unwrap();
                    let b = view.bytes();
                    let summary = vec![b[0], b[b.len() - 1], (b.len() % 256) as u8];
                    ep.sender.send(Msg::Blob(summary)).unwrap();
                }
                Msg::OpenFile(token) => {
                    // Reads and writes through the brokered handle.
                    use std::io::{Read, Seek, SeekFrom, Write};
                    let mut f = claim_open_file(token).unwrap();
                    let mut head = [0u8; 3];
                    f.seek(SeekFrom::Start(0)).unwrap();
                    f.read_exact(&mut head).unwrap();
                    f.seek(SeekFrom::Start(3)).unwrap();
                    f.write_all(b"XYZ").unwrap();
                    f.set_len(6).unwrap();
                    ep.sender.send(Msg::Blob(head.to_vec())).unwrap();
                }
            }
        }
    }

    fn spawn_echo() -> (OsChild, Transferer, Endpoint<Msg, Msg>) {
        let (parent, child) = os_link().unwrap();
        let mut cmd = Command::new(std::env::current_exe().unwrap());
        cmd.arg("os::tests::child_role")
            .arg("--exact")
            .arg("--nocapture")
            .arg("--test-threads=1")
            .env(ROLE_ENV, "echo");
        let (os, transferer) = spawn(cmd, child).unwrap();
        (os, transferer, parent.into_endpoint().unwrap())
    }

    #[test]
    fn child_process_round_trip_transfer_and_exit() {
        let (child, transferer, ep) = spawn_echo();
        assert!(child.id() != 0);
        ep.sender.send(Msg::Text("hi".into())).unwrap();
        assert_eq!(
            ep.receiver.recv_timeout(Duration::from_secs(30)).unwrap(),
            Some(Msg::Text("echo hi".into()))
        );
        let big = vec![0x5a; 2_500_000];
        ep.sender.send(Msg::Blob(big.clone())).unwrap();
        assert_eq!(ep.receiver.recv().unwrap(), Msg::Blob(big));

        // A second link, created later and moved into the child.
        let (mine, theirs) = os_link().unwrap();
        let token = transferer.link(theirs).unwrap();
        ep.sender.send(Msg::Link(token)).unwrap();
        let side = mine.into_endpoint::<Msg, Msg>().unwrap();
        assert_eq!(
            side.receiver.recv_timeout(Duration::from_secs(10)).unwrap(),
            Some(Msg::Text("side channel".into()))
        );

        // Shared memory both ways.
        let shm = SharedMemory::create(64 * 1024).unwrap();
        shm.write(0, b"hello").unwrap();
        ep.sender
            .send(Msg::Shm(transferer.shared_memory(&shm).unwrap()))
            .unwrap();
        assert_eq!(ep.receiver.recv().unwrap(), Msg::Blob(b"hello".to_vec()));
        assert_eq!(shm.read(5, 5).unwrap(), b"world");

        // A file the child maps read-only.
        let mut data = vec![0x11u8; 70_001];
        data[0] = 1;
        data[70_000] = 2;
        let path = temp_file("child", &data);
        let file = SharedFile::open(&path).unwrap();
        ep.sender
            .send(Msg::File(transferer.shared_file(&file).unwrap()))
            .unwrap();
        assert_eq!(
            ep.receiver.recv().unwrap(),
            Msg::Blob(vec![1, 2, (70_001 % 256) as u8])
        );
        drop(file);
        let _ = std::fs::remove_file(&path);

        // An open file the child reads and writes (a brokered handle).
        let path = temp_file("open", b"abcdefghij");
        let open = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&path)
            .unwrap();
        ep.sender
            .send(Msg::OpenFile(transferer.open_file(&open).unwrap()))
            .unwrap();
        assert_eq!(ep.receiver.recv().unwrap(), Msg::Blob(b"abc".to_vec()));
        drop(open);
        assert_eq!(std::fs::read(&path).unwrap(), b"abcXYZ");
        let _ = std::fs::remove_file(&path);

        // In-process links cannot be sent to another process.
        assert!(transferer.link(local_link().0).is_err());

        ep.sender.send(Msg::Text("exit".into())).unwrap();
        assert_eq!(
            child.wait_timeout(Some(Duration::from_secs(30))),
            Some(ChildExit::Normal)
        );
    }

    #[test]
    fn child_process_crash_and_kill() {
        let (child, _t, ep) = spawn_echo();
        ep.sender.send(Msg::Text("crash".into())).unwrap();
        assert_eq!(
            child.wait_timeout(Some(Duration::from_secs(30))),
            Some(ChildExit::Crashed(if cfg!(windows) {
                "exit code 0x3".into()
            } else {
                "exit code 3".into()
            }))
        );
        assert!(ep.receiver.recv().is_err());

        let (child, _t, ep) = spawn_echo();
        assert_eq!(child.wait_timeout(Some(Duration::from_millis(50))), None);
        child.kill();
        assert!(matches!(
            child.wait_timeout(Some(Duration::from_secs(30))),
            Some(ChildExit::Crashed(_))
        ));
        assert!(ep.receiver.recv().is_err());
    }
}
