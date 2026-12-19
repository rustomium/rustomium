//! File System Access pickers (`showOpenFilePicker()`,
//! `showSaveFilePicker()`, `showDirectoryPicker()`): the native dialog on
//! a thread of its own, the check of what the user picked against the
//! places pages may not get (as Chrome: system directories, the profile,
//! the home directory itself) and the grants in the storage service.
//! Renderers only ever get grant ids; every operation on a picked entry
//! goes through the storage service, which keeps it inside the picked
//! path (`rustomium_storage::fs`).
//!
//! Headless and test runs pick without a dialog: `RUSTOMIUM_FILE_CHOOSER`
//! (see [`crate::page_requests`]).

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::sync::{Mutex, PoisonError};

use rustomium_renderer::Waker;
use rustomium_storage::StorageHandle;
use rustomium_storage::protocol::{Call, PickKind, PickRequest, PickedEntry, Reply};

/// A finished picker: tab, request id, the request and the picked paths
/// (empty: canceled).
pub(crate) type PickerResult = (u64, u64, PickRequest, Vec<PathBuf>);

static RESULTS: Mutex<Option<(mpsc::Sender<PickerResult>, mpsc::Receiver<PickerResult>)>> =
    Mutex::new(None);

/// The last directory of each picker id per origin (this session).
static LAST_DIRS: Mutex<Option<HashMap<(String, String), PathBuf>>> = Mutex::new(None);

fn sender() -> mpsc::Sender<PickerResult> {
    let mut r = RESULTS.lock().unwrap_or_else(PoisonError::into_inner);
    r.get_or_insert_with(mpsc::channel).0.clone()
}

/// The pickers that finished since the last call.
pub(crate) fn finished_pickers() -> Vec<PickerResult> {
    let r = RESULTS.lock().unwrap_or_else(PoisonError::into_inner);
    match r.as_ref() {
        Some((_, rx)) => rx.try_iter().collect(),
        None => Vec::new(),
    }
}

/// The entries granted, or a `DOMException` name and message.
pub(crate) type PickOutcome = Result<Vec<PickedEntry>, (String, String)>;

/// `AbortError` (the user canceled).
pub(crate) fn aborted() -> (String, String) {
    ("AbortError".into(), "The user aborted a request.".into())
}

/// A well-known directory (`startIn`).
fn well_known(name: &str) -> Option<PathBuf> {
    let home = home_dir()?;
    #[cfg(windows)]
    {
        let sub = match name {
            "desktop" => "Desktop",
            "documents" => "Documents",
            "downloads" => return rustomium_sandbox::known_folders::downloads(),
            "music" => "Music",
            "pictures" => "Pictures",
            "videos" => "Videos",
            _ => return None,
        };
        Some(home.join(sub))
    }
    #[cfg(not(windows))]
    {
        let sub = match name {
            "desktop" => "Desktop",
            "documents" => "Documents",
            "downloads" => return rustomium_sandbox::known_folders::downloads(),
            "music" => "Music",
            "pictures" => "Pictures",
            "videos" if cfg!(target_os = "macos") => "Movies",
            "videos" => "Videos",
            _ => return None,
        };
        Some(home.join(sub))
    }
}

fn home_dir() -> Option<PathBuf> {
    let var = if cfg!(windows) { "USERPROFILE" } else { "HOME" };
    std::env::var_os(var)
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
}

/// Where the dialog starts: the handle's directory, the well-known one,
/// or where this picker id was last.
pub(crate) fn start_dir(request: &PickRequest, storage: Option<&StorageHandle>) -> Option<PathBuf> {
    if let (Some((grant, path)), Some(storage)) = (&request.start_in_entry, storage)
        && let Reply::Value(Some(base)) = storage.call(Call::FsGrantPath {
            origin: request.origin.clone(),
            grant: *grant,
        })
    {
        let mut dir = PathBuf::from(base);
        for name in path {
            // Names the service would accept (no separators, no `..`).
            if !rustomium_storage::fs::valid_name(name) {
                return None;
            }
            dir.push(name);
        }
        if dir.is_file() {
            dir.pop();
        }
        return dir.is_dir().then_some(dir);
    }
    if !request.start_in.is_empty() {
        return well_known(&request.start_in).filter(|d| d.is_dir());
    }
    let dirs = LAST_DIRS.lock().unwrap_or_else(PoisonError::into_inner);
    dirs.as_ref()
        .and_then(|m| m.get(&(request.origin.clone(), request.id.clone())))
        .filter(|d| d.is_dir())
        .cloned()
}

