//! The user's standard folders (browser process only): where downloads go
//! by default. Windows asks the shell for the Downloads known folder
//! (`SHGetKnownFolderPath(FOLDERID_Downloads)`, which follows a moved or
//! redirected folder); Linux reads `XDG_DOWNLOAD_DIR` (the environment, then
//! `~/.config/user-dirs.dirs`); everywhere else, and as a fallback,
//! `~/Downloads`.

use std::path::PathBuf;

/// The user's Downloads folder (`None` if no home directory is known).
pub fn downloads() -> Option<PathBuf> {
    imp::downloads().or_else(|| home().map(|h| h.join("Downloads")))
}

fn home() -> Option<PathBuf> {
    std::env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" })
        .filter(|h| !h.is_empty())
        .map(PathBuf::from)
}

/// Parses the `XDG_DOWNLOAD_DIR` line of a `user-dirs.dirs` file
/// (`XDG_DOWNLOAD_DIR="$HOME/Downloads"`).
pub fn parse_user_dirs(text: &str, home: &std::path::Path) -> Option<PathBuf> {
    text.lines().find_map(|line| {
        let value = line.trim().strip_prefix("XDG_DOWNLOAD_DIR=")?;
        let value = value.trim().trim_matches('"');
        let path = match value.strip_prefix("$HOME") {
            Some(rest) => home.join(rest.trim_start_matches('/')),
            None if value.starts_with('/') => PathBuf::from(value),
            None => return None,
        };
        // "$HOME/" alone means "no downloads folder": use the default.
        (path != home).then_some(path)
    })
}

#[cfg(windows)]
mod imp {
    use std::os::windows::ffi::OsStringExt;
    use std::path::PathBuf;

    use windows_sys::Win32::System::Com::CoTaskMemFree;
    use windows_sys::Win32::UI::Shell::{
        FOLDERID_Downloads, KF_FLAG_DEFAULT, SHGetKnownFolderPath,
    };

    pub(super) fn downloads() -> Option<PathBuf> {
        let mut raw: windows_sys::core::PWSTR = std::ptr::null_mut();
        // SAFETY: FOLDERID_Downloads is a valid GUID that outlives the call;
        // a null token means the current user; on success `raw` receives a
        // NUL-terminated string allocated with CoTaskMemAlloc, which we
        // free below (also on failure, as the API requires).
        let hr = unsafe {
            SHGetKnownFolderPath(
                &FOLDERID_Downloads,
                KF_FLAG_DEFAULT as u32,
                std::ptr::null_mut(),
                &mut raw,
            )
        };
        let path = if hr >= 0 && !raw.is_null() {
            let mut len = 0usize;
            // SAFETY: `raw` is a valid NUL-terminated UTF-16 string from the
            // shell; we read up to (not including) the terminator.
            let wide = unsafe {
                while *raw.add(len) != 0 {
                    len += 1;
                }
                std::slice::from_raw_parts(raw, len)
            };
            Some(PathBuf::from(std::ffi::OsString::from_wide(wide)))
        } else {
            None
        };
        // SAFETY: `raw` is null or was allocated by the shell with
        // CoTaskMemAlloc; CoTaskMemFree accepts both.
        unsafe { CoTaskMemFree(raw as *const core::ffi::c_void) };
        path.filter(|p| !p.as_os_str().is_empty())
    }
}

#[cfg(target_os = "linux")]
mod imp {
    use std::path::PathBuf;

    pub(super) fn downloads() -> Option<PathBuf> {
        if let Some(dir) = std::env::var_os("XDG_DOWNLOAD_DIR").filter(|d| !d.is_empty()) {
            return Some(PathBuf::from(dir));
        }
        let home = super::home()?;
        let config = std::env::var_os("XDG_CONFIG_HOME")
            .filter(|d| !d.is_empty())
            .map_or_else(|| home.join(".config"), PathBuf::from);
        let text = std::fs::read_to_string(config.join("user-dirs.dirs")).ok()?;
        super::parse_user_dirs(&text, &home)
    }
}

#[cfg(not(any(windows, target_os = "linux")))]
mod imp {
    pub(super) fn downloads() -> Option<std::path::PathBuf> {
        None
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::*;

    #[test]
    fn user_dirs_parsing() {
        let home = Path::new("/home/ann");
        let text = "# comment\nXDG_DESKTOP_DIR=\"$HOME/Desktop\"\nXDG_DOWNLOAD_DIR=\"$HOME/Téléchargements\"\n";
        assert_eq!(
            parse_user_dirs(text, home),
            Some(PathBuf::from("/home/ann/Téléchargements"))
        );
        assert_eq!(
            parse_user_dirs("XDG_DOWNLOAD_DIR=\"/data/dl\"", home),
            Some(PathBuf::from("/data/dl"))
        );
        assert_eq!(parse_user_dirs("XDG_DOWNLOAD_DIR=\"$HOME/\"", home), None);
        assert_eq!(parse_user_dirs("", home), None);
    }

    #[test]
    fn downloads_folder_is_found() {
        let d = downloads().expect("a downloads folder");
        assert!(d.is_absolute(), "{}", d.display());
    }
}
