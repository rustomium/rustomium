//! Browser side of page requests that need privileged state: the file
//! chooser (a native dialog on its own thread; the browser reads only the
//! files the user picked and hands their contents to the renderer, which
//! never opens files), files dropped on the window, and the permission
//! store's decisions sent to renderers.
//!
//! Headless and test runs choose files without a dialog:
//! `RUSTOMIUM_FILE_CHOOSER` holds the paths to "pick" (separated like
//! `PATH`, `;` on Windows and `:` elsewhere), or `cancel`.

use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::sync::{Mutex, PoisonError};

use rustomium_net::SiteLock;
use rustomium_renderer::Waker;
use rustomium_renderer::protocol::{
    ChosenFile, MAX_CHOSEN_BYTES, MAX_CHOSEN_FILES, PermissionEntry,
};

/// A finished chooser: tab, request id and the files (empty: canceled).
pub(crate) type ChooserResult = (u64, u64, Vec<ChosenFile>);

/// Choosers running on their threads report here.
static RESULTS: Mutex<Option<(mpsc::Sender<ChooserResult>, mpsc::Receiver<ChooserResult>)>> =
    Mutex::new(None);

fn sender() -> mpsc::Sender<ChooserResult> {
    let mut r = RESULTS.lock().unwrap_or_else(PoisonError::into_inner);
    r.get_or_insert_with(mpsc::channel).0.clone()
}

/// The choosers that finished since the last call.
pub(crate) fn finished_choosers() -> Vec<ChooserResult> {
    let r = RESULTS.lock().unwrap_or_else(PoisonError::into_inner);
    match r.as_ref() {
        Some((_, rx)) => rx.try_iter().collect(),
        None => Vec::new(),
    }
}

/// What a chooser asks for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ChooserRequest {
    /// The `accept` attribute.
    pub(crate) accept: String,
    /// `multiple`.
    pub(crate) multiple: bool,
    /// `webkitdirectory`.
    pub(crate) directory: bool,
}

/// The test override (`RUSTOMIUM_FILE_CHOOSER`): `Some(paths)` (empty:
/// cancel), `None`: show the dialog.
pub(crate) fn test_choice() -> Option<Vec<PathBuf>> {
    let v = std::env::var_os("RUSTOMIUM_FILE_CHOOSER")?;
    if v == "cancel" || v.is_empty() {
        return Some(Vec::new());
    }
    Some(std::env::split_paths(&v).collect())
}

/// Shows the file chooser for request `id` of tab `tab` on a thread of its
/// own (the browser never waits for it); the files arrive through
/// [`finished_choosers`] and `waker` wakes the event loop.
pub(crate) fn spawn_chooser(
    tab: u64,
    id: u64,
    request: ChooserRequest,
    parent: Option<rfd::FileDialog>,
    waker: Waker,
) {
    let tx = sender();
    let _ = std::thread::Builder::new()
        .name("rustomium-file-chooser".into())
        .spawn(move || {
            let paths = match test_choice() {
                Some(p) => p,
                None => show_dialog(&request, parent.unwrap_or_default()),
            };
            let files = if request.directory {
                paths
                    .first()
                    .map(|dir| read_directory(dir))
                    .unwrap_or_default()
            } else {
                let paths = if request.multiple {
                    paths
                } else {
                    paths.into_iter().take(1).collect()
                };
                read_files(&paths)
            };
            let _ = tx.send((tab, id, files));
            waker();
        });
}

fn show_dialog(request: &ChooserRequest, mut dialog: rfd::FileDialog) -> Vec<PathBuf> {
    let exts = accept_extensions(&request.accept);
    if !exts.is_empty() && !request.directory {
        let refs: Vec<&str> = exts.iter().map(String::as_str).collect();
        dialog = dialog
            .add_filter("Accepted files", &refs)
            .add_filter("All files", &["*"]);
    }
    if request.directory {
        dialog.pick_folder().into_iter().collect()
    } else if request.multiple {
        dialog.pick_files().unwrap_or_default()
    } else {
        dialog.pick_file().into_iter().collect()
    }
}

