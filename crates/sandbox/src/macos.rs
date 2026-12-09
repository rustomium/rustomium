//! macOS sandbox: a Seatbelt profile applied by the child itself with
//! `sandbox_init` right after start.
//!
//! The profiles are deny-default (see [`crate::seatbelt`] for what each
//! level allows and why). `RUSTOMIUM_SEATBELT_LEGACY=1` applies the first,
//! allow-default profiles instead, to tell whether a breakage comes from
//! the tighter rules; `RUSTOMIUM_SEATBELT_PRINT=1` prints the profile to
//! standard error before applying it.

use std::ffi::{CStr, CString, c_char, c_int};
use std::io;

use crate::seatbelt::{self, Kind, LEGACY_ENV, Params};
use crate::{Level, Report};

/// Prints the applied profile to standard error (value `1`).
const PRINT_ENV: &str = "RUSTOMIUM_SEATBELT_PRINT";

unsafe extern "C" {
    // libsandbox (part of libSystem): `int sandbox_init(const char *profile,
    // uint64_t flags, char **errorbuf)`; flags 0 means `profile` is SBPL text.
    fn sandbox_init(profile: *const c_char, flags: u64, errorbuf: *mut *mut c_char) -> c_int;
    fn sandbox_free_error(errorbuf: *mut c_char);
}

/// The paths the profile names, resolved (Seatbelt matches resolved
/// paths: `/var` is `/private/var`, the executable may be a link).
fn params() -> Params {
    let resolve = |p: std::path::PathBuf| {
        std::fs::canonicalize(&p)
            .unwrap_or(p)
            .to_str()
            .map(str::to_owned)
    };
    Params {
        exe: std::env::current_exe().ok().and_then(resolve),
        home: std::env::var_os("HOME").map(Into::into).and_then(resolve),
    }
}

pub(crate) fn lockdown(level: Level) -> io::Result<Report> {
    let kind = Kind::from_env_value(std::env::var(LEGACY_ENV).ok().as_deref());
    if kind == Kind::Legacy {
        eprintln!(
            "rustomium: {LEGACY_ENV}=1: applying the legacy allow-default Seatbelt profile \
             for {level:?}"
        );
    }
    let profile = seatbelt::profile(kind, level, &params());
    if std::env::var(PRINT_ENV).is_ok_and(|v| v == "1") {
        eprintln!("rustomium: Seatbelt profile for {level:?}:\n{profile}");
    }
    let text = CString::new(profile)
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
        return Err(io::Error::other(format!("{} profile: {msg}", kind.layer())));
    }
    Ok(Report {
        level,
        applied: vec!["seatbelt", kind.layer()],
        skipped: Vec::new(),
    })
}
