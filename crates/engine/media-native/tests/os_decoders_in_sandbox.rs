//! Media design spike (docs/design-media.md §10, §12 risks, §15): do the OS
//! decoders work inside the media process's sandbox?
//!
//! This test binary re-executes itself as a child (filtered to
//! [`probe_child`]) through the real sandboxed launcher with the media
//! process's kind ([`ProcessKind::Utility`], `Level::Strict`: on Windows an
//! AppContainer without capabilities plus a job object, the renderer's
//! sandbox). The child probes every OS decoder and reports what worked and
//! where it failed; the same child without the sandbox is the control.
//!
//! The test asserts nothing about the sandboxed results: they are the
//! spike's finding, printed for the record (`--nocapture`). It does assert
//! that probing never crashes either child and that the control finds an
//! H.264 decoder on Windows editions that have Media Foundation.

use std::time::Duration;

use rustomium_ipc::{Endpoint, ProcessKind, ProcessLauncher, os};
use rustomium_media_native::{OsCodec, ProbeStage, probe_os_decoder, probe_os_hardware_decoder};
use rustomium_sandbox::OsProcessLauncher;
use serde::{Deserialize, Serialize};

type ProbeResult = Result<(String, bool, Vec<String>), (String, i32)>;

const ROLE_ENV: &str = "RUSTOMIUM_MEDIA_PROBE_ROLE";

#[derive(Debug, Serialize, Deserialize)]
enum Report {
    /// Whether the child runs in an AppContainer, then per codec (and per
    /// "hardware only" probe): `Ok((name, hardware, outputs))` or
    /// `Err((stage, code))`.
    Results(bool, Vec<(String, ProbeResult)>),
    LockdownFailed(String),
}

fn probe_all() -> Report {
    let mut results = Vec::new();
    for c in OsCodec::ALL {
        let r = probe_os_decoder(c)
            .map(|i| (i.name, i.hardware, i.outputs))
            .map_err(|e| (format!("{:?}", e.stage), e.code));
        results.push((format!("{c:?}"), r));
        let r = probe_os_hardware_decoder(c)
            .map(|i| (i.name, i.hardware, i.outputs))
            .map_err(|e| (format!("{:?}", e.stage), e.code));
        results.push((format!("{c:?} (hardware only)"), r));
    }
    Report::Results(in_appcontainer(), results)
}

/// Whether this process runs in an AppContainer (Windows).
fn in_appcontainer() -> bool {
    #[cfg(windows)]
    {
        use windows::Win32::Foundation::{CloseHandle, HANDLE};
        use windows::Win32::Security::{GetTokenInformation, TOKEN_QUERY, TokenIsAppContainer};
        use windows::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};
        let mut token = HANDLE::default();
        // SAFETY: the pseudo handle of this process; valid out-pointer.
        if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) }.is_err() {
            return false;
        }
        let mut value = 0u32;
        let mut len = 0u32;
        // SAFETY: a token opened for query; a 4-byte buffer for the
        // `TokenIsAppContainer` DWORD.
        let ok = unsafe {
            GetTokenInformation(
                token,
                TokenIsAppContainer,
                Some((&raw mut value).cast()),
                4,
                &mut len,
            )
        }
        .is_ok();
        // SAFETY: the token handle opened above.
        let _ = unsafe { CloseHandle(token) };
        ok && value != 0
    }
    #[cfg(not(windows))]
    {
        false
    }
}

/// The child side; a no-op unless started by `run_probe`.
#[test]
fn probe_child() {
    let Ok(role) = std::env::var(ROLE_ENV) else {
        return;
    };
    let link = os::child_link().expect("bootstrap link");
    let ep: Endpoint<Report, ()> = link.into_endpoint().expect("endpoint");
    if role == "sandboxed"
        && let Err(e) = rustomium_sandbox::lockdown(ProcessKind::Utility)
    {
        let _ = ep.sender.send(Report::LockdownFailed(e.to_string()));
        return;
    }
    // Probe on a fresh thread, as the media process's decoder threads will
    // (COM is initialized per thread).
    let report = std::thread::spawn(probe_all).join().expect("probe thread");
    ep.sender.send(report).expect("report");
}

fn run_probe(sandboxed: bool) -> Report {
    let launcher = OsProcessLauncher::current_exe()
        .expect("exe")
        .sandboxed(sandboxed)
        .with_args(vec![
            "probe_child".into(),
            "--exact".into(),
            "--nocapture".into(),
            "--test-threads=1".into(),
        ])
        .env(ROLE_ENV, if sandboxed { "sandboxed" } else { "control" });
    let child = launcher
        .launch::<(), Report>(ProcessKind::Utility, |_| {})
        .expect("launch");
    let report = child
        .endpoint
        .receiver
        .recv_timeout(Duration::from_secs(120));
    let report = match report {
        Ok(Some(r)) => r,
        other => panic!("no report from child ({other:?}): {:?}", child.join()),
    };
    child.join();
    report
}

fn print(what: &str, report: &Report) {
    eprintln!("{what}:");
    match report {
        Report::Results(appcontainer, results) => {
            eprintln!("  AppContainer: {appcontainer}");
            for (codec, r) in results {
                eprintln!("  {codec}: {r:?}");
            }
        }
        Report::LockdownFailed(e) => eprintln!("  lockdown failed: {e}"),
    }
}

#[test]
fn os_decoders_with_and_without_the_media_sandbox() {
    let control = run_probe(false);
    print("unsandboxed control", &control);
    let sandboxed = run_probe(true);
    print("media sandbox (Utility, Strict)", &sandboxed);
    if let Report::LockdownFailed(e) = &sandboxed {
        panic!("lockdown failed: {e}");
    }
    if cfg!(windows) && std::env::var_os("RUSTOMIUM_NO_APPCONTAINER").is_none() {
        assert!(
            matches!(sandboxed, Report::Results(true, _)),
            "the media sandbox child must run in an AppContainer"
        );
    }
    let Report::Results(_, results) = &control else {
        panic!("control: {control:?}");
    };
    let h264 = &results[0];
    assert_eq!(h264.0, "H264");
    if cfg!(windows) {
        // Windows N without the Media Feature Pack has no mfplat.dll.
        if let Err((stage, _)) = &h264.1 {
            assert_eq!(
                stage,
                &format!("{:?}", ProbeStage::LoadLibrary),
                "the unsandboxed control should find the H.264 decoder"
            );
        }
    } else if cfg!(all(target_os = "linux", target_pointer_width = "64")) {
        // FFmpeg (dlopen): not installed, or without its H.264 decoder.
        if let Err((stage, _)) = &h264.1 {
            assert!(
                [ProbeStage::LoadLibrary, ProbeStage::NoDecoder]
                    .iter()
                    .any(|s| &format!("{s:?}") == stage),
                "unexpected probe failure {stage}"
            );
        } else {
            // What works unsandboxed must work in the media sandbox too.
            let Report::Results(_, boxed) = &sandboxed else {
                unreachable!()
            };
            assert!(
                boxed[0].1.is_ok(),
                "H.264 fails in the sandbox: {:?}",
                boxed[0]
            );
        }
    } else {
        assert!(matches!(&h264.1, Err((s, 0)) if s == "Unsupported"));
    }
}
