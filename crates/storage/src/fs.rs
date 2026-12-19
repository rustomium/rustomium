//! File System Standard storage (<https://fs.spec.whatwg.org/>): the origin
//! private file system (OPFS) of each storage key, and the files and
//! directories a user picked for a site (File System Access,
//! <https://wicg.github.io/file-system-access/>). Every operation runs here,
//! in the storage service; renderers only name entries.
//!
//! **Naming entries.** A renderer names an entry by its root
//! ([`FsRoot::Private`], or [`FsRoot::Picked`] with a grant id) and the
//! names on the path below it. Both are checked against the storage key of
//! the renderer's connection: a grant belongs to the key it was made for
//! (by the browser, after the user picked a file), and an OPFS is that of
//! the key. Names on a path that a renderer could not have obtained (empty,
//! `.`, `..`, containing a separator or NUL) are protocol violations.
//!
//! **OPFS layout.** Names are case-sensitive Unicode strings, which the
//! file systems below do not all store faithfully (case-insensitive NTFS,
//! reserved device names, trailing dots). As in Chrome's obfuscated file
//! system, the tree lives in the `opfs_entries` table of the origin's
//! `site.sqlite` and file contents in `<origin dir>/opfs/<id>`; swap files
//! of writable streams are `opfs/s<n>` beside them. A move is one row
//! update (atomic), and the usage is the size of one flat directory.
//!
//! **Picked entries.** Real paths below the picked file or directory.
//! Symbolic links and reparse points are never followed (they are reported
//! as missing and left out of listings), so a picked directory cannot lead
//! outside itself; names that are not valid for the platform, and names
//! the shell would run (`.lnk`, `.url`, `.scf`, `.local`, `desktop.ini`),
//! are refused. Writes need the grant's write permission, which the browser
//! gives after asking the user.
//!
//! **Locks.** Writable streams and synchronous access handles take a lock
//! on their file (the spec's "file entry lock"): exclusive, or shared by
//! handles of the same mode. A locked entry (or a directory holding one)
//! cannot be removed or moved.
//!
//! **Synchronous access handles** (`createSyncAccessHandle()`, dedicated
//! workers): the service opens the file and, when the browser registered a
//! [`Transferer`] for the connection, hands the renderer its own handle to
//! that open file ([`Transferer::open_file`]); the worker then reads and
//! writes it directly, with no message per call. The renderer must ask for
//! capacity ([`FsOp::AccessCapacity`]) before it grows the file, which is
//! where the quota is checked; the size is measured again when the handle
//! closes. A compromised renderer can write past its capacity until then,
//! as in Chrome. Without a transferer the calls go through the service
//! ([`FsOp::AccessRead`] and friends).

use std::collections::HashMap;
use std::fs::{File, OpenOptions};
use std::io;
use std::path::{Path, PathBuf};

use rusqlite::{Connection, OptionalExtension, params};
use rustomium_ipc::os::Transferer;

use crate::protocol::{AccessMode, FsKind, FsOp, FsRoot, Reply};

pub use rustomium_ipc::os::claim_open_file;

/// Schema of the OPFS tree (a migration of `site.sqlite`). Entry 0 is the
/// root directory and has no row.
pub(crate) const MIGRATION: &str = "
CREATE TABLE opfs_entries(
    id INTEGER PRIMARY KEY,
    parent INTEGER NOT NULL,
    name TEXT NOT NULL,
    dir INTEGER NOT NULL,
    UNIQUE(parent, name)
);
";

/// Most bytes one read of an access handle returns through the service.
pub const MAX_READ: u64 = 64 * 1024 * 1024;

/// The context of a call: who asks and where the storage key's data is.
pub(crate) struct Ctx<'a> {
    /// The client (connection).
    pub client: u64,
    /// The storage key.
    pub key: &'a str,
    /// The key's directory (`None`: profile in memory).
    pub dir: Option<PathBuf>,
    /// The key's `site.sqlite`.
    pub db: &'a Connection,
    /// Bytes the key uses outside the OPFS (IndexedDB, Cache API, ...).
    pub other_usage: u64,
    /// The key's quota in bytes.
    pub quota: u64,
}

/// Why an operation failed.
#[derive(Debug)]
pub(crate) enum FsError {
    /// A `DOMException` (or `TypeError`) for the page.
    Dom(&'static str, String),
    /// The renderer sent what it could not have obtained.
    Violation(String),
}

fn dom(name: &'static str, msg: impl Into<String>) -> FsError {
    FsError::Dom(name, msg.into())
}

fn not_found() -> FsError {
    dom(
        "NotFoundError",
        "A requested file or directory could not be found at the time an operation was processed.",
    )
}

fn io_err(e: &io::Error) -> FsError {
    match e.kind() {
        io::ErrorKind::NotFound => not_found(),
        io::ErrorKind::PermissionDenied => dom("NotAllowedError", e.to_string()),
        _ => dom("InvalidStateError", e.to_string()),
    }
}

fn db_err(e: &rusqlite::Error) -> FsError {
    dom("UnknownError", e.to_string())
}

/// A grant: a file or directory the user picked for a storage key.
#[derive(Debug, Clone)]
struct Grant {
    key: String,
    path: PathBuf,
    directory: bool,
    write: bool,
}

/// Where a writable stream's data goes when it closes.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Target {
    Private(i64),
    Disk(PathBuf),
}

#[derive(Debug)]
struct Writable {
    client: u64,
    key: String,
    lock: String,
    target: Target,
    swap: PathBuf,
    file: File,
    private: bool,
    len: u64,
}

#[derive(Debug)]
struct Access {
    client: u64,
    key: String,
    lock: String,
    file: File,
    mode: AccessMode,
    capacity: u64,
}

/// A held lock: exclusive, or shared by holders of one mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LockMode {
    Exclusive,
    Shared(u8),
}

const SHARED_SILOED: u8 = 1;
const SHARED_READ_ONLY: u8 = 2;
const SHARED_UNSAFE: u8 = 3;

/// The file system state of the service.
#[derive(Default)]
pub(crate) struct FsState {
    grants: HashMap<u64, Grant>,
    writables: HashMap<u64, Writable>,
    access: HashMap<u64, Access>,
    locks: HashMap<String, (LockMode, u32)>,
    brokers: HashMap<u64, Transferer>,
    /// Cached OPFS usage per storage key.
    usage: HashMap<String, u64>,
    next: u64,
}

impl std::fmt::Debug for FsState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FsState")
            .field("grants", &self.grants.len())
            .field("writables", &self.writables.len())
            .field("access", &self.access.len())
            .finish_non_exhaustive()
    }
}

/// A resolved tree.
#[derive(Debug, Clone)]
enum Tree {
    /// An OPFS: rows in `opfs_entries`, contents in `files`.
    Private { files: PathBuf },
    /// A picked file or directory.
    Picked {
        root: PathBuf,
        directory: bool,
        write: bool,
    },
}

/// A located entry.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Node {
    Private { id: i64, dir: bool },
    Disk { path: PathBuf, dir: bool },
}

impl Node {
    fn is_dir(&self) -> bool {
        match self {
            Node::Private { dir, .. } | Node::Disk { dir, .. } => *dir,
        }
    }

    fn kind(&self) -> FsKind {
        if self.is_dir() {
            FsKind::Directory
        } else {
            FsKind::File
        }
    }
}

/// Whether `name` may appear in a path a renderer sends (the spec's valid
/// file name; renderers check it before asking, so others are violations).
/// A backslash counts as a separator on every platform, as in Chrome.
pub fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name != "."
        && name != ".."
        && !name.contains('/')
        && !name.contains('\0')
        && !name.contains('\\')
        && name.len() <= crate::protocol::MAX_NAME
}