/// File extensions for an `accept` attribute (for the dialog's filter;
/// empty: no filter). Unknown MIME types are left out.
pub(crate) fn accept_extensions(accept: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for token in accept.split(',').map(|t| t.trim().to_ascii_lowercase()) {
        let exts: Vec<&str> = if let Some(ext) = token.strip_prefix('.') {
            vec![ext]
        } else {
            match token.as_str() {
                "image/*" => vec![
                    "png", "jpg", "jpeg", "gif", "webp", "avif", "bmp", "svg", "ico",
                ],
                "audio/*" => vec![
                    "mp3", "wav", "ogg", "oga", "flac", "m4a", "aac", "opus", "weba",
                ],
                "video/*" => vec!["mp4", "webm", "ogv", "mov", "mkv", "avi", "m4v"],
                "text/*" => vec!["txt", "csv", "html", "htm", "css", "md"],
                t => EXTENSIONS
                    .iter()
                    .filter(|(_, m)| *m == t)
                    .map(|(e, _)| *e)
                    .collect(),
            }
        };
        for e in exts {
            if !e.is_empty()
                && e.chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
                && !out.iter().any(|x| x == e)
            {
                out.push(e.to_owned());
            }
        }
    }
    out
}

/// Extensions and their MIME types (`File.type`).
const EXTENSIONS: &[(&str, &str)] = &[
    ("txt", "text/plain"),
    ("text", "text/plain"),
    ("md", "text/markdown"),
    ("csv", "text/csv"),
    ("html", "text/html"),
    ("htm", "text/html"),
    ("css", "text/css"),
    ("js", "text/javascript"),
    ("mjs", "text/javascript"),
    ("json", "application/json"),
    ("xml", "text/xml"),
    ("pdf", "application/pdf"),
    ("zip", "application/zip"),
    ("gz", "application/gzip"),
    ("tar", "application/x-tar"),
    ("7z", "application/x-7z-compressed"),
    ("doc", "application/msword"),
    (
        "docx",
        "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
    ),
    ("xls", "application/vnd.ms-excel"),
    (
        "xlsx",
        "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
    ),
    ("ppt", "application/vnd.ms-powerpoint"),
    (
        "pptx",
        "application/vnd.openxmlformats-officedocument.presentationml.presentation",
    ),
    ("odt", "application/vnd.oasis.opendocument.text"),
    ("rtf", "application/rtf"),
    ("png", "image/png"),
    ("jpg", "image/jpeg"),
    ("jpeg", "image/jpeg"),
    ("gif", "image/gif"),
    ("webp", "image/webp"),
    ("avif", "image/avif"),
    ("bmp", "image/bmp"),
    ("svg", "image/svg+xml"),
    ("ico", "image/x-icon"),
    ("tif", "image/tiff"),
    ("tiff", "image/tiff"),
    ("mp3", "audio/mpeg"),
    ("wav", "audio/wav"),
    ("ogg", "audio/ogg"),
    ("oga", "audio/ogg"),
    ("flac", "audio/flac"),
    ("m4a", "audio/mp4"),
    ("aac", "audio/aac"),
    ("opus", "audio/opus"),
    ("weba", "audio/webm"),
    ("mp4", "video/mp4"),
    ("m4v", "video/mp4"),
    ("webm", "video/webm"),
    ("ogv", "video/ogg"),
    ("mov", "video/quicktime"),
    ("mkv", "video/x-matroska"),
    ("avi", "video/x-msvideo"),
    ("wasm", "application/wasm"),
    ("woff", "font/woff"),
    ("woff2", "font/woff2"),
    ("ttf", "font/ttf"),
    ("otf", "font/otf"),
];

/// The MIME type for a file name (empty when unknown, like other browsers).
pub(crate) fn mime_for(path: &Path) -> &'static str {
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase)
        .unwrap_or_default();
    EXTENSIONS
        .iter()
        .find(|(e, _)| *e == ext)
        .map_or("", |(_, m)| m)
}

fn modified_ms(meta: &std::fs::Metadata) -> i64 {
    meta.modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map_or(0, |d| d.as_millis() as i64)
}

/// Reads the chosen files (regular files only), up to the size and count
/// limits: files beyond them are left out.
pub(crate) fn read_files(paths: &[PathBuf]) -> Vec<ChosenFile> {
    let mut out = Vec::new();
    let mut total = 0u64;
    for p in paths.iter().take(MAX_CHOSEN_FILES) {
        if let Some(f) = read_one(p, String::new(), &mut total) {
            out.push(f);
        }
    }
    out
}

