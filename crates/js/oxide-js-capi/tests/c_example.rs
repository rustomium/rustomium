//! Compiles `examples/hello.c` against the shared library and runs it.
//! Skipped (with a note) when no C compiler is found.

use std::path::{Path, PathBuf};
use std::process::Command;

/// Directories where cargo puts the library: `target/<profile>/deps` (test
/// builds) and `target/<profile>` (uplifted by `cargo build`).
fn lib_dirs() -> Vec<PathBuf> {
    let Ok(exe) = std::env::current_exe() else {
        return Vec::new();
    };
    exe.ancestors()
        .skip(1)
        .take(2)
        .map(Path::to_path_buf)
        .collect()
}

#[test]
fn c_example_compiles_and_runs() {
    let manifest = Path::new(env!("CARGO_MANIFEST_DIR"));
    let target = env!("OXJS_CAPI_TARGET");
    let msvc = target.contains("msvc");
    let lib_name = if msvc {
        "oxide_js_capi.dll.lib"
    } else if target.contains("apple") {
        "liboxide_js_capi.dylib"
    } else {
        "liboxide_js_capi.so"
    };
    let Some(dir) = lib_dirs().into_iter().find(|d| d.join(lib_name).exists()) else {
        eprintln!("skipped: {lib_name} was not built");
        return;
    };
    let lib = dir.join(lib_name);
    let compiler = match cc::Build::new()
        .target(target)
        .host(target)
        .opt_level(0)
        .debug(false)
        .cargo_metadata(false)
        .cargo_warnings(false)
        .try_get_compiler()
    {
        Ok(c) => c,
        Err(e) => {
            eprintln!("skipped: no C compiler ({e})");
            return;
        }
    };
    let out_dir = std::env::temp_dir().join(format!("oxide-js-capi-test-{}", std::process::id()));
    std::fs::create_dir_all(&out_dir).expect("temp dir");
    let exe = out_dir.join(if msvc { "hello.exe" } else { "hello" });
    let mut cmd = compiler.to_command();
    let include = manifest.join("include");
    let source = manifest.join("examples").join("hello.c");
    if msvc {
        cmd.arg("/nologo")
            .arg(format!("/I{}", include.display()))
            .arg(&source)
            .arg(format!("/Fe{}", exe.display()))
            .arg(format!("/Fo{}\\", out_dir.display()))
            .arg("/link")
            .arg(&lib);
    } else {
        cmd.arg(format!("-I{}", include.display()))
            .arg(&source)
            .arg("-o")
            .arg(&exe)
            .arg(format!("-L{}", dir.display()))
            .arg("-loxide_js_capi")
            .arg(format!("-Wl,-rpath,{}", dir.display()));
    }
    let status = match cmd.status() {
        Ok(s) => s,
        Err(e) => {
            eprintln!("skipped: cannot run the C compiler ({e})");
            return;
        }
    };
    assert!(status.success(), "compiling hello.c failed");

    // The DLL lives next to the import library.
    let path = std::env::var_os("PATH").unwrap_or_default();
    let mut paths = vec![dir.clone()];
    paths.extend(std::env::split_paths(&path));
    let output = Command::new(&exe)
        .env("PATH", std::env::join_paths(paths).expect("PATH"))
        .output()
        .expect("run hello");
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success() && stdout.starts_with("ok"),
        "hello.c failed: {stdout}{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let _ = std::fs::remove_dir_all(&out_dir);
}