/// Whether `name` may be created or opened below a picked directory: valid
/// on this platform and not a file the shell would run or obey.
pub fn picked_name_ok(name: &str) -> bool {
    if !valid_name(name) {
        return false;
    }
    let lower = name.to_ascii_lowercase();
    if [".lnk", ".url", ".scf", ".local"]
        .iter()
        .any(|e| lower.ends_with(e))
        || lower == "desktop.ini"
    {
        return false;
    }
    if cfg!(windows) {
        if name
            .chars()
            .any(|c| (c as u32) < 0x20 || "<>:\"|?*\\".contains(c))
            || name.ends_with('.')
            || name.ends_with(' ')
        {
            return false;
        }
        let stem = lower.split('.').next().unwrap_or("").trim_end();
        let reserved = matches!(stem, "con" | "prn" | "aux" | "nul" | "conin$" | "conout$")
            || ((stem.starts_with("com") || stem.starts_with("lpt"))
                && stem.len() == 4
                && stem.as_bytes()[3].is_ascii_digit());
        if reserved {
            return false;
        }
    }
    true
}

fn check_path(path: &[String]) -> Result<(), FsError> {
    if path.iter().all(|n| valid_name(n)) {
        Ok(())
    } else {
        Err(FsError::Violation("invalid entry path".into()))
    }
}

fn check_new_name(name: &str) -> Result<(), FsError> {
    if valid_name(name) {
        Ok(())
    } else {
        Err(dom("TypeError", format!("Name is not allowed: {name:?}.")))
    }
}

/// Size of a file, 0 if it cannot be read.
fn file_len(p: &Path) -> u64 {
    std::fs::metadata(p).map(|m| m.len()).unwrap_or(0)
}

fn modified_ms(p: &Path) -> i64 {
    std::fs::metadata(p)
        .ok()
        .and_then(|m| m.modified().ok())
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map_or(0, |d| d.as_millis() as i64)
}

/// The entry at `p`, not following links (`None`: missing, a link, or
/// neither file nor directory).
fn disk_node(p: &Path) -> Option<Node> {
    let m = std::fs::symlink_metadata(p).ok()?;
    let t = m.file_type();
    if t.is_symlink() || is_reparse_point(&m) {
        return None;
    }
    if t.is_dir() {
        Some(Node::Disk {
            path: p.to_path_buf(),
            dir: true,
        })
    } else if t.is_file() {
        Some(Node::Disk {
            path: p.to_path_buf(),
            dir: false,
        })
    } else {
        None
    }
}

#[cfg(windows)]
fn is_reparse_point(m: &std::fs::Metadata) -> bool {
    use std::os::windows::fs::MetadataExt;
    // FILE_ATTRIBUTE_REPARSE_POINT: junctions and other reparse points.
    m.file_attributes() & 0x400 != 0
}

#[cfg(not(windows))]
fn is_reparse_point(_m: &std::fs::Metadata) -> bool {
    false
}

/// Reads up to `len` bytes at `at`.
pub fn read_at(f: &File, at: u64, len: usize) -> io::Result<Vec<u8>> {
    let mut buf = vec![0u8; len];
    let mut done = 0;
    while done < len {
        let n = pread(f, &mut buf[done..], at + done as u64)?;
        if n == 0 {
            break;
        }
        done += n;
    }
    buf.truncate(done);
    Ok(buf)
}

/// Writes all of `data` at `at`.
pub fn write_at(f: &File, at: u64, data: &[u8]) -> io::Result<()> {
    let mut done = 0;
    while done < data.len() {
        let n = pwrite(f, &data[done..], at + done as u64)?;
        if n == 0 {
            return Err(io::Error::new(io::ErrorKind::WriteZero, "short write"));
        }
        done += n;
    }
    Ok(())
}

#[cfg(unix)]
fn pread(f: &File, buf: &mut [u8], at: u64) -> io::Result<usize> {
    std::os::unix::fs::FileExt::read_at(f, buf, at)
}

#[cfg(unix)]
fn pwrite(f: &File, buf: &[u8], at: u64) -> io::Result<usize> {
    std::os::unix::fs::FileExt::write_at(f, buf, at)
}

#[cfg(windows)]
fn pread(f: &File, buf: &mut [u8], at: u64) -> io::Result<usize> {
    match std::os::windows::fs::FileExt::seek_read(f, buf, at) {
        // Reading at or past the end.
        Err(e) if e.raw_os_error() == Some(38) => Ok(0),
        r => r,
    }
}

#[cfg(windows)]
fn pwrite(f: &File, buf: &[u8], at: u64) -> io::Result<usize> {
    std::os::windows::fs::FileExt::seek_write(f, buf, at)
}

/// Writes `data` at `at` of a file of length `len`, zero-filling a gap.
fn write_extending(f: &File, len: u64, at: u64, data: &[u8]) -> io::Result<u64> {
    if at > len {
        f.set_len(at)?;
    }
    write_at(f, at, data)?;
    Ok(len.max(at + data.len() as u64))
}

impl FsState {
    /// Lets the service hand open files to client `client`'s process.
    pub(crate) fn set_broker(&mut self, client: u64, transferer: Transferer) {
        self.brokers.insert(client, transferer);
    }

    fn id(&mut self) -> u64 {
        self.next += 1;
        self.next
    }

    /// The OPFS usage of storage key `key` stored in `dir`.
    pub(crate) fn usage_of(&mut self, key: &str, dir: Option<&Path>) -> u64 {
        if let Some(u) = self.usage.get(key) {
            return *u;
        }
        let Some(dir) = dir else { return 0 };
        let total = std::fs::read_dir(dir.join("opfs"))
            .map(|d| {
                d.flatten()
                    .filter_map(|e| e.metadata().ok())
                    .filter(std::fs::Metadata::is_file)
                    .map(|m| m.len())
                    .sum()
            })
            .unwrap_or(0);
        self.usage.insert(key.to_owned(), total);
        total
    }

    fn invalidate(&mut self, key: &str) {
        self.usage.remove(key);
    }

    /// Bytes still available to `ctx`'s key.
    fn available(&mut self, ctx: &Ctx<'_>) -> u64 {
        let used = self.usage_of(ctx.key, ctx.dir.as_deref());
        ctx.quota
            .saturating_sub(ctx.other_usage)
            .saturating_sub(used)
    }

    fn quota_error() -> FsError {
        dom("QuotaExceededError", "The storage quota was exceeded.")
    }

    /// Forgets a client: aborts its writable streams and closes its access
    /// handles.
    pub(crate) fn remove_client(&mut self, client: u64) {
        let writables: Vec<u64> = self
            .writables
            .iter()
            .filter(|(_, w)| w.client == client)
            .map(|(k, _)| *k)
            .collect();
        for id in writables {
            self.drop_writable(id);
        }
        let access: Vec<u64> = self
            .access
            .iter()
            .filter(|(_, a)| a.client == client)
            .map(|(k, _)| *k)
            .collect();
        for id in access {
            self.drop_access(id);
        }
        self.brokers.remove(&client);
    }

    /// Forgets storage key `key` (its data is being deleted): its streams,
    /// handles and grants.
    pub(crate) fn clear_key(&mut self, key: &str) {
        let writables: Vec<u64> = self
            .writables
            .iter()
            .filter(|(_, w)| w.key == key)
            .map(|(k, _)| *k)
            .collect();
        for id in writables {
            self.drop_writable(id);
        }
        let access: Vec<u64> = self
            .access
            .iter()
            .filter(|(_, a)| a.key == key)
            .map(|(k, _)| *k)
            .collect();
        for id in access {
            self.drop_access(id);
        }
        self.grants.retain(|_, g| g.key != key);
        self.usage.remove(key);
    }

    fn drop_writable(&mut self, id: u64) {
        if let Some(w) = self.writables.remove(&id) {
            self.unlock(&w.lock);
            drop(w.file);
            let _ = std::fs::remove_file(&w.swap);
            if w.private {
                self.invalidate(&w.key);
            }
        }
    }

    fn drop_access(&mut self, id: u64) {
        if let Some(a) = self.access.remove(&id) {
            self.unlock(&a.lock);
            self.invalidate(&a.key);
        }
    }

    fn lock(&mut self, key: String, mode: LockMode) -> Result<String, FsError> {
        match self.locks.get_mut(&key) {
            None => {
                self.locks.insert(key.clone(), (mode, 1));
                Ok(key)
            }
            Some((held, n)) if *held == mode && mode != LockMode::Exclusive => {
                *n += 1;
                Ok(key)
            }
            Some(_) => Err(dom(
                "NoModificationAllowedError",
                "The file is locked by another writable stream or access handle.",
            )),
        }
    }

