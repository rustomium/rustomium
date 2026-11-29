//! The OS codec probe's answer, kept between runs.
//!
//! Probing Media Foundation (or the system's FFmpeg) costs about 100 ms and
//! loads the frameworks, with their worker threads, into the browser
//! process; every child launch waits for the answer (it goes on the child's
//! command line), so the first renderer of every run waited for it too. The
//! answer only changes when the system's decoders change, so it is kept in
//! `os-codecs.txt` of the local data directory, with a key made of this
//! build's version and the size and modification time of the system's
//! decoder libraries. A run whose key matches a recent file (younger than
//! [`MAX_AGE`]: decoders installed from the Store, such as HEVC, leave no
//! trace in the key) uses it and probes nothing; any other run probes in the
//! background, as before, and writes the file.

use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use rustomium_media::caps::OsCodecs;

/// The file in the local data directory.
const FILE: &str = "os-codecs.txt";

/// How long an answer is trusted.
const MAX_AGE: Duration = Duration::from_secs(7 * 24 * 60 * 60);

/// The libraries whose change may change the answer, in
/// `%SystemRoot%\System32` (Windows) or the usual library directories
/// (Linux, FFmpeg).
#[cfg(windows)]
const LIBRARIES: &[&str] = &[
    "mfplat.dll",
    "mfcore.dll",
    "msmpeg2vdec.dll",
    "msauddecmft.dll",
];
#[cfg(not(windows))]
const LIBRARIES: &[&str] = &[
    "libavcodec.so.62",
    "libavcodec.so.61",
    "libavcodec.so.60",
    "libavcodec.so.59",
    "libavcodec.so.58",
];

fn library_dirs() -> Vec<PathBuf> {
    if cfg!(windows) {
        std::env::var_os("SystemRoot")
            .map(|r| vec![PathBuf::from(r).join("System32")])
            .unwrap_or_default()
    } else {
        [
            "/usr/lib/x86_64-linux-gnu",
            "/usr/lib/aarch64-linux-gnu",
            "/usr/lib64",
            "/usr/lib",
        ]
        .iter()
        .map(PathBuf::from)
        .collect()
    }
}

/// What the answer depends on: this build and the decoder libraries.
fn key() -> String {
    let mut key = format!("rustomium {}", env!("CARGO_PKG_VERSION"));
    for dir in library_dirs() {
        for lib in LIBRARIES {
            if let Ok(m) = std::fs::metadata(dir.join(lib)) {
                let modified = m
                    .modified()
                    .ok()
                    .and_then(|t| t.duration_since(SystemTime::UNIX_EPOCH).ok())
                    .map_or(0, |d| d.as_secs());
                key.push_str(&format!(" {lib}:{}:{modified}", m.len()));
            }
        }
    }
    key
}

/// The answer kept in `file` for `key`, if it is younger than `max_age`
/// (by the file's modification time) at `now`.
fn read_at(file: &Path, key: &str, now: SystemTime, max_age: Duration) -> Option<OsCodecs> {
    let modified = std::fs::metadata(file).ok()?.modified().ok()?;
    if now.duration_since(modified).unwrap_or_default() > max_age {
        return None;
    }
    let text = std::fs::read_to_string(file).ok()?;
    let mut lines = text.lines();
    if lines.next()? != key {
        return None;
    }
    let list = lines.next()?.strip_prefix("codecs:")?;
    Some(OsCodecs::from_list(list))
}

fn write_at(file: &Path, key: &str, codecs: OsCodecs) -> std::io::Result<()> {
    if let Some(dir) = file.parent() {
        std::fs::create_dir_all(dir)?;
    }
    // Written whole, then renamed: a concurrent start reads the old file
    // or the new one.
    let tmp = file.with_extension(format!("tmp{}", std::process::id()));
    std::fs::write(&tmp, format!("{key}\ncodecs:{}\n", codecs.to_list()))?;
    std::fs::rename(&tmp, file).inspect_err(|_| {
        let _ = std::fs::remove_file(&tmp);
    })
}

/// Makes this run's OS codec answer available: from the kept file if it
/// is valid (nothing is probed), else from a probe on a thread of its own
/// that keeps its answer for later runs. The `RUSTOMIUM_OS_CODECS`
/// override bypasses the file.
pub(super) fn init() {
    use rustomium_media::caps;
    let overridden = std::env::var_os(caps::ENV).is_some();
    let file = crate::crash::local_data_dir().map(|d| d.join(FILE));
    if !overridden
        && let Some(file) = &file
        && let Some(codecs) = read_at(file, &key(), SystemTime::now(), MAX_AGE)
    {
        caps::set_os_codecs(codecs);
        return;
    }
    let _ = std::thread::Builder::new()
        .name("rustomium-os-codecs".into())
        .spawn(move || {
            let codecs = caps::os_codecs();
            if !overridden && let Some(file) = file {
                let _ = write_at(&file, &key(), codecs);
            }
        });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn kept_answers_need_the_same_key_and_a_recent_file() {
        let dir = std::env::temp_dir().join(format!("rustomium-codecs-{}", std::process::id()));
        let file = dir.join(FILE);
        let codecs = OsCodecs {
            h264: true,
            hevc: false,
            aac: true,
        };
        let now = SystemTime::now();
        assert_eq!(read_at(&file, "k", now, MAX_AGE), None, "no file yet");
        write_at(&file, "k", codecs).expect("written");
        assert_eq!(read_at(&file, "k", now, MAX_AGE), Some(codecs));
        assert_eq!(read_at(&file, "other", now, MAX_AGE), None, "another key");
        assert_eq!(
            read_at(&file, "k", now + MAX_AGE * 2, MAX_AGE),
            None,
            "too old"
        );
        write_at(&file, "k", OsCodecs::NONE).expect("rewritten");
        assert_eq!(read_at(&file, "k", now, MAX_AGE), Some(OsCodecs::NONE));
        std::fs::write(&file, "k\n").expect("truncated");
        assert_eq!(read_at(&file, "k", now, MAX_AGE), None, "no codec line");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_key_names_the_version() {
        assert!(key().starts_with(&format!("rustomium {}", env!("CARGO_PKG_VERSION"))));
    }
}
