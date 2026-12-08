//! Windows (MSVC): the escape tests' child is this crate's test binary, so
//! it loads `user32.dll` and `gdi32.dll` on first use only, as
//! `rustomium.exe` does (see `apps/browser/build.rs`): a renderer can only
//! turn win32k system calls off (the win32k lockdown) while neither is
//! loaded.

/// `apps/browser/build.rs` has the same list plus `dxgi.dll` (not
/// imported here).
const WIN32K_DLLS: &[&str] = &[
    "user32.dll",
    "gdi32.dll",
    "imm32.dll",
    "dwmapi.dll",
    "uxtheme.dll",
    "shell32.dll",
    "ole32.dll",
];

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    let os = std::env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    let env = std::env::var("CARGO_CFG_TARGET_ENV").unwrap_or_default();
    if os != "windows" || env != "msvc" {
        return;
    }
    for dll in WIN32K_DLLS {
        println!("cargo:rustc-link-arg=/DELAYLOAD:{dll}");
    }
    println!("cargo:rustc-link-arg=delayimp.lib");
}
