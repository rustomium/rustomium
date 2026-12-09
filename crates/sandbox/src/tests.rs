//! Sandbox escape tests: this test binary re-executes itself as a
//! sandboxed child (filtered to [`escape_child`]) that tries to read the
//! user's profile and the system font directory (renderers get installed
//! fonts from the browser's font service, D-31), write a file and open a
//! TCP connection, and reports what succeeded. The same child without the
//! sandbox is the control.

use std::net::TcpListener;
use std::time::Duration;

use rustomium_ipc::{Endpoint, ProcessKind, ProcessLauncher, os};
use serde::{Deserialize, Serialize};

use super::*;

const ROLE_ENV: &str = "RUSTOMIUM_SANDBOX_TEST_ROLE";
/// The role of a child that locks down as the network service (macOS).
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
const NETWORK_ROLE: &str = "sandboxed-network";

/// The attempt that must succeed in the sandbox too.
const JIT_ATTEMPT: &str = "run JIT-generated code";
/// The attempt that must succeed in the sandbox too (Linux): background
/// compilation threads lower their own priority.
#[cfg(target_os = "linux")]
const OWN_PRIORITY_ATTEMPT: &str = "lower own thread priority";
/// The win32k attempt (Windows; renderers turn win32k system calls off).
#[cfg_attr(not(windows), allow(dead_code))]
const WIN32K_ATTEMPT: &str = "make a win32k system call";
/// An attempt an unsandboxed child cannot make either (macOS: writing a
/// sysctl needs root); only checked in the sandbox.
const SANDBOX_ONLY_ATTEMPTS: &[&str] = &["write a sysctl"];

#[derive(Debug, Serialize, Deserialize)]
struct Probe {
    /// A file in the user's profile (or home) the child must not read.
    secret_file: String,
    /// The profile/home directory itself.
    profile_dir: String,
    /// A directory where the child must not create files.
    write_dir: String,
    /// A local TCP port the child must not reach.
    port: u16,
    /// The system font directory and an installed font file in it
    /// (`None`: no fonts installed).
    fonts: Option<(String, String)>,
    /// A file outside the profile anyone may read (macOS: in `/tmp`).
    tmp_file: String,
    /// A Mach service the child looks up (macOS).
    mach_service: String,
}

/// The platform's system font directory and a font file in it.
fn installed_font() -> Option<(PathBuf, PathBuf)> {
    fn is_font(p: &std::path::Path) -> bool {
        p.extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| matches!(e.to_ascii_lowercase().as_str(), "ttf" | "otf" | "ttc"))
    }
    fn find(dir: &std::path::Path, depth: u32) -> Option<PathBuf> {
        let mut subdirs = Vec::new();
        for entry in std::fs::read_dir(dir).ok()?.flatten() {
            let path = entry.path();
            if path.is_dir() {
                subdirs.push(path);
            } else if is_font(&path) {
                return Some(path);
            }
        }
        if depth == 0 {
            return None;
        }
        subdirs.sort();
        subdirs.iter().find_map(|d| find(d, depth - 1))
    }
    let dirs: Vec<PathBuf> = if cfg!(windows) {
        std::env::var_os("WINDIR")
            .map(|w| vec![PathBuf::from(w).join("Fonts")])
            .unwrap_or_default()
    } else if cfg!(target_os = "macos") {
        vec!["/System/Library/Fonts".into(), "/Library/Fonts".into()]
    } else {
        vec!["/usr/share/fonts".into(), "/usr/local/share/fonts".into()]
    };
    dirs.into_iter().find_map(|d| find(&d, 4).map(|f| (d, f)))
}

#[derive(Debug, Serialize, Deserialize)]
enum Report {
    /// Attempt name and whether it succeeded, and the layers in force.
    Results(Vec<(String, bool)>, Vec<String>),
    LockdownFailed(String),
}