fn remember_dir(request: &PickRequest, picked: &Path) {
    let dir = if picked.is_dir() && request.kind == PickKind::Directory {
        picked.to_path_buf()
    } else {
        match picked.parent() {
            Some(p) => p.to_path_buf(),
            None => return,
        }
    };
    LAST_DIRS
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .get_or_insert_with(HashMap::new)
        .insert((request.origin.clone(), request.id.clone()), dir);
}

/// Shows the picker for request `id` of tab `tab` on a thread of its own;
/// the result arrives through [`finished_pickers`] and `waker` wakes the
/// event loop.
pub(crate) fn spawn_picker(
    tab: u64,
    id: u64,
    request: PickRequest,
    start: Option<PathBuf>,
    parent: Option<rfd::FileDialog>,
    waker: Waker,
) {
    let tx = sender();
    let _ = std::thread::Builder::new()
        .name("rustomium-file-picker".into())
        .spawn(move || {
            let paths = match crate::page_requests::test_choice() {
                Some(p) => p,
                None => show_dialog(&request, start, parent.unwrap_or_default()),
            };
            let _ = tx.send((tab, id, request, paths));
            waker();
        });
}

fn show_dialog(
    request: &PickRequest,
    start: Option<PathBuf>,
    mut dialog: rfd::FileDialog,
) -> Vec<PathBuf> {
    if let Some(dir) = start {
        dialog = dialog.set_directory(dir);
    }
    if request.kind != PickKind::Directory {
        for (description, accept) in &request.types {
            let exts = crate::page_requests::accept_extensions(&accept.join(","));
            if exts.is_empty() {
                continue;
            }
            let refs: Vec<&str> = exts.iter().map(String::as_str).collect();
            let name = if description.trim().is_empty() {
                exts.iter()
                    .map(|e| format!("*.{e}"))
                    .collect::<Vec<_>>()
                    .join(", ")
            } else {
                description.chars().take(100).collect()
            };
            dialog = dialog.add_filter(name, &refs);
        }
        if request.accept_all {
            dialog = dialog.add_filter("All files", &["*"]);
        }
    }
    match &request.kind {
        PickKind::Open { multiple: true } => dialog.pick_files().unwrap_or_default(),
        PickKind::Open { multiple: false } => dialog.pick_file().into_iter().collect(),
        PickKind::Save(name) => {
            let name: String = name
                .chars()
                .filter(|c| !matches!(c, '/' | '\\' | '\0'))
                .take(255)
                .collect();
            if !name.is_empty() {
                dialog = dialog.set_file_name(name);
            }
            dialog.save_file().into_iter().collect()
        }
        PickKind::Directory => dialog.pick_folder().into_iter().collect(),
    }
}

/// How a blocked place is blocked.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Block {
    /// The directory and everything in it.
    All,
    /// The directory itself (its children are fine).
    Itself,
}

/// The places pages may not get (Chrome's list, adapted): the profile,
/// system and program directories, application data, credentials in the
/// home directory, and the home directory and file system roots
/// themselves.
fn blocked_places() -> Vec<(PathBuf, Block)> {
    let mut out = Vec::new();
    if let Some(p) = crate::profile::persistent_dir() {
        out.push((p, Block::All));
    }
    if let Some(home) = home_dir() {
        for d in [
            ".ssh",
            ".gnupg",
            ".aws",
            ".kube",
            ".docker",
            ".config",
            ".local/share/keyrings",
        ] {
            out.push((home.join(d), Block::All));
        }
        if cfg!(target_os = "macos") {
            out.push((home.join("Library"), Block::All));
        }
        out.push((home, Block::Itself));
    }
    let var = |name: &str| {
        std::env::var_os(name)
            .map(PathBuf::from)
            .filter(|p| p.is_absolute())
    };
    if cfg!(windows) {
        for v in [
            "WINDIR",
            "SystemRoot",
            "ProgramFiles",
            "ProgramFiles(x86)",
            "ProgramW6432",
            "ProgramData",
            "APPDATA",
            "LOCALAPPDATA",
        ] {
            if let Some(p) = var(v) {
                out.push((p, Block::All));
            }
        }
        // Drive roots.
        for letter in b'A'..=b'Z' {
            let root = PathBuf::from(format!("{}:\\", letter as char));
            out.push((root, Block::Itself));
        }
    } else {
        out.push((PathBuf::from("/"), Block::Itself));
        for d in [
            "/bin",
            "/boot",
            "/dev",
            "/etc",
            "/lib",
            "/lib32",
            "/lib64",
            "/libx32",
            "/proc",
            "/run",
            "/sbin",
            "/sys",
            "/usr",
            "/var",
            "/private/etc",
            "/private/var",
            "/System",
            "/Library",
            "/Applications",
        ] {
            out.push((PathBuf::from(d), Block::All));
        }
    }
    out
}

