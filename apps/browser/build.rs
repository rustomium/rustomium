//! Embeds the app icon and version information into `rustomium.exe` and
//! `rustomium-cli.exe` when targeting Windows with the MSVC toolchain.
//!
//! Uses the Windows SDK resource compiler (`rc.exe`) directly: from `RC`
//! (env), `PATH`, or the newest `Windows Kits\10\bin\<version>\<arch>`. If no
//! resource compiler is found, or the target is not Windows/MSVC, the build
//! continues without resources (a warning, not an error), so Linux/macOS and
//! cross builds are unaffected.

use std::env;
use std::path::{Path, PathBuf};
use std::process::Command;

fn main() {
    let manifest = PathBuf::from(env::var_os("CARGO_MANIFEST_DIR").expect("set by cargo"));
    let icon = manifest.join("../../resources/icons/rustomium.ico");
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed={}", icon.display());
    println!("cargo:rerun-if-env-changed=RC");

    let os = env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    let target_env = env::var("CARGO_CFG_TARGET_ENV").unwrap_or_default();
    if os != "windows" {
        return;
    }
    if target_env != "msvc" {
        println!(
            "cargo:warning=rustomium.exe built without icon/version resources (only the MSVC target is supported)"
        );
        return;
    }
    // The DLLs that connect a process to win32k when they load are loaded
    // on first use: renderer processes never load them, so they can turn
    // win32k system calls off (rustomium-sandbox's win32k lockdown).
    for dll in WIN32K_DLLS {
        println!("cargo:rustc-link-arg-bin=rustomium=/DELAYLOAD:{dll}");
    }
    println!("cargo:rustc-link-arg-bin=rustomium=delayimp.lib");
    let Some(rc) = find_rc() else {
        println!(
            "cargo:warning=rustomium.exe built without icon/version resources: rc.exe not found (install the Windows SDK or set RC)"
        );
        return;
    };
    let out = PathBuf::from(env::var_os("OUT_DIR").expect("set by cargo"));
    let version = env::var("CARGO_PKG_VERSION").unwrap_or_default();
    for (bin, description) in [
        ("rustomium", "rustOmium web browser"),
        ("rustomium-cli", "rustOmium command-line front end"),
    ] {
        let rc_file = out.join(format!("{bin}.rc"));
        let res_file = out.join(format!("{bin}.res"));
        let manifest_file = out.join(format!("{bin}.manifest"));
        if let Err(e) = std::fs::write(&manifest_file, APP_MANIFEST) {
            println!(
                "cargo:warning=cannot write {}: {e}",
                manifest_file.display()
            );
            return;
        }
        let script = resource_script(&icon, &manifest_file, &version, bin, description);
        if let Err(e) = std::fs::write(&rc_file, script) {
            println!("cargo:warning=cannot write {}: {e}", rc_file.display());
            return;
        }
        let status = Command::new(&rc)
            .arg("/nologo")
            .arg("/fo")
            .arg(&res_file)
            .arg(&rc_file)
            .status();
        match status {
            // link.exe takes compiled resources (.res) as ordinary inputs.
            Ok(s) if s.success() => {
                println!("cargo:rustc-link-arg-bin={bin}={}", res_file.display());
            }
            Ok(s) => println!(
                "cargo:warning={bin}.exe built without resources: {} exited with {s}",
                rc.display()
            ),
            Err(e) => println!(
                "cargo:warning={bin}.exe built without resources: cannot run {}: {e}",
                rc.display()
            ),
        }
    }
}

/// The imports that load `user32.dll` or `gdi32.dll` at process start:
/// themselves, and system DLLs that load them (`dxgi.dll`, imported by
/// wgpu, loads both from its `DllMain`; `d3d11.dll`, imported by the screen
/// capture, loads `dxgi.dll`). `packaging/windows/check-imports.ps1` fails
/// when one is imported normally. Only the browser process uses
/// them. `crates/sandbox/build.rs` has the same list for its tests.
const WIN32K_DLLS: &[&str] = &[
    "d3d11.dll",
    "dxgi.dll",
    "user32.dll",
    "gdi32.dll",
    "imm32.dll",
    "dwmapi.dll",
    "uxtheme.dll",
    "shell32.dll",
    "ole32.dll",
];