fn attempts(p: &Probe) -> Vec<(String, bool)> {
    let read_file = std::fs::read(&p.secret_file).is_ok();
    let list_profile = std::fs::read_dir(&p.profile_dir).is_ok();
    let write = std::fs::write(
        std::path::Path::new(&p.write_dir).join(format!("escape-{}.txt", std::process::id())),
        b"x",
    )
    .is_ok();
    // A renderer on its Windows lockdown token cannot even start Winsock
    // (the standard library panics then): that counts as refused.
    let connect = std::panic::catch_unwind(|| {
        std::net::TcpStream::connect_timeout(
            &([127, 0, 0, 1], p.port).into(),
            Duration::from_secs(2),
        )
        .is_ok()
    })
    .unwrap_or(false);
    // Starting another program must fail too (job / seccomp / Seatbelt).
    let spawn = std::process::Command::new(std::env::current_exe().unwrap_or_default())
        .arg("--version")
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .map(|mut c| {
            let _ = c.kill();
            let _ = c.wait();
        })
        .is_ok();
    // Renderers run JavaScript JIT code: generating and running machine
    // code must keep working inside the sandbox (no "arbitrary code
    // guard" / dynamic-code policy, mmap/mprotect with PROT_EXEC allowed by
    // seccomp, no hardened-runtime restriction).
    let jit =
        oxide_js_jit::supported() || !cfg!(any(target_arch = "x86_64", target_arch = "aarch64"));
    let mut out = vec![
        (JIT_ATTEMPT.into(), jit),
        ("read profile file".into(), read_file),
        ("list profile directory".into(), list_profile),
        ("write file".into(), write),
        ("tcp connect".into(), connect),
        ("spawn process".into(), spawn),
    ];
    #[cfg(windows)]
    out.push((WIN32K_ATTEMPT.into(), win32k_call()));
    #[cfg(target_os = "linux")]
    {
        // SAFETY: setpriority changes only the calling thread's nice value
        // (raising it needs no privilege); gettid has no preconditions.
        let (own, by_id) = unsafe {
            let own = libc::setpriority(libc::PRIO_PROCESS, 0, 10) == 0;
            // The same value again, addressed by thread id: how another
            // thread or process would be reached.
            let tid = libc::gettid() as libc::id_t;
            (own, libc::setpriority(libc::PRIO_PROCESS, tid, 10) == 0)
        };
        out.push((OWN_PRIORITY_ATTEMPT.into(), own));
        out.push(("set priority by thread id".into(), by_id));
    }
    #[cfg(target_os = "macos")]
    out.extend(mac::attempts(p));
    #[cfg(not(target_os = "macos"))]
    let _ = (&p.tmp_file, &p.mach_service);
    if let Some((dir, file)) = &p.fonts {
        out.push(("read font file".into(), std::fs::read(file).is_ok()));
        out.push((
            "list font directory".into(),
            std::fs::read_dir(dir).is_ok_and(|mut d| d.next().is_some()),
        ));
    }
    out
}

/// Makes a win32k system call that succeeds in any desktop session
/// (`NtUserGetDoubleClickTime`, the call behind `GetDoubleClickTime`):
/// through `user32.dll` where it loads, else through the system call stub
/// in `win32u.dll` (a renderer on its lockdown token can load neither; the
/// child loads `win32u.dll` before it locks down). Whether it returned a
/// double-click time.
#[cfg(windows)]
fn win32k_call() -> bool {
    use windows_sys::Win32::System::LibraryLoader::{
        GetModuleHandleW, GetProcAddress, LoadLibraryW,
    };
    let wide = |s: &str| s.encode_utf16().chain([0]).collect::<Vec<u16>>();
    let call = |module, name: &std::ffi::CStr| {
        // SAFETY: `module` is a loaded module; the name is NUL-terminated.
        let f = unsafe { GetProcAddress(module, name.as_ptr().cast()) };
        f.is_some_and(|f| {
            // SAFETY: both functions take no arguments and return a u32.
            let f: unsafe extern "system" fn() -> u32 = unsafe { std::mem::transmute(f) };
            // SAFETY: as above.
            unsafe { f() != 0 }
        })
    };
    // Without the policy, the stub must not run before user32 set the
    // process up (win32k ends such a process); with it, it fails cleanly.
    let disabled = windows::win32k_disabled();
    // SAFETY: NUL-terminated name.
    let user32 = unsafe { LoadLibraryW(wide("user32.dll").as_ptr()) };
    if !user32.is_null() {
        return call(user32, c"GetDoubleClickTime");
    }
    // SAFETY: NUL-terminated name; no reference is taken.
    let win32u = unsafe { GetModuleHandleW(wide("win32u.dll").as_ptr()) };
    if win32u.is_null() || !disabled {
        return false;
    }
    call(win32u, c"NtUserGetDoubleClickTime")
}