fn read_one(path: &Path, relative_path: String, total: &mut u64) -> Option<ChosenFile> {
    let meta = std::fs::metadata(path).ok()?;
    if !meta.is_file() {
        return None;
    }
    if *total + meta.len() > MAX_CHOSEN_BYTES {
        eprintln!(
            "rustomium: {} is not uploaded: the files chosen at once may total at most {} MB",
            path.display(),
            MAX_CHOSEN_BYTES / (1024 * 1024)
        );
        return None;
    }
    let data = std::fs::read(path).ok()?;
    if *total + data.len() as u64 > MAX_CHOSEN_BYTES {
        return None;
    }
    *total += data.len() as u64;
    Some(ChosenFile {
        name: path.file_name()?.to_string_lossy().into_owned(),
        mime: mime_for(path).to_owned(),
        last_modified_ms: modified_ms(&meta),
        relative_path,
        data,
    })
}

/// Reads every file under `dir` (`webkitdirectory`), with paths relative
/// to `dir`'s parent (`dir/sub/file.txt`), sorted.
pub(crate) fn read_directory(dir: &Path) -> Vec<ChosenFile> {
    let root = dir
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let mut stack = vec![(dir.to_path_buf(), root)];
    let mut found: Vec<(PathBuf, String)> = Vec::new();
    while let Some((d, rel)) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&d) else {
            continue;
        };
        for e in entries.filter_map(Result::ok) {
            let name = e.file_name().to_string_lossy().into_owned();
            let path = e.path();
            let rel = format!("{rel}/{name}");
            // Symbolic links are not followed (they could leave the folder).
            match e.file_type() {
                Ok(t) if t.is_dir() => stack.push((path, rel)),
                Ok(t) if t.is_file() => found.push((path, rel)),
                _ => {}
            }
            if found.len() >= MAX_CHOSEN_FILES {
                break;
            }
        }
        if found.len() >= MAX_CHOSEN_FILES {
            break;
        }
    }
    found.sort_by(|a, b| a.1.cmp(&b.1));
    let mut total = 0;
    found
        .into_iter()
        .filter_map(|(p, rel)| read_one(&p, rel, &mut total))
        .collect()
}

/// The permission store's decisions in `partition` for the origins of
/// `lock`'s site.
pub(crate) fn permissions_for(
    partition: crate::partition::Partition,
    lock: Option<&SiteLock>,
) -> Vec<PermissionEntry> {
    let Some(lock) = lock else {
        return Vec::new();
    };
    crate::profile::permission_entries(partition)
        .into_iter()
        .chain(
            crate::capture::once_entries(partition)
                .into_iter()
                .map(|(o, n)| (o, n, "granted".to_owned())),
        )
        .filter(|(origin, _, _)| SiteLock::for_url_str(origin) == *lock)
        .map(|(origin, name, state)| PermissionEntry {
            origin,
            name,
            state,
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accept_attribute_becomes_dialog_extensions() {
        assert_eq!(accept_extensions(""), Vec::<String>::new());
        assert_eq!(accept_extensions(".TXT, .md"), vec!["txt", "md"]);
        assert_eq!(
            accept_extensions("application/pdf,.pdf"),
            vec!["pdf".to_owned()]
        );
        assert!(accept_extensions("image/*").contains(&"png".to_owned()));
        assert_eq!(
            accept_extensions("application/x-unknown"),
            Vec::<String>::new()
        );
        // Nothing odd reaches the dialog's filter.
        assert_eq!(accept_extensions(".a;b,.*"), Vec::<String>::new());
    }

    #[test]
    fn chosen_files_are_read_with_type_and_limits() {
        let dir = std::env::temp_dir().join(format!("rustomium-chooser-{}", std::process::id()));
        let sub = dir.join("pics");
        std::fs::create_dir_all(&sub).unwrap();
        std::fs::write(dir.join("a.txt"), b"hello").unwrap();
        std::fs::write(sub.join("b.PNG"), [1u8, 2, 3]).unwrap();
        std::fs::write(dir.join("c.unknown"), b"?").unwrap();
        let files = read_files(&[dir.join("a.txt"), dir.join("missing"), sub.clone()]);
        assert_eq!(files.len(), 1, "directories and missing files are skipped");
        assert_eq!(files[0].name, "a.txt");
        assert_eq!(files[0].mime, "text/plain");
        assert_eq!(files[0].data, b"hello");
        assert!(files[0].last_modified_ms > 0);
        let all = read_directory(&dir);
        let rels: Vec<&str> = all.iter().map(|f| f.relative_path.as_str()).collect();
        let root = dir.file_name().unwrap().to_string_lossy().into_owned();
        assert_eq!(
            rels,
            vec![
                format!("{root}/a.txt"),
                format!("{root}/c.unknown"),
                format!("{root}/pics/b.PNG")
            ]
        );
        assert_eq!(all[2].mime, "image/png");
        assert_eq!(all[1].mime, "");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