/// Whether a page may get `path` (canonical, symbolic links resolved).
#[cfg(test)]
fn blocked(path: &Path) -> bool {
    let Ok(path) = std::fs::canonicalize(path) else {
        return true;
    };
    blocked_in(&path, &blocked_places())
}

fn blocked_in(path: &Path, places: &[(PathBuf, Block)]) -> bool {
    places.iter().any(|(place, how)| {
        let place = std::fs::canonicalize(place).unwrap_or_else(|_| place.clone());
        path == place || (*how == Block::All && path.starts_with(&place))
    })
}

/// Grants what the user picked for `request` (on the UI thread, after
/// [`finished_pickers`]): `Err` with a `DOMException` name and message
/// when canceled or refused. A blocked place yields `Err` and the reason
/// for the user (`Ok(None)` in the second member: no reason to show).
pub(crate) fn grant_picked(
    storage: Option<&StorageHandle>,
    request: &PickRequest,
    paths: &[PathBuf],
) -> (PickOutcome, Option<String>) {
    let Some(storage) = storage else {
        return (Err(aborted()), None);
    };
    if paths.is_empty() {
        return (Err(aborted()), None);
    }
    let directory = request.kind == PickKind::Directory;
    let save = matches!(request.kind, PickKind::Save(_));
    let mut entries = Vec::new();
    for path in paths {
        // What the path names once symbolic links are resolved (a new
        // file: in its canonical directory).
        let target = if path.exists() {
            std::fs::canonicalize(path).ok()
        } else if save {
            path.parent()
                .and_then(|p| std::fs::canonicalize(p).ok())
                .zip(path.file_name())
                .map(|(dir, name)| dir.join(name))
        } else {
            None
        };
        if target.is_none_or(|t| blocked_in(&t, &blocked_places())) {
            let what = if directory { "folder" } else { "file" };
            return (
                Err(aborted()),
                Some(format!(
                    "This {what} can't be opened by the site because it contains system files or your profile"
                )),
            );
        }
        if save && !path.exists() {
            // The new file (empty); an existing one keeps its contents
            // until the page writes.
            if let Err(e) = std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(path)
            {
                return (Err(("NotAllowedError".into(), e.to_string())), None);
            }
        }
        let name = path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        if !rustomium_storage::fs::picked_name_ok(&name) {
            return (
                Err(aborted()),
                Some(format!("The site can't open \"{name}\"")),
            );
        }
        let reply = storage.call(Call::FsGrant {
            origin: request.origin.clone(),
            path: path.to_string_lossy().into_owned(),
            directory,
            write: save,
        });
        let Reply::Count(grant) = reply else {
            return (Err(aborted()), None);
        };
        remember_dir(request, path);
        entries.push(PickedEntry {
            grant,
            name,
            directory,
        });
    }
    (Ok(entries), None)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn blocked_places_block_their_contents_or_themselves() {
        let base = std::env::temp_dir().join(format!("rustomium-picker-{}", std::process::id()));
        let all = base.join("profile");
        let itself = base.join("home");
        std::fs::create_dir_all(all.join("sub")).unwrap();
        std::fs::create_dir_all(itself.join("docs")).unwrap();
        let places = [
            (std::fs::canonicalize(&all).unwrap(), Block::All),
            (std::fs::canonicalize(&itself).unwrap(), Block::Itself),
        ];
        let c = |p: &Path| std::fs::canonicalize(p).unwrap();
        assert!(blocked_in(&c(&all), &places));
        assert!(blocked_in(&c(&all.join("sub")), &places));
        assert!(blocked_in(&c(&itself), &places));
        assert!(!blocked_in(&c(&itself.join("docs")), &places));
        assert!(!blocked_in(&c(&base), &places));
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn system_and_profile_places_are_blocked() {
        if cfg!(windows) {
            if let Some(w) = std::env::var_os("WINDIR") {
                assert!(blocked(Path::new(&w)));
                assert!(blocked(&Path::new(&w).join("System32")));
            }
            assert!(blocked(Path::new("C:\\")));
        } else {
            assert!(blocked(Path::new("/")));
            assert!(blocked(Path::new("/etc")));
        }
        if let Some(home) = home_dir() {
            assert!(blocked(&home));
        }
        // A file that does not exist cannot be checked: blocked.
        assert!(blocked(Path::new("/no/such/file/anywhere")));
    }
}