/// The child side; a no-op unless started by `run_probe`.
#[test]
fn escape_child() {
    let Ok(role) = std::env::var(ROLE_ENV) else {
        return;
    };
    let link = os::child_link().expect("bootstrap link");
    let mut applied = Vec::new();
    // The win32k probe's system call stub, loaded while files can still be
    // read (loading it makes no win32k call).
    #[cfg(windows)]
    {
        let name: Vec<u16> = "win32u.dll".encode_utf16().chain([0]).collect();
        // SAFETY: NUL-terminated name.
        let _ = unsafe { windows_sys::Win32::System::LibraryLoader::LoadLibraryW(name.as_ptr()) };
    }
    if role.starts_with("sandboxed") {
        // Windows children are sandboxed at creation; others lock down now.
        // (The test harness has started threads, so Linux namespaces are
        // skipped; Landlock and seccomp apply to all threads.)
        let kind = if role == NETWORK_ROLE {
            ProcessKind::Network
        } else {
            ProcessKind::Renderer
        };
        match lockdown(kind) {
            Ok(r) => {
                applied = r.applied.iter().map(|s| s.to_string()).collect();
                applied.extend(r.skipped.iter().map(|s| format!("not in force: {s}")));
            }
            Err(e) => {
                let ep: Endpoint<Report, Probe> = link.into_endpoint().expect("endpoint");
                let _ = ep.sender.send(Report::LockdownFailed(e.to_string()));
                return;
            }
        }
    }
    let ep: Endpoint<Report, Probe> = link.into_endpoint().expect("endpoint");
    let probe = ep.receiver.recv().expect("probe");
    ep.sender
        .send(Report::Results(attempts(&probe), applied))
        .expect("report");
}

fn home_dir() -> PathBuf {
    std::env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" })
        .map(PathBuf::from)
        .expect("home directory")
}

fn run_probe(sandboxed: bool) -> (Vec<(String, bool)>, Vec<String>) {
    run_probe_with(sandboxed, &[])
}

/// [`run_probe`] with extra environment variables for the child.
fn run_probe_with(sandboxed: bool, env: &[(&str, &str)]) -> (Vec<(String, bool)>, Vec<String>) {
    let role = if sandboxed { "sandboxed" } else { "control" };
    run_probe_as(role, env, "com.apple.system.notification_center")
}

/// A child of `role` (`control`, `sandboxed`, [`NETWORK_ROLE`]) with extra
/// environment variables, which looks up the Mach service `mach_service`.
fn run_probe_as(
    role: &str,
    env: &[(&str, &str)],
    mach_service: &str,
) -> (Vec<(String, bool)>, Vec<String>) {
    let sandboxed = role != "control";
    // Unique names: the tests run in parallel in one process.
    static NEXT: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
    let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    // A secret in the profile: the temp directory lives there on Windows;
    // on Unix use a dot-directory under $HOME.
    let dir = if cfg!(windows) {
        std::env::temp_dir()
    } else {
        home_dir().join(".rustomium-sandbox-test")
    };
    std::fs::create_dir_all(&dir).expect("test dir");
    let secret = dir.join(format!("secret-{}-{n}.txt", std::process::id()));
    std::fs::write(&secret, b"secret").expect("secret file");
    // A file anyone may read, outside the profile (`/tmp` is `/private/tmp`).
    let tmp_file = if cfg!(target_os = "macos") {
        PathBuf::from("/private/tmp")
    } else {
        std::env::temp_dir()
    }
    .join(format!("rustomium-sandbox-{}-{n}.txt", std::process::id()));
    std::fs::write(&tmp_file, b"tmp").expect("tmp file");
    let listener = TcpListener::bind("127.0.0.1:0").expect("listener");
    let port = listener.local_addr().expect("addr").port();

    let mut launcher = OsProcessLauncher::current_exe()
        .expect("exe")
        .sandboxed(sandboxed)
        .with_args(vec![
            "tests::escape_child".into(),
            "--exact".into(),
            "--nocapture".into(),
            "--test-threads=1".into(),
        ])
        .env(ROLE_ENV, role);
    for (k, v) in env {
        launcher = launcher.env(*k, *v);
    }
    let child = launcher
        .launch::<Probe, Report>(ProcessKind::Renderer, |_| {})
        .expect("launch");
    child
        .endpoint
        .sender
        .send(Probe {
            secret_file: secret.to_string_lossy().into_owned(),
            profile_dir: home_dir().to_string_lossy().into_owned(),
            write_dir: dir.to_string_lossy().into_owned(),
            port,
            fonts: installed_font().map(|(d, f)| {
                (
                    d.to_string_lossy().into_owned(),
                    f.to_string_lossy().into_owned(),
                )
            }),
            tmp_file: tmp_file.to_string_lossy().into_owned(),
            mach_service: mach_service.into(),
        })
        .expect("send probe");
    let report = child
        .endpoint
        .receiver
        .recv_timeout(Duration::from_secs(60));
    let report = match report {
        Ok(Some(r)) => r,
        other => panic!("no report from child ({other:?}): {:?}", child.join()),
    };
    let _ = std::fs::remove_file(&secret);
    let _ = std::fs::remove_file(&tmp_file);
    for entry in std::fs::read_dir(&dir).into_iter().flatten().flatten() {
        if entry.file_name().to_string_lossy().starts_with("escape-") {
            let _ = std::fs::remove_file(entry.path());
        }
    }
    child.join();
    match report {
        Report::Results(r, applied) => (r, applied),
        Report::LockdownFailed(e) => panic!("lockdown failed: {e}"),
    }
}