    fn unlock(&mut self, key: &str) {
        if let Some((_, n)) = self.locks.get_mut(key) {
            *n -= 1;
            if *n == 0 {
                self.locks.remove(key);
            }
        }
    }

    fn locked(&self, key: &str) -> bool {
        self.locks.contains_key(key)
    }

    // ------------------------------------------------------------ grants

    /// Browser: grants storage key `key` access to `path` (made canonical).
    pub(crate) fn grant(
        &mut self,
        key: &str,
        path: &Path,
        directory: bool,
        write: bool,
    ) -> Result<u64, String> {
        let path = std::fs::canonicalize(path).map_err(|e| e.to_string())?;
        match disk_node(&path) {
            Some(n) if n.is_dir() == directory => {}
            Some(_) => return Err("the entry has another kind".into()),
            None => return Err("not found".into()),
        }
        // The same file or directory granted again keeps its id (handles
        // to it compare equal and share the permission).
        if let Some((id, g)) = self
            .grants
            .iter_mut()
            .find(|(_, g)| g.key == key && g.path == path && g.directory == directory)
        {
            g.write |= write;
            return Ok(*id);
        }
        let id = self.id();
        self.grants.insert(
            id,
            Grant {
                key: key.to_owned(),
                path,
                directory,
                write,
            },
        );
        Ok(id)
    }

    /// Browser: gives or takes back a grant's write permission.
    pub(crate) fn set_write(&mut self, key: &str, grant: u64, write: bool) -> bool {
        match self.grants.get_mut(&grant) {
            Some(g) if g.key == key => {
                g.write = write;
                true
            }
            _ => false,
        }
    }

    /// Browser: the path of a grant (for the permission prompt).
    pub(crate) fn grant_path(&self, key: &str, grant: u64) -> Option<(PathBuf, bool)> {
        self.grants
            .get(&grant)
            .filter(|g| g.key == key)
            .map(|g| (g.path.clone(), g.directory))
    }

    // ------------------------------------------------------------ trees

    fn tree(&self, ctx: &Ctx<'_>, root: FsRoot) -> Result<Tree, FsError> {
        match root {
            FsRoot::Private => {
                let dir = ctx.dir.as_ref().ok_or_else(|| {
                    dom(
                        "SecurityError",
                        "The origin private file system is not available in private windows.",
                    )
                })?;
                Ok(Tree::Private {
                    files: dir.join("opfs"),
                })
            }
            FsRoot::Picked(id) => {
                let g = self
                    .grants
                    .get(&id)
                    .filter(|g| g.key == ctx.key)
                    .ok_or_else(|| {
                        dom("NotAllowedError", "Access to this file was not granted.")
                    })?;
                Ok(Tree::Picked {
                    root: g.path.clone(),
                    directory: g.directory,
                    write: g.write,
                })
            }
        }
    }

    fn need_write(tree: &Tree) -> Result<(), FsError> {
        match tree {
            Tree::Picked { write: false, .. } => Err(dom(
                "NotAllowedError",
                "The user did not allow changes to this file or directory.",
            )),
            _ => Ok(()),
        }
    }

    fn lock_key(ctx: &Ctx<'_>, node: &Node) -> String {
        match node {
            Node::Private { id, .. } => format!("p|{}|{id}", ctx.key),
            Node::Disk { path, .. } => format!("d|{}", path.display()),
        }
    }

    /// The entry a path names (every step a directory but the last).
    fn walk(ctx: &Ctx<'_>, tree: &Tree, path: &[String]) -> Result<Node, FsError> {
        check_path(path)?;
        match tree {
            Tree::Private { .. } => {
                let mut node = Node::Private { id: 0, dir: true };
                for name in path {
                    let Node::Private { id, dir: true } = node else {
                        return Err(not_found());
                    };
                    node = Self::private_child(ctx.db, id, name)?.ok_or_else(not_found)?;
                }
                Ok(node)
            }
            Tree::Picked {
                root, directory, ..
            } => {
                if !directory && !path.is_empty() {
                    return Err(not_found());
                }
                let mut node = disk_node(root).ok_or_else(not_found)?;
                if node.is_dir() != *directory {
                    return Err(not_found());
                }
                for name in path {
                    let Node::Disk { path: p, dir: true } = node else {
                        return Err(not_found());
                    };
                    if !picked_name_ok(name) {
                        return Err(not_found());
                    }
                    node = disk_node(&p.join(name)).ok_or_else(not_found)?;
                }
                Ok(node)
            }
        }
    }

    /// [`Self::walk`] to an entry of `kind`.
    fn locate(ctx: &Ctx<'_>, tree: &Tree, path: &[String], kind: FsKind) -> Result<Node, FsError> {
        let node = Self::walk(ctx, tree, path)?;
        if node.kind() == kind {
            Ok(node)
        } else {
            Err(not_found())
        }
    }

    fn private_child(db: &Connection, parent: i64, name: &str) -> Result<Option<Node>, FsError> {
        db.query_row(
            "SELECT id, dir FROM opfs_entries WHERE parent = ?1 AND name = ?2",
            params![parent, name],
            |r| {
                Ok(Node::Private {
                    id: r.get(0)?,
                    dir: r.get::<_, i64>(1)? != 0,
                })
            },
        )
        .optional()
        .map_err(|e| db_err(&e))
    }

    fn child(ctx: &Ctx<'_>, dir: &Node, name: &str) -> Result<Option<Node>, FsError> {
        match dir {
            Node::Private { id, .. } => Self::private_child(ctx.db, *id, name),
            Node::Disk { path, .. } => Ok(disk_node(&path.join(name))),
        }
    }

    fn data_path(tree: &Tree, node: &Node) -> PathBuf {
        match (tree, node) {
            (Tree::Private { files }, Node::Private { id, .. }) => files.join(id.to_string()),
            (_, Node::Disk { path, .. }) => path.clone(),
            (Tree::Picked { root, .. }, Node::Private { .. }) => root.clone(),
        }
    }

    /// Lock keys of the entry and everything below it.
    fn subtree_locks(&self, ctx: &Ctx<'_>, node: &Node) -> Result<bool, FsError> {
        match node {
            Node::Private { id, dir } => {
                if self.locked(&Self::lock_key(ctx, node)) {
                    return Ok(true);
                }
                if !dir {
                    return Ok(false);
                }
                for (cid, cdir) in Self::private_descendants(ctx.db, *id)? {
                    let n = Node::Private { id: cid, dir: cdir };
                    if self.locked(&Self::lock_key(ctx, &n)) {
                        return Ok(true);
                    }
                }
                Ok(false)
            }
            Node::Disk { path, .. } => {
                let key = format!("d|{}", path.display());
                let below = format!("{key}{}", std::path::MAIN_SEPARATOR);
                Ok(self
                    .locks
                    .keys()
                    .any(|k| *k == key || k.starts_with(&below)))
            }
        }
    }

