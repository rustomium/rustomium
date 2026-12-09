//! macOS sandbox: a Seatbelt profile applied by the child itself with
//! `sandbox_init` right after start.
//!
//! The first profiles are deny-lists on top of `(allow default)` (CoreText
//! and the other system frameworks need many Mach services that a
//! deny-default profile must enumerate; that tightening is follow-up work):
//! strict children cannot open IP sockets, write files, execute or fork
//! programs, or read the user's home directory or the font directories
//! (installed fonts come from the browser's font service, D-31); medium
//! children cannot write files or execute programs.

use std::ffi::{CStr, CString, c_char, c_int};
use std::io;

use crate::{Level, Report};

unsafe extern "C" {
    // libsandbox (part of libSystem): `int sandbox_init(const char *profile,
    // uint64_t flags, char **errorbuf)`; flags 0 means `profile` is SBPL text.
    fn sandbox_init(profile: *const c_char, flags: u64, errorbuf: *mut *mut c_char) -> c_int;
    fn sandbox_free_error(errorbuf: *mut c_char);
}

/// Font directories strict children may not read (the user's own,
/// `~/Library/Fonts`, is in the denied home directory).
pub(crate) const FONT_DIRS: &[&str] = &[
    "/System/Library/Fonts",
    "/Library/Fonts",
    "/Network/Library/Fonts",
];

/// Downloadable system fonts (mobile assets) strict children may not read.
const FONT_ASSETS_REGEX: &str = "^/System/Library/AssetsV2/com_apple_MobileAsset_Font";

/// Quotes `s` as an SBPL string literal.
fn sbpl_string(s: &str) -> String {
    let mut out = String::from("\"");
    for c in s.chars() {
        if c == '"' || c == '\\' {
            out.push('\\');
        }
        out.push(c);
    }
    out.push('"');
    out
}

/// The profiles leave dynamic code generation allowed (`(allow default)`):
/// renderers run oxide-js's JIT, which maps memory read-write and then
/// read-execute (no `MAP_JIT`). Builds are not signed with the hardened
/// runtime; a signed build would need the
/// `com.apple.security.cs.allow-unsigned-executable-memory` entitlement
/// for renderers, else the JIT's start-up probe fails and the engine
/// interprets.
pub(crate) fn profile(level: Level, home: Option<&str>) -> String {
    let mut p = String::from(
        "(version 1)\n\
         (allow default)\n\
         (deny process-exec*)\n\
         (deny file-write*)\n\
         (allow file-write* (literal \"/dev/null\"))\n",
    );
    if level == Level::Strict {
        p.push_str(
            "(deny process-fork)\n\
             (deny network-outbound (remote ip))\n\
             (deny network-inbound (local ip))\n\
             (deny network-bind (local ip))\n",
        );
        if let Some(home) = home.filter(|h| h.starts_with('/') && h.len() > 1) {
            let home = home.trim_end_matches('/');
            p.push_str(&format!(
                "(deny file-read* (subpath {}))\n",
                sbpl_string(home)
            ));
        }
        // Installed fonts reach renderers through the browser's font
        // service: no font files, no CoreText enumeration in the child.
        for dir in FONT_DIRS {
            p.push_str(&format!(
                "(deny file-read* (subpath {}))\n",
                sbpl_string(dir)
            ));
        }
        p.push_str(&format!(
            "(deny file-read* (regex #\"{FONT_ASSETS_REGEX}\"))\n"
        ));
    }
    p
}

pub(crate) fn lockdown(level: Level) -> io::Result<Report> {
    let home = std::env::var("HOME").ok();
    let text = CString::new(profile(level, home.as_deref()))
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "NUL in profile"))?;
    let mut err: *mut c_char = std::ptr::null_mut();
    // SAFETY: `text` is a NUL-terminated profile that outlives the call;
    // `err` is a valid out-pointer that receives an error string or stays null.
    let rc = unsafe { sandbox_init(text.as_ptr(), 0, &mut err) };
    if rc != 0 {
        let msg = if err.is_null() {
            "sandbox_init failed".to_owned()
        } else {
            // SAFETY: on failure `err` points to a NUL-terminated string
            // owned by libsandbox until freed below.
            let m = unsafe { CStr::from_ptr(err) }
                .to_string_lossy()
                .into_owned();
            // SAFETY: `err` was allocated by sandbox_init and is freed once.
            unsafe { sandbox_free_error(err) };
            m
        };
        return Err(io::Error::other(msg));
    }
    Ok(Report {
        level,
        applied: vec!["seatbelt"],
        skipped: Vec::new(),
    })
}