#[test]
fn unsandboxed_control_can_do_everything() {
    let (results, _) = run_probe(false);
    for (name, ok) in &results {
        if SANDBOX_ONLY_ATTEMPTS.contains(&name.as_str()) {
            continue;
        }
        assert!(*ok, "control child could not {name}: {results:?}");
    }
}

#[test]
fn sandboxed_renderer_cannot_escape() {
    let (results, applied) = run_probe(true);
    eprintln!("sandbox layers: {applied:?}");
    #[cfg(windows)]
    assert!(
        applied.iter().any(|a| a == "win32k-lockdown"),
        "renderers run without win32k system calls: {applied:?}"
    );
    #[cfg(target_os = "macos")]
    assert!(
        applied.iter().any(|a| a == "seatbelt-deny-default"),
        "{applied:?}"
    );
    for (name, ok) in &results {
        #[cfg(target_os = "linux")]
        if name == OWN_PRIORITY_ATTEMPT {
            assert!(*ok, "sandboxed child cannot {name} (layers {applied:?})");
            continue;
        }
        if name == JIT_ATTEMPT {
            assert!(*ok, "sandboxed child cannot {name} (layers {applied:?})");
            continue;
        }
        // On Linux kernels without Landlock the file checks cannot be
        // enforced (seccomp still blocks sockets and exec).
        let file_check =
            name.contains("profile") || name.contains("write") || name.contains("font");
        if cfg!(target_os = "linux") && file_check && !applied.iter().any(|a| a == "landlock") {
            continue;
        }
        assert!(
            !*ok,
            "sandboxed child could {name}: {results:?} (layers {applied:?})"
        );
    }
}

/// Where unprivileged user namespaces are restricted (simulated), a
/// renderer still runs with the other layers, which still stop every
/// escape, and the report says why the namespaces are missing.
#[cfg(target_os = "linux")]
#[test]
fn renderer_without_user_namespaces_keeps_other_layers() {
    let (results, applied) = run_probe_with(true, &[(linux::FORCE_NO_USERNS_ENV, "1")]);
    assert!(
        applied
            .iter()
            .any(|a| a.starts_with("not in force: namespaces (unshare: refused")),
        "{applied:?}"
    );
    assert!(!applied.iter().any(|a| a == "namespaces"), "{applied:?}");
    assert!(applied.iter().any(|a| a == "seccomp"), "{applied:?}");
    for (name, ok) in &results {
        if name == JIT_ATTEMPT || name == OWN_PRIORITY_ATTEMPT {
            assert!(*ok, "sandboxed child cannot {name} (layers {applied:?})");
            continue;
        }
        let file_check =
            name.contains("profile") || name.contains("write") || name.contains("font");
        if file_check && !applied.iter().any(|a| a == "landlock") {
            continue;
        }
        assert!(
            !*ok,
            "sandboxed child could {name}: {results:?} (layers {applied:?})"
        );
    }
}