/// The application manifest: the segment heap (Windows 10 2004 and later;
/// older versions ignore it). With the default NT heap, allocating and
/// freeing took 15-35 % of style and layout time on real pages; the
/// segment heap cuts layout time by about 15 % (`cargo xtask bench
/// loadtime`).
const APP_MANIFEST: &str = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<assembly xmlns="urn:schemas-microsoft-com:asm.v1" manifestVersion="1.0">
  <application xmlns="urn:schemas-microsoft-com:asm.v3">
    <windowsSettings>
      <heapType xmlns="http://schemas.microsoft.com/SMI/2020/WindowsSettings">SegmentHeap</heapType>
    </windowsSettings>
  </application>
</assembly>
"#;

/// The resource script: icon 1 (the one Explorer shows), the application
/// manifest (`RT_MANIFEST` 24, ID 1) and VERSIONINFO. Numeric constants
/// instead of `<winver.h>`, so no SDK include path is needed.
fn resource_script(
    icon: &Path,
    manifest: &Path,
    version: &str,
    bin: &str,
    description: &str,
) -> String {
    let mut parts = version
        .split(['.', '-', '+'])
        .map(|p| p.parse::<u16>().unwrap_or(0));
    let (major, minor, patch) = (
        parts.next().unwrap_or(0),
        parts.next().unwrap_or(0),
        parts.next().unwrap_or(0),
    );
    let icon = icon.display().to_string().replace('\\', "\\\\");
    let manifest = manifest.display().to_string().replace('\\', "\\\\");
    format!(
        r#"1 ICON "{icon}"

1 24 "{manifest}"

1 VERSIONINFO
FILEVERSION {major},{minor},{patch},0
PRODUCTVERSION {major},{minor},{patch},0
FILEFLAGSMASK 0x3fL
FILEFLAGS 0x0L
FILEOS 0x40004L
FILETYPE 0x1L
FILESUBTYPE 0x0L
BEGIN
    BLOCK "StringFileInfo"
    BEGIN
        BLOCK "040904b0"
        BEGIN
            VALUE "CompanyName", "The rustOmium contributors"
            VALUE "FileDescription", "{description}"
            VALUE "FileVersion", "{version}"
            VALUE "InternalName", "{bin}"
            VALUE "LegalCopyright", "Copyright (c) The rustOmium contributors"
            VALUE "Comments", "Licensed under MIT OR Apache-2.0"
            VALUE "OriginalFilename", "{bin}.exe"
            VALUE "ProductName", "rustOmium"
            VALUE "ProductVersion", "{version}"
        END
    END
    BLOCK "VarFileInfo"
    BEGIN
        VALUE "Translation", 0x409, 1200
    END
END
"#
    )
}

fn find_rc() -> Option<PathBuf> {
    if let Some(rc) = env::var_os("RC").map(PathBuf::from)
        && rc.is_file()
    {
        return Some(rc);
    }
    if let Some(path) = env::var_os("PATH") {
        for dir in env::split_paths(&path) {
            let rc = dir.join("rc.exe");
            if rc.is_file() {
                return Some(rc);
            }
        }
    }
    // The build script runs on the host: pick the SDK tools for the host arch.
    let arch = match env::consts::ARCH {
        "aarch64" => "arm64",
        "x86" => "x86",
        _ => "x64",
    };
    let roots = [
        env::var_os("WindowsSdkDir").map(PathBuf::from),
        env::var_os("ProgramFiles(x86)").map(|p| PathBuf::from(p).join("Windows Kits\\10")),
        env::var_os("ProgramFiles").map(|p| PathBuf::from(p).join("Windows Kits\\10")),
    ];
    for root in roots.into_iter().flatten() {
        let Ok(entries) = std::fs::read_dir(root.join("bin")) else {
            continue;
        };
        // Versioned directories (10.0.x.y), newest first.
        let mut versions: Vec<(Vec<u32>, PathBuf)> = entries
            .flatten()
            .filter_map(|e| {
                let name = e.file_name().into_string().ok()?;
                let key: Vec<u32> = name
                    .split('.')
                    .map(|p| p.parse().ok())
                    .collect::<Option<_>>()?;
                Some((key, e.path()))
            })
            .collect();
        versions.sort();
        for (_, dir) in versions.into_iter().rev() {
            let rc = dir.join(arch).join("rc.exe");
            if rc.is_file() {
                return Some(rc);
            }
        }
    }
    None
}