    fn private_descendants(db: &Connection, id: i64) -> Result<Vec<(i64, bool)>, FsError> {
        let mut st = db
            .prepare(
                "WITH RECURSIVE sub(id, dir) AS (
                    SELECT id, dir FROM opfs_entries WHERE parent = ?1
                    UNION ALL
                    SELECT e.id, e.dir FROM opfs_entries e JOIN sub ON e.parent = sub.id
                 ) SELECT id, dir FROM sub",
            )
            .map_err(|e| db_err(&e))?;
        let rows = st
            .query_map([id], |r| Ok((r.get(0)?, r.get::<_, i64>(1)? != 0)))
            .map_err(|e| db_err(&e))?;
        rows.collect::<rusqlite::Result<Vec<_>>>()
            .map_err(|e| db_err(&e))
    }

    fn has_children(ctx: &Ctx<'_>, node: &Node) -> Result<bool, FsError> {
        match node {
            Node::Private { id, .. } => ctx
                .db
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM opfs_entries WHERE parent = ?1)",
                    [id],
                    |r| r.get::<_, bool>(0),
                )
                .map_err(|e| db_err(&e)),
            Node::Disk { path, .. } => std::fs::read_dir(path)
                .map(|mut d| d.next().is_some())
                .map_err(|e| io_err(&e)),
        }
    }

    fn create(
        ctx: &Ctx<'_>,
        tree: &Tree,
        dir: &Node,
        name: &str,
        kind: FsKind,
    ) -> Result<(), FsError> {
        match (tree, dir) {
            (Tree::Private { files }, Node::Private { id, .. }) => {
                std::fs::create_dir_all(files).map_err(|e| io_err(&e))?;
                ctx.db
                    .execute(
                        "INSERT INTO opfs_entries(parent, name, dir) VALUES (?1, ?2, ?3)",
                        params![id, name, kind == FsKind::Directory],
                    )
                    .map_err(|e| db_err(&e))?;
                if kind == FsKind::File {
                    let new = ctx.db.last_insert_rowid();
                    if let Err(e) = File::create(files.join(new.to_string())) {
                        let _ = ctx
                            .db
                            .execute("DELETE FROM opfs_entries WHERE id = ?1", [new]);
                        return Err(io_err(&e));
                    }
                }
                Ok(())
            }
            (_, Node::Disk { path, .. }) => {
                let p = path.join(name);
                let r = match kind {
                    FsKind::File => OpenOptions::new()
                        .write(true)
                        .create_new(true)
                        .open(&p)
                        .map(drop),
                    FsKind::Directory => std::fs::create_dir(&p),
                };
                r.map_err(|e| io_err(&e))
            }
            _ => Err(not_found()),
        }
    }

    /// Removes `node` (and what is below it).
    fn delete(&mut self, ctx: &Ctx<'_>, tree: &Tree, node: &Node) -> Result<(), FsError> {
        match (tree, node) {
            (Tree::Private { files }, Node::Private { id, dir }) => {
                let mut ids = vec![(*id, *dir)];
                if *dir {
                    ids.extend(Self::private_descendants(ctx.db, *id)?);
                }
                let tx = ctx.db.unchecked_transaction().map_err(|e| db_err(&e))?;
                for (i, _) in &ids {
                    tx.execute("DELETE FROM opfs_entries WHERE id = ?1", [i])
                        .map_err(|e| db_err(&e))?;
                }
                tx.commit().map_err(|e| db_err(&e))?;
                for (i, d) in ids {
                    if !d {
                        let _ = std::fs::remove_file(files.join(i.to_string()));
                    }
                }
                self.invalidate(ctx.key);
                Ok(())
            }
            (_, Node::Disk { path, dir }) => if *dir {
                std::fs::remove_dir_all(path)
            } else {
                std::fs::remove_file(path)
            }
            .map_err(|e| io_err(&e)),
            _ => Err(not_found()),
        }
    }

    fn list(ctx: &Ctx<'_>, node: &Node) -> Result<Vec<(String, FsKind)>, FsError> {
        let mut out: Vec<(String, FsKind)> = match node {
            Node::Private { id, .. } => {
                let mut st = ctx
                    .db
                    .prepare("SELECT name, dir FROM opfs_entries WHERE parent = ?1")
                    .map_err(|e| db_err(&e))?;
                let rows = st
                    .query_map([id], |r| {
                        Ok((
                            r.get::<_, String>(0)?,
                            if r.get::<_, i64>(1)? != 0 {
                                FsKind::Directory
                            } else {
                                FsKind::File
                            },
                        ))
                    })
                    .map_err(|e| db_err(&e))?;
                rows.collect::<rusqlite::Result<Vec<_>>>()
                    .map_err(|e| db_err(&e))?
            }
            Node::Disk { path, .. } => std::fs::read_dir(path)
                .map_err(|e| io_err(&e))?
                .flatten()
                .filter_map(|e| {
                    let name = e.file_name().into_string().ok()?;
                    if !picked_name_ok(&name) || name.ends_with(".crswap") {
                        return None;
                    }
                    let n = disk_node(&e.path())?;
                    Some((name, n.kind()))
                })
                .collect(),
        };
        out.sort();
        Ok(out)
    }

    // ------------------------------------------------------------ calls

    /// Runs `op` for `ctx`.
    pub(crate) fn call(&mut self, ctx: &Ctx<'_>, op: FsOp) -> Result<Reply, FsError> {
        match op {
            FsOp::Resolve { root, path, kind } => {
                let tree = self.tree(ctx, root)?;
                Self::locate(ctx, &tree, &path, kind)?;
                Ok(Reply::Ok)
            }
            FsOp::Child {
                root,
                path,
                name,
                kind,
                create,
            } => {
                let tree = self.tree(ctx, root)?;
                let dir = Self::locate(ctx, &tree, &path, FsKind::Directory)?;
                check_new_name(&name)?;
                if matches!(tree, Tree::Picked { .. }) && !picked_name_ok(&name) {
                    return Err(dom("TypeError", format!("Name is not allowed: {name:?}.")));
                }
                match Self::child(ctx, &dir, &name)? {
                    Some(n) if n.kind() == kind => Ok(Reply::Ok),
                    Some(_) => Err(dom(
                        "TypeMismatchError",
                        "The path supplied exists, but was not an entry of requested type.",
                    )),
                    None if create => {
                        Self::need_write(&tree)?;
                        Self::create(ctx, &tree, &dir, &name, kind)?;
                        Ok(Reply::Ok)
                    }
                    None => Err(not_found()),
                }
            }
            FsOp::Remove {
                root,
                path,
                name,
                recursive,
            } => {
                let tree = self.tree(ctx, root)?;
                let node = match &name {
                    Some(name) => {
                        let dir = Self::locate(ctx, &tree, &path, FsKind::Directory)?;
                        check_new_name(name)?;
                        Self::child(ctx, &dir, name)?.ok_or_else(not_found)?
                    }
                    None => Self::walk(ctx, &tree, &path)?,
                };
                Self::need_write(&tree)?;
                // Locks first (as Chrome), then emptiness; the root of the
                // origin private file system is cleared either way.
                if self.subtree_locks(ctx, &node)? {
                    return Err(dom(
                        "NoModificationAllowedError",
                        "The entry is locked by a writable stream or access handle.",
                    ));
                }
                let private_root =
                    name.is_none() && path.is_empty() && matches!(node, Node::Private { .. });
                if node.is_dir() && !recursive && !private_root && Self::has_children(ctx, &node)? {
                    return Err(dom(
                        "InvalidModificationError",
                        "The directory is not empty; remove it with { recursive: true }.",
                    ));
                }
                if name.is_none() && path.is_empty() {
                    // The root of a tree: its contents go, it stays (OPFS)
                    // or the picked entry itself goes.
                    if let Node::Private { .. } = node {
                        for (child, _) in Self::list(ctx, &node)? {
                            if let Some(c) = Self::child(ctx, &node, &child)? {
                                self.delete(ctx, &tree, &c)?;
                            }
                        }
                        return Ok(Reply::Ok);
                    }
                }
                self.delete(ctx, &tree, &node)?;
                Ok(Reply::Ok)
            }
            FsOp::List { root, path } => {
                let tree = self.tree(ctx, root)?;
                let dir = Self::locate(ctx, &tree, &path, FsKind::Directory)?;
                Ok(Reply::FsEntries(Self::list(ctx, &dir)?))
            }
            FsOp::Move {
                root,
                path,
                kind,
                to,
                name,
            } => self.move_entry(ctx, root, &path, kind, to, &name),
            FsOp::Read { root, path } => {
                let tree = self.tree(ctx, root)?;
                let node = Self::locate(ctx, &tree, &path, FsKind::File)?;
                let p = Self::data_path(&tree, &node);
                let data = std::fs::read(&p).map_err(|e| io_err(&e))?;
                if data.len() > crate::protocol::MAX_BLOB {
                    return Err(dom("NotReadableError", "The file is too large to read."));
                }
                Ok(Reply::FsFile {
                    data,
                    modified_ms: modified_ms(&p),
                })
            }
            FsOp::SameEntry {
                root,
                path,
                other_root,
                other_path,
            } => {
                let a = self
                    .tree(ctx, root)
                    .and_then(|t| Self::walk(ctx, &t, &path).map(|n| (t, n)));
                let b = self
                    .tree(ctx, other_root)
                    .and_then(|t| Self::walk(ctx, &t, &other_path).map(|n| (t, n)));
                let same = match (a, b) {
                    (Ok((ta, na)), Ok((tb, nb))) => {
                        matches!(ta, Tree::Private { .. }) == matches!(tb, Tree::Private { .. })
                            && na == nb
                    }
                    // Missing entries: the same if named the same way.
                    (Err(FsError::Violation(v)), _) | (_, Err(FsError::Violation(v))) => {
                        return Err(FsError::Violation(v));
                    }
                    _ => root == other_root && path == other_path,
                };
                Ok(Reply::Bool(same))
            }
            FsOp::Permission { root, write } => Ok(Reply::Value(Some(
                match root {
                    FsRoot::Private => "granted",
                    FsRoot::Picked(id) => match self.grants.get(&id).filter(|g| g.key == ctx.key) {
                        Some(g) if g.write || !write => "granted",
                        Some(_) => "prompt",
                        None => "denied",
                    },
                }
                .to_owned(),
            ))),
            FsOp::OpenWritable {
                root,
                path,
                keep,
                exclusive,
            } => self.open_writable(ctx, root, &path, keep, exclusive),
            FsOp::WritableWrite { id, at, data } => {
                let w = self.writable(ctx, id)?;
                let (len, private) = (w.len, w.private);
                let end = at.saturating_add(data.len() as u64);
                if private && end > len && end - len > self.available(ctx) {
                    return Err(Self::quota_error());
                }
                let w = self.writable(ctx, id)?;
                let new_len = write_extending(&w.file, len, at, &data).map_err(|e| io_err(&e))?;
                w.len = new_len;
                if private && let Some(u) = self.usage.get_mut(ctx.key) {
                    *u += new_len - len;
                }
                Ok(Reply::Ok)
            }
            FsOp::WritableTruncate { id, size } => {
                let w = self.writable(ctx, id)?;
                let (len, private) = (w.len, w.private);
                if private && size > len && size - len > self.available(ctx) {
                    return Err(Self::quota_error());
                }
                let w = self.writable(ctx, id)?;
                w.file.set_len(size).map_err(|e| io_err(&e))?;
                w.len = size;
                if private {
                    self.invalidate(ctx.key);
                }
                Ok(Reply::Ok)
            }
            FsOp::WritableClose { id, commit } => {
                self.writable(ctx, id)?;
                let w = self.writables.remove(&id).ok_or_else(not_found)?;
                self.unlock(&w.lock);
                if w.private {
                    self.invalidate(ctx.key);
                }
                let Writable {
                    file,
                    swap,
                    target,
                    private,
                    ..
                } = w;
                if let Err(e) = file.sync_all() {
                    let _ = std::fs::remove_file(&swap);
                    return Err(io_err(&e));
                }
                drop(file);
                if !commit {
                    let _ = std::fs::remove_file(&swap);
                    return Ok(Reply::Ok);
                }
                let dest = match &target {
                    Target::Private(tid) => {
                        let exists: bool = ctx
                            .db
                            .query_row(
                                "SELECT EXISTS(SELECT 1 FROM opfs_entries WHERE id = ?1 AND dir = 0)",
                                [tid],
                                |r| r.get(0),
                            )
                            .unwrap_or(false);
                        let files = swap.parent().map(Path::to_path_buf).unwrap_or_default();
                        exists.then(|| files.join(tid.to_string()))
                    }
                    Target::Disk(p) => disk_node(p).filter(|n| !n.is_dir()).map(|_| p.clone()),
                };
                let Some(dest) = dest else {
                    let _ = std::fs::remove_file(&swap);
                    return Err(not_found());
                };
                if let Err(e) = std::fs::rename(&swap, &dest) {
                    let _ = std::fs::remove_file(&swap);
                    return Err(io_err(&e));
                }
                if private {
                    self.invalidate(ctx.key);
                }
                Ok(Reply::Ok)
            }
            FsOp::OpenAccess { root, path, mode } => self.open_access(ctx, root, &path, mode),
            FsOp::AccessRead { id, at, len } => {
                let a = self.access(ctx, id)?;
                let data =
                    read_at(&a.file, at, len.min(MAX_READ) as usize).map_err(|e| io_err(&e))?;
                Ok(Reply::Bytes(data))
            }
            FsOp::AccessWrite { id, at, data } => {
                let a = self.access_writable(ctx, id)?;
                let len = a.file.metadata().map_err(|e| io_err(&e))?.len();
                let end = at.saturating_add(data.len() as u64);
                if end > len && end - len > self.available(ctx) {
                    return Err(Self::quota_error());
                }
                let a = self.access(ctx, id)?;
                let new_len = write_extending(&a.file, len, at, &data).map_err(|e| io_err(&e))?;
                if let Some(u) = self.usage.get_mut(ctx.key) {
                    *u += new_len - len;
                }
                Ok(Reply::Count(data.len() as u64))
            }
            FsOp::AccessTruncate { id, size } => {
                let a = self.access_writable(ctx, id)?;
                let len = a.file.metadata().map_err(|e| io_err(&e))?.len();
                if size > len && size - len > self.available(ctx) {
                    return Err(Self::quota_error());
                }
                let a = self.access(ctx, id)?;
                a.file.set_len(size).map_err(|e| io_err(&e))?;
                self.invalidate(ctx.key);
                Ok(Reply::Ok)
            }
            FsOp::AccessFlush { id } => {
                let a = self.access_writable(ctx, id)?;
                a.file.sync_data().map_err(|e| io_err(&e))?;
                Ok(Reply::Ok)
            }
            FsOp::AccessSize { id } => {
                let a = self.access(ctx, id)?;
                Ok(Reply::Count(
                    a.file.metadata().map_err(|e| io_err(&e))?.len(),
                ))
            }
            FsOp::AccessCapacity { id, size } => {
                let a = self.access_writable(ctx, id)?;
                let (capacity, len) =
                    (a.capacity, a.file.metadata().map_err(|e| io_err(&e))?.len());
                if size <= capacity {
                    return Ok(Reply::Count(capacity));
                }
                // The file's current size is in the usage already.
                self.invalidate(ctx.key);
                let available = self.available(ctx);
                let base = capacity.max(len);
                if size - base > available {
                    return Err(Self::quota_error());
                }
                // Room to grow without asking again each time.
                let slack = (size / 2).clamp(1 << 20, 64 << 20);
                let granted = size
                    .saturating_add(slack)
                    .min(base.saturating_add(available))
                    .max(size);
                self.access(ctx, id)?.capacity = granted;
                Ok(Reply::Count(granted))
            }
            FsOp::AccessClose { id } => {
                self.access(ctx, id)?;
                self.drop_access(id);
                Ok(Reply::Ok)
            }
        }
    }

    fn writable(&mut self, ctx: &Ctx<'_>, id: u64) -> Result<&mut Writable, FsError> {
        match self.writables.get_mut(&id) {
            Some(w) if w.client == ctx.client && w.key == ctx.key => Ok(w),
            Some(_) => Err(FsError::Violation(
                "writable stream of another client".into(),
            )),
            None => Err(dom("InvalidStateError", "The stream is closed.")),
        }
    }

    fn access(&mut self, ctx: &Ctx<'_>, id: u64) -> Result<&mut Access, FsError> {
        match self.access.get_mut(&id) {
            Some(a) if a.client == ctx.client && a.key == ctx.key => Ok(a),
            Some(_) => Err(FsError::Violation("access handle of another client".into())),
            None => Err(dom("InvalidStateError", "The access handle is closed.")),
        }
    }

    fn access_writable(&mut self, ctx: &Ctx<'_>, id: u64) -> Result<&mut Access, FsError> {
        let a = self.access(ctx, id)?;
        if a.mode == AccessMode::ReadOnly {
            return Err(dom(
                "NoModificationAllowedError",
                "The access handle was opened read-only.",
            ));
        }
        Ok(a)
    }

    fn open_writable(
        &mut self,
        ctx: &Ctx<'_>,
        root: FsRoot,
        path: &[String],
        keep: bool,
        exclusive: bool,
    ) -> Result<Reply, FsError> {
        let tree = self.tree(ctx, root)?;
        let node = Self::locate(ctx, &tree, path, FsKind::File)?;
        Self::need_write(&tree)?;
        let data = Self::data_path(&tree, &node);
        let private = matches!(tree, Tree::Private { .. });
        let len = if keep { file_len(&data) } else { 0 };
        if private && len > self.available(ctx) {
            return Err(Self::quota_error());
        }
        let lock = self.lock(
            Self::lock_key(ctx, &node),
            if exclusive {
                LockMode::Exclusive
            } else {
                LockMode::Shared(SHARED_SILOED)
            },
        )?;
        let id = self.id();
        let swap = match &tree {
            Tree::Private { files } => files.join(format!("s{id}")),
            Tree::Picked { .. } => {
                let name = data
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_default();
                let mut n = 0;
                loop {
                    let candidate = data.with_file_name(if n == 0 {
                        format!("{name}.crswap")
                    } else {
                        format!("{name}.{n}.crswap")
                    });
                    if std::fs::symlink_metadata(&candidate).is_err() {
                        break candidate;
                    }
                    n += 1;
                }
            }
        };
        let opened = (|| {
            let file = OpenOptions::new()
                .read(true)
                .write(true)
                .create_new(true)
                .open(&swap)?;
            if keep {
                let mut src = File::open(&data)?;
                let mut dst = &file;
                io::copy(&mut src, &mut dst)?;
            }
            Ok::<File, io::Error>(file)
        })();
        let file = match opened {
            Ok(f) => f,
            Err(e) => {
                let _ = std::fs::remove_file(&swap);
                self.unlock(&lock);
                return Err(io_err(&e));
            }
        };
        let target = match &node {
            Node::Private { id, .. } => Target::Private(*id),
            Node::Disk { path, .. } => Target::Disk(path.clone()),
        };
        if private && let Some(u) = self.usage.get_mut(ctx.key) {
            *u += len;
        }
        self.writables.insert(
            id,
            Writable {
                client: ctx.client,
                key: ctx.key.to_owned(),
                lock,
                target,
                swap,
                file,
                private,
                len,
            },
        );
        Ok(Reply::FsStream { id, size: len })
    }

    fn open_access(
        &mut self,
        ctx: &Ctx<'_>,
        root: FsRoot,
        path: &[String],
        mode: AccessMode,
    ) -> Result<Reply, FsError> {
        let tree = self.tree(ctx, root)?;
        if !matches!(tree, Tree::Private { .. }) {
            return Err(dom(
                "InvalidStateError",
                "Synchronous access handles are only available in the origin private file system.",
            ));
        }
        let node = Self::locate(ctx, &tree, path, FsKind::File)?;
        let data = Self::data_path(&tree, &node);
        let lock = self.lock(
            Self::lock_key(ctx, &node),
            match mode {
                AccessMode::ReadWrite => LockMode::Exclusive,
                AccessMode::ReadOnly => LockMode::Shared(SHARED_READ_ONLY),
                AccessMode::ReadWriteUnsafe => LockMode::Shared(SHARED_UNSAFE),
            },
        )?;
        let file = OpenOptions::new()
            .read(true)
            .write(mode != AccessMode::ReadOnly)
            .create(mode != AccessMode::ReadOnly)
            .truncate(false)
            .open(&data);
        let file = match file {
            Ok(f) => f,
            Err(e) => {
                self.unlock(&lock);
                return Err(io_err(&e));
            }
        };
        let size = file.metadata().map(|m| m.len()).unwrap_or(0);
        let id = self.id();
        let token = self
            .brokers
            .get(&ctx.client)
            .and_then(|t| t.open_file(&file).ok());
        self.access.insert(
            id,
            Access {
                client: ctx.client,
                key: ctx.key.to_owned(),
                lock,
                file,
                mode,
                capacity: size,
            },
        );
        Ok(Reply::FsAccess {
            id,
            size,
            file: token,
        })
    }

    fn move_entry(
        &mut self,
        ctx: &Ctx<'_>,
        root: FsRoot,
        path: &[String],
        kind: FsKind,
        to: Option<(FsRoot, Vec<String>)>,
        name: &str,
    ) -> Result<Reply, FsError> {
        let tree = self.tree(ctx, root)?;
        let node = Self::locate(ctx, &tree, path, kind)?;
        check_new_name(name)?;
        if matches!(tree, Tree::Picked { .. }) && !picked_name_ok(name) {
            return Err(dom("TypeError", format!("Name is not allowed: {name:?}.")));
        }
        if path.is_empty() {
            return Err(dom(
                "InvalidModificationError",
                "The root of a file system cannot be moved.",
            ));
        }
        let dest_path: Vec<String> = match &to {
            Some((r, p)) => {
                if *r != root {
                    return Err(dom(
                        "InvalidModificationError",
                        "Entries cannot be moved to another file system.",
                    ));
                }
                p.clone()
            }
            None => path[..path.len() - 1].to_vec(),
        };
        let dest_dir = Self::locate(ctx, &tree, &dest_path, FsKind::Directory)?;
        Self::need_write(&tree)?;
        // A directory cannot move into itself or below.
        if node.is_dir() && dest_path.len() >= path.len() && dest_path[..path.len()] == *path {
            return Err(dom(
                "InvalidModificationError",
                "A directory cannot be moved into itself.",
            ));
        }
        if self.subtree_locks(ctx, &node)? {
            return Err(dom(
                "NoModificationAllowedError",
                "The entry is locked by a writable stream or access handle.",
            ));
        }
        let existing = Self::child(ctx, &dest_dir, name)?;
        if let Some(e) = &existing {
            if *e == node {
                return Ok(Reply::Ok);
            }
            if e.is_dir() || node.is_dir() {
                return Err(dom(
                    "InvalidModificationError",
                    "An entry with that name exists.",
                ));
            }
            if self.subtree_locks(ctx, e)? {
                return Err(dom(
                    "NoModificationAllowedError",
                    "The destination is locked by a writable stream or access handle.",
                ));
            }
        }
        match (&node, &dest_dir) {
            (Node::Private { id, .. }, Node::Private { id: parent, .. }) => {
                if let Some(e) = &existing {
                    self.delete(ctx, &tree, e)?;
                }
                ctx.db
                    .execute(
                        "UPDATE opfs_entries SET parent = ?1, name = ?2 WHERE id = ?3",
                        params![parent, name, id],
                    )
                    .map_err(|e| db_err(&e))?;
                Ok(Reply::Ok)
            }
            (Node::Disk { path: from, .. }, Node::Disk { path: dir, .. }) => {
                std::fs::rename(from, dir.join(name)).map_err(|e| io_err(&e))?;
                Ok(Reply::Ok)
            }
            _ => Err(not_found()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(v: &[&str]) -> Vec<String> {
        v.iter().map(|x| (*x).to_owned()).collect()
    }

    struct Env {
        dir: PathBuf,
        db: Connection,
        fs: FsState,
    }

    impl Env {
        fn new(name: &str) -> Env {
            let dir = crate::test_dir(name);
            let db =
                crate::db::open(Some(&dir.join("site.sqlite")), crate::site::MIGRATIONS).unwrap();
            Env {
                dir,
                db,
                fs: FsState::default(),
            }
        }

        fn call(&mut self, op: FsOp) -> Result<Reply, FsError> {
            let ctx = Ctx {
                client: 1,
                key: "https://a.test",
                dir: Some(self.dir.clone()),
                db: &self.db,
                other_usage: 0,
                quota: 1 << 30,
            };
            self.fs.call(&ctx, op)
        }
    }

    fn mk<'a>(dir: &Path, db: &'a Connection, client: u64, quota: u64) -> Ctx<'a> {
        Ctx {
            client,
            key: "https://a.test",
            dir: Some(dir.to_path_buf()),
            db,
            other_usage: 0,
            quota,
        }
    }

    fn err_name(r: Result<Reply, FsError>) -> String {
        match r {
            Err(FsError::Dom(n, _)) => n.to_owned(),
            Err(FsError::Violation(v)) => format!("violation: {v}"),
            Ok(r) => format!("ok: {r:?}"),
        }
    }

    fn child(path: &[&str], name: &str, kind: FsKind, create: bool) -> FsOp {
        FsOp::Child {
            root: FsRoot::Private,
            path: s(path),
            name: name.into(),
            kind,
            create,
        }
    }

    #[test]
    fn names_are_checked() {
        assert!(valid_name("a b.txt"));
        assert!(valid_name("Ünïcode"));
        for bad in ["", ".", "..", "a/b", "a\0b"] {
            assert!(!valid_name(bad), "{bad:?}");
        }
        assert!(!valid_name("a\\b"), "a backslash is a separator everywhere");
        assert!(!picked_name_ok("evil.LNK"));
        assert!(!picked_name_ok("Desktop.ini"));
        assert!(picked_name_ok("notes.txt"));
        if cfg!(windows) {
            for bad in ["con", "NUL.txt", "com1", "a:b", "trailing.", "q?"] {
                assert!(!picked_name_ok(bad), "{bad:?}");
            }
        }
    }

    #[test]
    fn opfs_tree_create_list_remove_and_move() {
        let mut e = Env::new("fs-tree");
        assert_eq!(
            err_name(e.call(child(&[], "Dir", FsKind::Directory, false))),
            "NotFoundError"
        );
        e.call(child(&[], "Dir", FsKind::Directory, true)).unwrap();
        // Case-sensitive names, even on a case-insensitive disk.
        e.call(child(&["Dir"], "a.txt", FsKind::File, true))
            .unwrap();
        e.call(child(&["Dir"], "A.TXT", FsKind::File, true))
            .unwrap();
        e.call(child(&["Dir"], "con", FsKind::File, true)).unwrap();
        assert_eq!(
            err_name(e.call(child(&["Dir"], "a.txt", FsKind::Directory, false))),
            "TypeMismatchError"
        );
        assert_eq!(
            err_name(e.call(child(&["Dir"], "..", FsKind::File, true))),
            "TypeError"
        );
        // A path a renderer could not have made.
        assert!(err_name(e.call(child(&[".."], "x", FsKind::File, true))).starts_with("violation"));
        let list = e
            .call(FsOp::List {
                root: FsRoot::Private,
                path: s(&["Dir"]),
            })
            .unwrap();
        assert_eq!(
            list,
            Reply::FsEntries(vec![
                ("A.TXT".into(), FsKind::File),
                ("a.txt".into(), FsKind::File),
                ("con".into(), FsKind::File),
            ])
        );
        // Non-recursive removal of a non-empty directory fails.
        let rm = |name: &str, recursive| FsOp::Remove {
            root: FsRoot::Private,
            path: vec![],
            name: Some(name.into()),
            recursive,
        };
        assert_eq!(
            err_name(e.call(rm("Dir", false))),
            "InvalidModificationError"
        );
        // Move (rename) a file, then into a new directory.
        e.call(FsOp::Move {
            root: FsRoot::Private,
            path: s(&["Dir", "a.txt"]),
            kind: FsKind::File,
            to: None,
            name: "b.txt".into(),
        })
        .unwrap();
        e.call(child(&[], "Other", FsKind::Directory, true))
            .unwrap();
        e.call(FsOp::Move {
            root: FsRoot::Private,
            path: s(&["Dir", "b.txt"]),
            kind: FsKind::File,
            to: Some((FsRoot::Private, s(&["Other"]))),
            name: "c.txt".into(),
        })
        .unwrap();
        e.call(FsOp::Resolve {
            root: FsRoot::Private,
            path: s(&["Other", "c.txt"]),
            kind: FsKind::File,
        })
        .unwrap();
        // A directory cannot move below itself.
        assert_eq!(
            err_name(e.call(FsOp::Move {
                root: FsRoot::Private,
                path: s(&["Dir"]),
                kind: FsKind::Directory,
                to: Some((FsRoot::Private, s(&["Dir"]))),
                name: "x".into(),
            })),
            "InvalidModificationError"
        );
        e.call(rm("Dir", true)).unwrap();
        assert_eq!(
            err_name(e.call(FsOp::Resolve {
                root: FsRoot::Private,
                path: s(&["Dir", "A.TXT"]),
                kind: FsKind::File,
            })),
            "NotFoundError"
        );
        // Only `Other/c.txt`'s data file is left.
        let files: Vec<_> = std::fs::read_dir(e.dir.join("opfs")).unwrap().collect();
        assert_eq!(files.len(), 1);
    }

    #[test]
    fn writable_streams_are_siloed_and_locked() {
        let mut e = Env::new("fs-writable");
        e.call(child(&[], "f", FsKind::File, true)).unwrap();
        let open = |keep, exclusive| FsOp::OpenWritable {
            root: FsRoot::Private,
            path: s(&["f"]),
            keep,
            exclusive,
        };
        let Reply::FsStream { id: w1, .. } = e.call(open(false, false)).unwrap() else {
            panic!()
        };
        let Reply::FsStream { id: w2, .. } = e.call(open(true, false)).unwrap() else {
            panic!()
        };
        // An exclusive stream or an access handle conflicts.
        assert_eq!(
            err_name(e.call(open(false, true))),
            "NoModificationAllowedError"
        );
        assert_eq!(
            err_name(e.call(FsOp::OpenAccess {
                root: FsRoot::Private,
                path: s(&["f"]),
                mode: AccessMode::ReadWrite,
            })),
            "NoModificationAllowedError"
        );
        e.call(FsOp::WritableWrite {
            id: w1,
            at: 2,
            data: b"hi".to_vec(),
        })
        .unwrap();
        // Nothing shows before close.
        let read = |e: &mut Env| match e
            .call(FsOp::Read {
                root: FsRoot::Private,
                path: s(&["f"]),
            })
            .unwrap()
        {
            Reply::FsFile { data, .. } => data,
            r => panic!("{r:?}"),
        };
        assert_eq!(read(&mut e), b"");
        // A locked file cannot be removed.
        assert_eq!(
            err_name(e.call(FsOp::Remove {
                root: FsRoot::Private,
                path: vec![],
                name: Some("f".into()),
                recursive: false,
            })),
            "NoModificationAllowedError"
        );
        e.call(FsOp::WritableClose {
            id: w1,
            commit: true,
        })
        .unwrap();
        assert_eq!(read(&mut e), b"\0\0hi");
        e.call(FsOp::WritableClose {
            id: w2,
            commit: false,
        })
        .unwrap();
        assert_eq!(read(&mut e), b"\0\0hi");
        // Another client cannot use a stream it does not own.
        let Reply::FsStream { id: w3, .. } = e.call(open(true, true)).unwrap() else {
            panic!()
        };
        let ctx = mk(&e.dir, &e.db, 2, 1 << 30);
        assert!(matches!(
            e.fs.call(
                &ctx,
                FsOp::WritableClose {
                    id: w3,
                    commit: true
                }
            ),
            Err(FsError::Violation(_))
        ));
        // A removed client's streams are aborted (lock released, swap gone).
        e.fs.remove_client(1);
        assert!(e.fs.locks.is_empty());
        let names: Vec<String> = std::fs::read_dir(e.dir.join("opfs"))
            .unwrap()
            .flatten()
            .map(|d| d.file_name().to_string_lossy().into_owned())
            .collect();
        assert!(names.iter().all(|n| !n.starts_with('s')), "{names:?}");
    }

    #[test]
    fn quota_is_enforced_for_streams_and_access_handles() {
        let mut e = Env::new("fs-quota");
        e.call(child(&[], "f", FsKind::File, true)).unwrap();
        let ctx = mk(&e.dir, &e.db, 1, 1000);
        let Reply::FsStream { id: w, .. } =
            e.fs.call(
                &ctx,
                FsOp::OpenWritable {
                    root: FsRoot::Private,
                    path: s(&["f"]),
                    keep: false,
                    exclusive: false,
                },
            )
            .unwrap()
        else {
            panic!()
        };
        e.fs.call(
            &ctx,
            FsOp::WritableWrite {
                id: w,
                at: 0,
                data: vec![1; 900],
            },
        )
        .unwrap();
        assert_eq!(
            err_name(e.fs.call(
                &ctx,
                FsOp::WritableWrite {
                    id: w,
                    at: 900,
                    data: vec![1; 200],
                },
            )),
            "QuotaExceededError"
        );
        e.fs.call(
            &ctx,
            FsOp::WritableClose {
                id: w,
                commit: true,
            },
        )
        .unwrap();
        assert_eq!(e.fs.usage_of(ctx.key, Some(&e.dir)), 900);
        let Reply::FsAccess { id, size, file } =
            e.fs.call(
                &ctx,
                FsOp::OpenAccess {
                    root: FsRoot::Private,
                    path: s(&["f"]),
                    mode: AccessMode::ReadWrite,
                },
            )
            .unwrap()
        else {
            panic!()
        };
        assert_eq!(size, 900);
        assert!(file.is_none(), "no broker for this client");
        assert_eq!(
            err_name(e.fs.call(&ctx, FsOp::AccessCapacity { id, size: 2000 })),
            "QuotaExceededError"
        );
        assert_eq!(
            e.fs.call(&ctx, FsOp::AccessCapacity { id, size: 950 })
                .unwrap(),
            Reply::Count(1000)
        );
        assert_eq!(
            err_name(e.fs.call(&ctx, FsOp::AccessTruncate { id, size: 1001 })),
            "QuotaExceededError"
        );
        e.fs.call(&ctx, FsOp::AccessClose { id }).unwrap();
    }

    #[test]
    fn access_handles_through_the_service_and_brokered() {
        let mut e = Env::new("fs-access");
        e.call(child(&[], "f", FsKind::File, true)).unwrap();
        e.fs.set_broker(1, Transferer::local());
        let Reply::FsAccess { id, file, .. } = e
            .call(FsOp::OpenAccess {
                root: FsRoot::Private,
                path: s(&["f"]),
                mode: AccessMode::ReadWrite,
            })
            .unwrap()
        else {
            panic!()
        };
        // The brokered handle writes the same file.
        let f = rustomium_ipc::os::claim_open_file(file.expect("brokered")).unwrap();
        write_at(&f, 0, b"abc").unwrap();
        assert_eq!(
            e.call(FsOp::AccessRead { id, at: 1, len: 10 }).unwrap(),
            Reply::Bytes(b"bc".to_vec())
        );
        e.call(FsOp::AccessWrite {
            id,
            at: 5,
            data: b"z".to_vec(),
        })
        .unwrap();
        assert_eq!(read_at(&f, 0, 10).unwrap(), b"abc\0\0z");
        assert_eq!(e.call(FsOp::AccessSize { id }).unwrap(), Reply::Count(6));
        // A second read-write handle conflicts; read-only handles share.
        let open = |mode| FsOp::OpenAccess {
            root: FsRoot::Private,
            path: s(&["f"]),
            mode,
        };
        assert_eq!(
            err_name(e.call(open(AccessMode::ReadOnly))),
            "NoModificationAllowedError"
        );
        e.call(FsOp::AccessClose { id }).unwrap();
        let Reply::FsAccess { id: r1, .. } = e.call(open(AccessMode::ReadOnly)).unwrap() else {
            panic!()
        };
        let Reply::FsAccess { id: r2, .. } = e.call(open(AccessMode::ReadOnly)).unwrap() else {
            panic!()
        };
        assert_eq!(
            err_name(e.call(FsOp::AccessWrite {
                id: r1,
                at: 0,
                data: vec![1],
            })),
            "NoModificationAllowedError"
        );
        e.call(FsOp::AccessClose { id: r1 }).unwrap();
        e.call(FsOp::AccessClose { id: r2 }).unwrap();
        assert_eq!(
            err_name(e.call(FsOp::AccessSize { id: r2 })),
            "InvalidStateError"
        );
    }

    #[test]
    fn picked_directories_stay_inside_and_need_write_permission() {
        let mut e = Env::new("fs-picked");
        let picked = e.dir.join("picked");
        std::fs::create_dir_all(picked.join("sub")).unwrap();
        std::fs::write(picked.join("sub").join("x.txt"), b"x").unwrap();
        std::fs::write(e.dir.join("outside.txt"), b"secret").unwrap();
        let g = e.fs.grant("https://a.test", &picked, true, false).unwrap();
        // The same directory again: the same grant.
        assert_eq!(
            e.fs.grant("https://a.test", &picked, true, false).unwrap(),
            g
        );
        let root = FsRoot::Picked(g);
        // Another key cannot use the grant.
        let other = Ctx {
            key: "https://b.test",
            ..mk(&e.dir, &e.db, 1, 1 << 30)
        };
        assert_eq!(
            err_name(e.fs.call(&other, FsOp::List { root, path: vec![] })),
            "NotAllowedError"
        );
        assert_eq!(
            e.call(FsOp::List {
                root,
                path: s(&["sub"])
            })
            .unwrap(),
            Reply::FsEntries(vec![("x.txt".into(), FsKind::File)])
        );
        // `..` is a violation, not a way out.
        assert!(
            err_name(e.call(FsOp::Read {
                root,
                path: s(&["..", "outside.txt"])
            }))
            .starts_with("violation")
        );
        // Writing needs the write permission.
        assert_eq!(
            err_name(e.call(FsOp::Child {
                root,
                path: vec![],
                name: "new.txt".into(),
                kind: FsKind::File,
                create: true,
            })),
            "NotAllowedError"
        );
        assert_eq!(
            e.call(FsOp::Permission { root, write: true }).unwrap(),
            Reply::Value(Some("prompt".into()))
        );
        assert!(e.fs.set_write("https://a.test", g, true));
        e.call(FsOp::Child {
            root,
            path: vec![],
            name: "new.txt".into(),
            kind: FsKind::File,
            create: true,
        })
        .unwrap();
        assert_eq!(
            err_name(e.call(FsOp::Child {
                root,
                path: vec![],
                name: "run.lnk".into(),
                kind: FsKind::File,
                create: true,
            })),
            "TypeError"
        );
        // A stream writes through a swap file next to the target.
        let Reply::FsStream { id: w, .. } = e
            .call(FsOp::OpenWritable {
                root,
                path: s(&["new.txt"]),
                keep: false,
                exclusive: false,
            })
            .unwrap()
        else {
            panic!()
        };
        assert!(picked.join("new.txt.crswap").exists());
        // Swap files are not listed.
        let Reply::FsEntries(list) = e.call(FsOp::List { root, path: vec![] }).unwrap() else {
            panic!()
        };
        assert_eq!(list.len(), 2, "{list:?}");
        e.call(FsOp::WritableWrite {
            id: w,
            at: 0,
            data: b"hello".to_vec(),
        })
        .unwrap();
        e.call(FsOp::WritableClose {
            id: w,
            commit: true,
        })
        .unwrap();
        assert_eq!(std::fs::read(picked.join("new.txt")).unwrap(), b"hello");
        assert!(!picked.join("new.txt.crswap").exists());
        // Synchronous access handles are OPFS-only.
        assert_eq!(
            err_name(e.call(FsOp::OpenAccess {
                root,
                path: s(&["new.txt"]),
                mode: AccessMode::ReadWrite,
            })),
            "InvalidStateError"
        );
        // Clearing the key forgets the grant.
        e.fs.clear_key("https://a.test");
        assert_eq!(
            err_name(e.call(FsOp::List { root, path: vec![] })),
            "NotAllowedError"
        );
    }

    #[cfg(unix)]
    #[test]
    fn symbolic_links_are_not_followed() {
        let mut e = Env::new("fs-links");
        let picked = e.dir.join("picked");
        std::fs::create_dir_all(&picked).unwrap();
        std::fs::write(e.dir.join("outside.txt"), b"secret").unwrap();
        std::os::unix::fs::symlink(e.dir.join("outside.txt"), picked.join("link.txt")).unwrap();
        let g = e.fs.grant("https://a.test", &picked, true, true).unwrap();
        let root = FsRoot::Picked(g);
        assert_eq!(
            e.call(FsOp::List { root, path: vec![] }).unwrap(),
            Reply::FsEntries(vec![])
        );
        assert_eq!(
            err_name(e.call(FsOp::Read {
                root,
                path: s(&["link.txt"])
            })),
            "NotFoundError"
        );
    }
}