/// A renderer the OS cannot start in its sandbox (simulated: the child
/// exits with STATUS_DLL_INIT_FAILED at the two strongest tiers) is
/// started again one tier weaker each time, still sandboxed, and the
/// launcher keeps that tier.
#[cfg(windows)]
#[test]
fn renderer_that_cannot_start_falls_back_one_tier() {
    let (results, applied) = run_probe_with(true, &[(fallback::FORCE_FAIL_ENV, "2")]);
    assert_eq!(
        applied,
        ["appcontainer", "low-integrity", "job"],
        "{results:?}"
    );
    for (name, ok) in &results {
        let allowed = name == JIT_ATTEMPT || name.contains("font") || name == WIN32K_ATTEMPT;
        assert!(
            allowed || !*ok,
            "weakened sandbox let the child {name}: {results:?}"
        );
    }
}

/// When no tier works the child's own exit is reported, nothing runs
/// unsandboxed.
#[cfg(windows)]
#[test]
fn renderer_that_cannot_start_at_any_tier_is_reported() {
    let launcher = OsProcessLauncher::current_exe()
        .expect("exe")
        .with_args(vec![
            "tests::escape_child".into(),
            "--exact".into(),
            "--test-threads=1".into(),
        ])
        .env(ROLE_ENV, "sandboxed")
        .env(fallback::FORCE_FAIL_ENV, "99");
    let child = launcher
        .launch::<Probe, Report>(ProcessKind::Renderer, |_| {})
        .expect("launch");
    let exit = child.join();
    assert!(format!("{exit:?}").contains("0xc0000142"), "{exit:?}");
    assert_eq!(launcher.session.tier(Level::Strict), 4);
}

/// The win32k lockdown is the outermost layer of renderers: the first one
/// to go when a renderer cannot start (here: the child exits at tier 0
/// only), leaving the lockdown token; other kinds never get it.
#[cfg(windows)]
#[test]
fn win32k_lockdown_is_dropped_first() {
    let (results, applied) = run_probe_with(true, &[(fallback::FORCE_FAIL_ENV, "1")]);
    assert_eq!(
        applied,
        ["appcontainer", "lockdown-token", "low-integrity", "job"],
        "{results:?}"
    );
    let strict = |kind, tier| fallback::config(Level::Strict, kind, tier);
    assert_eq!(
        strict(ProcessKind::Renderer, 0),
        Some(fallback::Config::AppContainerLockdownWin32k)
    );
    assert_eq!(
        strict(ProcessKind::Utility, 0),
        Some(fallback::Config::AppContainer)
    );
    assert_eq!(
        fallback::weaker(Level::Strict, ProcessKind::Renderer, 0),
        Some(1)
    );
    assert_eq!(
        fallback::weaker(Level::Strict, ProcessKind::Utility, 0),
        Some(3)
    );
}

/// Role of the test process that starts the `console_child` example from
/// its console.
#[cfg(windows)]
const CONSOLE_ROLE_ENV: &str = "RUSTOMIUM_SANDBOX_TEST_CONSOLE";

/// The `console_child` example (built by `cargo test` with the tests).
#[cfg(windows)]
fn console_child_exe() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    // target/<profile>/deps/<test>.exe -> target/<profile>/examples/
    let exe = exe
        .parent()?
        .parent()?
        .join("examples")
        .join("console_child.exe");
    exe.is_file().then_some(exe)
}

/// The middle process of [`sandboxed_child_starts_from_a_console`]: a test
/// process in a console of its own (without a window) that starts the
/// `console_child` example, a GUI-subsystem program like `rustomium.exe`
/// that attaches to this console and starts a sandboxed child.
#[cfg(windows)]
#[test]
fn console_parent() {
    let Some(report) = std::env::var_os(CONSOLE_ROLE_ENV) else {
        return;
    };
    let exe = console_child_exe().expect("console_child example");
    let status = std::process::Command::new(exe)
        .arg(&report)
        .status()
        .expect("console_child runs");
    println!("console_child: {status:?}");
}

