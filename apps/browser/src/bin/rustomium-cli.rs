//! `rustomium-cli`: a console front end for `rustomium`.
//!
//! On Windows `rustomium.exe` is a GUI-subsystem program, so `cmd.exe` and
//! PowerShell do not wait for it and do not see its exit code. This
//! console program starts the `rustomium` next to it with the same
//! arguments and standard handles, waits, and exits with its exit code:
//!
//! ```text
//! rustomium-cli --screenshot page.png https://example.com
//! ```
//!
//! (Git Bash and scripts that capture the output wait for `rustomium.exe`
//! anyway.) On other platforms `rustomium` is a console program and this
//! front end is merely a pass-through.

#![forbid(unsafe_code)]

use std::path::PathBuf;
use std::process::Command;

fn main() {
    let name = if cfg!(windows) {
        "rustomium.exe"
    } else {
        "rustomium"
    };
    let exe = std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|d| d.join(name)))
        .unwrap_or_else(|| PathBuf::from(name));
    match Command::new(&exe)
        .args(std::env::args_os().skip(1))
        .status()
    {
        // Ctrl+C reaches rustomium too: it attaches to this console.
        Ok(status) => std::process::exit(status.code().unwrap_or(1)),
        Err(e) => {
            eprintln!("rustomium-cli: cannot start {}: {e}", exe.display());
            std::process::exit(1);
        }
    }
}
