//! Installed font files shared between processes.
//!
//! A renderer process draws system fonts from files it maps from the
//! system font directories. Instead of copying those files (often several
//! megabytes each) to the browser with every renderer's first frames, the
//! renderer names the file and the browser maps it too:
//! [`shareable_system_font`] decides which paths may be named (both sides
//! use it, so a renderer never names a file the browser refuses), and
//! [`open_system_font`] maps one, once per process.
//!
//! Only font files (by extension) under the platform's font directories
//! qualify; the browser treats the name like the bytes it replaces (it
//! parses whatever it maps as a font and rejects it otherwise).

use std::collections::HashMap;
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock, PoisonError};

use fontique::{Blob, SourceCache, SourceId, SourceInfo, SourceKind};

/// The platform's font directories.
fn font_dirs() -> &'static [PathBuf] {
    static DIRS: OnceLock<Vec<PathBuf>> = OnceLock::new();
    DIRS.get_or_init(|| {
        let env = |name: &str| std::env::var_os(name).map(PathBuf::from);
        let mut dirs = Vec::new();
        if cfg!(windows) {
            if let Some(w) = env("WINDIR").or_else(|| env("SystemRoot")) {
                dirs.push(w.join("Fonts"));
            }
            if let Some(l) = env("LOCALAPPDATA") {
                dirs.push(l.join("Microsoft").join("Windows").join("Fonts"));
            }
        } else if cfg!(target_os = "macos") {
            dirs.push(PathBuf::from("/System/Library/Fonts"));
            dirs.push(PathBuf::from("/Library/Fonts"));
            dirs.push(PathBuf::from("/System/Library/AssetsV2"));
            if let Some(h) = env("HOME") {
                dirs.push(h.join("Library").join("Fonts"));
            }
        } else {
            dirs.push(PathBuf::from("/usr/share/fonts"));
            dirs.push(PathBuf::from("/usr/local/share/fonts"));
            if let Some(h) = env("HOME") {
                dirs.push(h.join(".local").join("share").join("fonts"));
                dirs.push(h.join(".fonts"));
            }
            if let Some(x) = std::env::var_os("XDG_DATA_DIRS") {
                dirs.extend(std::env::split_paths(&x).map(|d| d.join("fonts")));
            }
        }
        dirs.retain(|d| d.is_absolute());
        dirs
    })
}

fn normalized(path: &Path) -> String {
    let s = path.to_string_lossy().replace('\\', "/");
    if cfg!(any(windows, target_os = "macos")) {
        s.to_lowercase()
    } else {
        s
    }
}

/// Whether `path` names an installed font file another process may map
/// instead of receiving its data: an absolute path without `..` to a
/// `.ttf`/`.otf`/`.ttc`/`.otc` file under a system font directory.
pub fn shareable_system_font(path: &Path) -> bool {
    if !path.is_absolute()
        || path
            .components()
            .any(|c| matches!(c, Component::ParentDir | Component::CurDir))
    {
        return false;
    }
    let ext = path
        .extension()
        .map(|e| e.to_string_lossy().to_ascii_lowercase());
    if !matches!(ext.as_deref(), Some("ttf" | "otf" | "ttc" | "otc")) {
        return false;
    }
    let p = normalized(path);
    font_dirs().iter().any(|d| {
        let d = normalized(d);
        let d = d.trim_end_matches('/');
        p.len() > d.len() + 1 && p.starts_with(d) && p.as_bytes()[d.len()] == b'/'
    })
}

/// Maps the installed font file at `path` (see [`shareable_system_font`]),
/// once per process: later calls return the same data. `None` if the path
/// does not qualify or the file cannot be read.
pub fn open_system_font(path: &Path) -> Option<Blob<u8>> {
    static OPEN: Mutex<Option<HashMap<PathBuf, Blob<u8>>>> = Mutex::new(None);
    if !shareable_system_font(path) {
        return None;
    }
    let mut open = OPEN.lock().unwrap_or_else(PoisonError::into_inner);
    let open = open.get_or_insert_with(HashMap::new);
    if let Some(b) = open.get(path) {
        return Some(b.clone());
    }
    let mut cache = SourceCache::default();
    let blob = cache.get(&SourceInfo::new(
        SourceId::new(),
        SourceKind::Path(Arc::from(path)),
    ))?;
    open.insert(path.to_owned(), blob.clone());
    Some(blob)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_font_files_in_font_directories_are_shareable() {
        assert!(!shareable_system_font(Path::new("relative/font.ttf")));
        let Some(dir) = font_dirs().first() else {
            return;
        };
        assert!(shareable_system_font(&dir.join("x.ttf")));
        assert!(shareable_system_font(&dir.join("sub").join("x.TTC")));
        assert!(!shareable_system_font(&dir.join("x.txt")));
        assert!(!shareable_system_font(&dir.join("..").join("x.ttf")));
        assert!(!shareable_system_font(dir));
        let sibling = PathBuf::from(format!("{}x", dir.display())).join("a.ttf");
        assert!(!shareable_system_font(&sibling));
    }
}