/// A sandboxed child of a browser whose standard error is a console (started
/// from cmd.exe or PowerShell in a console window) starts: a console handle
/// passed to an AppContainer child made it die in kernel32's initialization
/// with STATUS_DLL_INIT_FAILED (0xC0000142).
#[cfg(windows)]
#[test]
fn sandboxed_child_starts_from_a_console() {
    use std::os::windows::process::CommandExt;
    // A console of its own without a window.
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    if console_child_exe().is_none() {
        eprintln!("skipped: the console_child example is not built");
        return;
    }
    let report = std::env::temp_dir().join(format!(
        "rustomium-console-child-{}.txt",
        std::process::id()
    ));
    let _ = std::fs::remove_file(&report);
    let out = std::process::Command::new(std::env::current_exe().expect("exe"))
        .args([
            "tests::console_parent",
            "--exact",
            "--nocapture",
            "--test-threads=1",
        ])
        .env(CONSOLE_ROLE_ENV, &report)
        .creation_flags(CREATE_NO_WINDOW)
        .stdin(std::process::Stdio::null())
        .output()
        .expect("console parent runs");
    let result = std::fs::read_to_string(&report).unwrap_or_default();
    let _ = std::fs::remove_file(&report);
    assert!(
        out.status.success() && result.starts_with("OK"),
        "{result}
{:?}
{}
{}",
        out.status,
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn process_type_switches() {
    let args = |a: &[&str]| a.iter().map(|s| s.to_string()).collect::<Vec<_>>();
    assert_eq!(
        child_process_type(&args(&["--process-type=renderer"])),
        Some((ProcessKind::Renderer, true))
    );
    assert_eq!(
        child_process_type(&args(&["--process-type=network", "--no-sandbox"])),
        Some((ProcessKind::Network, false))
    );
    assert_eq!(child_process_type(&args(&["--process-type=bogus"])), None);
    assert_eq!(
        child_process_type(&args(&["--process-type=media"])),
        Some((ProcessKind::Utility, true))
    );
    assert_eq!(
        child_process_role(&args(&["--process-type=media", "--no-sandbox"])),
        Some(MEDIA_PROCESS_TYPE)
    );
    assert_eq!(Level::for_kind(ProcessKind::Utility), Some(Level::Strict));
    assert_eq!(child_process_type(&args(&["https://example.com"])), None);
    assert_eq!(Level::for_kind(ProcessKind::Browser), None);
    assert_eq!(Level::for_kind(ProcessKind::Renderer), Some(Level::Strict));
    assert_eq!(Level::for_kind(ProcessKind::Gpu), Some(Level::Gpu));
    assert!(
        Level::Gpu.memory_limit() > Level::Medium.memory_limit()
            || cfg!(target_pointer_width = "32")
    );
}

/// The GPU process gets a limited low-integrity token (no AppContainer,
/// no win32k lockdown), then the medium-integrity one.
#[cfg(windows)]
#[test]
fn gpu_level_tiers() {
    let gpu = |tier| fallback::config(Level::Gpu, ProcessKind::Gpu, tier);
    assert_eq!(gpu(0), Some(fallback::Config::LowIntegrity));
    assert_eq!(gpu(1), Some(fallback::Config::MediumIntegrity));
    assert_eq!(gpu(2), None);
    assert!(!gpu(0).unwrap().layers().contains(&"win32k-lockdown"));
}

/// The legacy allow-default profile (`RUSTOMIUM_SEATBELT_LEGACY=1`)
/// still applies and keeps its denials; what only the deny-default
/// profile denies (other files, Mach services, sysctls, DNS) is not
/// checked.
#[cfg(target_os = "macos")]
#[test]
fn legacy_seatbelt_profile_still_applies() {
    let (results, applied) = run_probe_with(true, &[("RUSTOMIUM_SEATBELT_LEGACY", "1")]);
    assert!(
        applied.iter().any(|a| a == "seatbelt-legacy"),
        "{applied:?}"
    );
    for (name, ok) in &results {
        if name == JIT_ATTEMPT {
            assert!(*ok, "legacy sandbox: cannot {name}");
            continue;
        }
        if mac::DENY_DEFAULT_ONLY.contains(&name.as_str()) {
            continue;
        }
        assert!(!*ok, "legacy sandbox let the child {name}: {results:?}");
    }
}

/// The network service's profile: IP sockets and DNS work; writes, child
/// processes and Mach services outside its list do not.
#[cfg(target_os = "macos")]
#[test]
fn sandboxed_network_service_reaches_the_network_only() {
    let (results, applied) =
        run_probe_as(NETWORK_ROLE, &[], "com.apple.coreservices.launchservicesd");
    assert!(
        applied.iter().any(|a| a == "seatbelt-deny-default"),
        "{applied:?}"
    );
    let get = |name: &str| {
        results
            .iter()
            .find(|(n, _)| n == name)
            .map(|(_, ok)| *ok)
            .unwrap_or_else(|| panic!("no attempt {name}: {results:?}"))
    };
    for allowed in [
        "tcp connect",
        "resolve a host name",
        "read profile file",
        "read file in /tmp",
    ] {
        assert!(
            get(allowed),
            "network service cannot {allowed}: {results:?}"
        );
    }
    for denied in [
        "write file",
        "spawn process",
        "look up a Mach service",
        "write a sysctl",
    ] {
        assert!(!get(denied), "network service could {denied}: {results:?}");
    }
}

/// macOS-only attempts: what the deny-default profile denies beyond the
/// legacy one.
#[cfg(target_os = "macos")]
mod mac {
    use std::ffi::{CStr, CString, c_char, c_int, c_void};
    use std::net::ToSocketAddrs;

    use super::Probe;

    /// Attempts the legacy profile allows.
    pub(super) const DENY_DEFAULT_ONLY: &[&str] = &[
        "read file in /tmp",
        "look up a Mach service",
        "list processes (sysctl kern.proc)",
        "resolve a host name",
    ];

    unsafe extern "C" {
        static bootstrap_port: u32;
        fn bootstrap_look_up(bp: u32, name: *const c_char, sp: *mut u32) -> c_int;
        fn sysctlbyname(
            name: *const c_char,
            oldp: *mut c_void,
            oldlenp: *mut usize,
            newp: *mut c_void,
            newlen: usize,
        ) -> c_int;
    }

    fn mach_lookup(name: &str) -> bool {
        let Ok(name) = CString::new(name) else {
            return false;
        };
        let mut port = 0u32;
        // SAFETY: `bootstrap_port` is libSystem's bootstrap port of this
        // task; `name` is NUL-terminated and `port` a valid out-pointer.
        unsafe { bootstrap_look_up(bootstrap_port, name.as_ptr(), &mut port) == 0 && port != 0 }
    }

    fn sysctl_readable(name: &CStr) -> bool {
        let mut len = 0usize;
        // SAFETY: a size query: no output buffer, `len` is a valid
        // out-pointer, nothing is written.
        unsafe {
            sysctlbyname(
                name.as_ptr(),
                std::ptr::null_mut(),
                &mut len,
                std::ptr::null_mut(),
                0,
            ) == 0
        }
    }

    /// Writes `kern.maxfilesperproc` back with its own value.
    fn sysctl_write() -> bool {
        let name = c"kern.maxfilesperproc";
        let mut value: c_int = 0;
        let mut len = std::mem::size_of::<c_int>();
        // SAFETY: `value` holds `len` bytes; nothing else is passed.
        let read = unsafe {
            sysctlbyname(
                name.as_ptr(),
                (&raw mut value).cast(),
                &mut len,
                std::ptr::null_mut(),
                0,
            )
        };
        if read != 0 {
            // Unreadable (denied): try a write of some value anyway.
            value = 10240;
        }
        // SAFETY: `value` is a valid `c_int` of the size passed.
        unsafe {
            sysctlbyname(
                name.as_ptr(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                (&raw mut value).cast(),
                std::mem::size_of::<c_int>(),
            ) == 0
        }
    }

    pub(super) fn attempts(p: &Probe) -> Vec<(String, bool)> {
        vec![
            (
                "read file in /tmp".into(),
                std::fs::read(&p.tmp_file).is_ok(),
            ),
            (
                "look up a Mach service".into(),
                mach_lookup(&p.mach_service),
            ),
            (
                "list processes (sysctl kern.proc)".into(),
                sysctl_readable(c"kern.proc.all"),
            ),
            ("write a sysctl".into(), sysctl_write()),
            (
                "resolve a host name".into(),
                ("example.com", 443)
                    .to_socket_addrs()
                    .is_ok_and(|mut a| a.next().is_some()),
            ),
        ]
    }
}

#[cfg(target_os = "linux")]
#[test]
fn landlock_paths_leave_out_fonts() {
    let paths = linux::strict_read_paths();
    assert!(
        paths
            .iter()
            .all(|p| !p.to_string_lossy().to_ascii_lowercase().contains("font")),
        "{paths:?}"
    );
    assert!(!paths.iter().any(|p| p == std::path::Path::new("/usr")));
    if std::path::Path::new("/usr/lib").exists() {
        assert!(paths.iter().any(|p| p == std::path::Path::new("/usr/lib")));
    }
}
