//! Profile directories, portable mode, private profiles and the profile
//! lock.
//!
//! | How | Directory |
//! |---|---|
//! | `--profile <dir>` | `<dir>` |
//! | portable (a `portable` file next to the executable) | `<exe dir>/Data` |
//! | Windows | `%LOCALAPPDATA%\rustOmium\User Data\Default` |
//! | Linux and others | `$XDG_DATA_HOME/rustomium/default` (`~/.local/share/...`) |
//! | macOS | `~/Library/Application Support/rustOmium/Default` |
//! | `--incognito` | none: everything in memory |
//!
//! [`DATA_DIR_ENV`] (`RUSTOMIUM_DATA_DIR=<dir>`) replaces the platform
//! default by `<dir>/User Data/Default`; the browser also keeps its other
//! per-user files there instead of `%LOCALAPPDATA%\rustOmium` (logs, the
//! GPU crash guard's status). Test and benchmark harnesses set it to a
//! scratch directory so that they never touch the user's profile or GPU
//! status.
//!
//! Layout: `Preferences` (JSON), `History.sqlite`, `Bookmarks.sqlite`,
//! `Cookies.sqlite` + `Cookies.key`, `Session.log`, `Site Storage/<origin>/`
//! and `lockfile` (+ `lockfile.pid`).
//!
//! **Lock.** A running browser holds an OS lock on `<profile>/lockfile`
//! for its whole life (released by the OS even after a crash). A second
//! instance finds it taken and reports the process id from
//! `lockfile.pid`.

use std::fs::File;
use std::io::Write;
use std::path::{Path, PathBuf};

/// Name of the marker file that turns on portable mode.
pub const PORTABLE_MARKER: &str = "portable";

/// Where a profile lives.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Profile {
    /// The directory; `None` for a private (in-memory) profile.
    pub dir: Option<PathBuf>,
    /// The default profile directory, read for preferences by private
    /// sessions (they use the user's search engine but never write).
    pub base: Option<PathBuf>,
    /// Portable mode.
    pub portable: bool,
}

impl Profile {
    /// Whether this is a private profile.
    pub fn is_private(&self) -> bool {
        self.dir.is_none()
    }

    /// A file of the profile (`None` for private profiles).
    pub fn file(&self, name: &str) -> Option<PathBuf> {
        self.dir.as_ref().map(|d| d.join(name))
    }
}

/// The environment variable naming a directory that replaces the browser's
/// per-user data directory (`%LOCALAPPDATA%\rustOmium` on Windows): the
/// default profile, logs and the GPU crash guard's status go there. Empty
/// means unset.
pub const DATA_DIR_ENV: &str = "RUSTOMIUM_DATA_DIR";

/// The directory [`DATA_DIR_ENV`] names, if set.
pub fn data_dir_override() -> Option<PathBuf> {
    std::env::var_os(DATA_DIR_ENV)
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
}

/// The platform's default profile directory (under [`DATA_DIR_ENV`] if
/// set).
pub fn default_dir() -> Option<PathBuf> {
    let env = |k: &str| {
        std::env::var_os(k)
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
    };
    if let Some(dir) = data_dir_override() {
        return Some(dir.join("User Data").join("Default"));
    }
    if cfg!(windows) {
        env("LOCALAPPDATA").map(|d| d.join("rustOmium").join("User Data").join("Default"))
    } else if cfg!(target_os = "macos") {
        env("HOME").map(|h| {
            h.join("Library")
                .join("Application Support")
                .join("rustOmium")
                .join("Default")
        })
    } else {
        env("XDG_DATA_HOME")
            .or_else(|| env("HOME").map(|h| h.join(".local").join("share")))
            .map(|d| d.join("rustomium").join("default"))
    }
}

/// The portable profile directory if `exe_dir` holds the portable marker.
pub fn portable_dir(exe_dir: &Path) -> Option<PathBuf> {
    exe_dir
        .join(PORTABLE_MARKER)
        .is_file()
        .then(|| exe_dir.join("Data"))
}

/// Chooses the profile: `explicit` (`--profile`), else portable mode,
/// else the platform default. `incognito` keeps the choice only as the
/// base for preferences.
pub fn resolve(explicit: Option<PathBuf>, incognito: bool, exe_dir: Option<&Path>) -> Profile {
    let portable = exe_dir.and_then(portable_dir);
    let is_portable = explicit.is_none() && portable.is_some();
    let dir = explicit.or(portable).or_else(default_dir);
    if incognito {
        Profile {
            dir: None,
            base: dir,
            portable: is_portable,
        }
    } else {
        Profile {
            dir: dir.clone(),
            base: dir,
            portable: is_portable,
        }
    }
}

/// Holds a profile for this process.
#[derive(Debug)]
pub struct ProfileLock {
    _file: File,
}

/// Why a profile could not be locked.
#[derive(Debug)]
pub enum LockError {
    /// Another browser process uses it (its pid, if known).
    InUse(Option<u32>),
    /// The directory cannot be used.
    Io(std::io::Error),
}

impl std::fmt::Display for LockError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            LockError::InUse(Some(pid)) => {
                write!(
                    f,
                    "the profile is in use by another rustOmium process (pid {pid})"
                )
            }
            LockError::InUse(None) => {
                write!(f, "the profile is in use by another rustOmium process")
            }
            LockError::Io(e) => write!(f, "cannot use the profile directory: {e}"),
        }
    }
}

impl ProfileLock {
    /// Locks `dir` (creating it).
    pub fn acquire(dir: &Path) -> Result<ProfileLock, LockError> {
        std::fs::create_dir_all(dir).map_err(LockError::Io)?;
        let file = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(dir.join("lockfile"))
            .map_err(LockError::Io)?;
        match file.try_lock() {
            Ok(()) => {}
            Err(std::fs::TryLockError::WouldBlock) => {
                let pid = std::fs::read_to_string(dir.join("lockfile.pid"))
                    .ok()
                    .and_then(|s| s.trim().parse().ok());
                return Err(LockError::InUse(pid));
            }
            Err(std::fs::TryLockError::Error(e)) => return Err(LockError::Io(e)),
        }
        if let Ok(mut f) = File::create(dir.join("lockfile.pid")) {
            let _ = write!(f, "{}", std::process::id());
        }
        Ok(ProfileLock { _file: file })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolution_order() {
        let dir = crate::test_dir("profile");
        let exe = dir.join("app");
        std::fs::create_dir_all(&exe).unwrap();
        let explicit = dir.join("mine");
        let p = resolve(Some(explicit.clone()), false, Some(&exe));
        assert_eq!(p.dir.as_deref(), Some(explicit.as_path()));
        assert!(!p.portable);
        std::fs::write(exe.join(PORTABLE_MARKER), "").unwrap();
        let p = resolve(None, false, Some(&exe));
        assert_eq!(p.dir, Some(exe.join("Data")));
        assert!(p.portable);
        let p = resolve(None, true, Some(&exe));
        assert!(p.is_private());
        assert_eq!(p.base, Some(exe.join("Data")));
    }

    #[test]
    fn second_lock_fails() {
        let dir = crate::test_dir("lock");
        let first = ProfileLock::acquire(&dir).unwrap();
        match ProfileLock::acquire(&dir) {
            Err(LockError::InUse(pid)) => assert_eq!(pid, Some(std::process::id())),
            other => panic!("expected InUse, got {other:?}"),
        }
        drop(first);
        assert!(ProfileLock::acquire(&dir).is_ok());
    }
}
