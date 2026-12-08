//! The GPU process (docs/design-gpu-process.md, stage 1) end to end: the
//! real browser with `--gpu-process`, driven over standard input
//! (`RUSTOMIUM_AUTOMATION=stdin`). Killing the GPU process leaves the
//! browser running; a new GPU process presents again (also after a
//! compositor scroll). A GPU process that keeps crashing on the GPU makes
//! the crash guard step down to the CPU, and one that crashes whatever it
//! does makes the browser render on the CPU itself.
//!
//! Windows only (the GPU process exists only there). Opens real windows,
//! so it is ignored by default:
//! `cargo test -p rustomium --test gpu_process -- --ignored`.

#![cfg(windows)]

use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use serde_json::Value;

#[allow(dead_code)] // `run` is not used here
mod support;

const TIMEOUT: Duration = Duration::from_secs(60);
const PAGE: &str = "data:text/html,<title>gp</title><body style=margin:0><h1>GPU process</h1>\
<div style=height:4000px;background:linear-gradient(red,blue)></div>";

/// The browser under automation; killed when dropped.
struct Browser {
    child: Child,
    stdin: Option<ChildStdin>,
    replies: mpsc::Receiver<String>,
    log: mpsc::Receiver<String>,
}

impl Drop for Browser {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Browser {
    fn launch(data: &Path, env: &[(&str, &str)]) -> Browser {
        let mut cmd = support::browser();
        cmd.env("RUSTOMIUM_DATA_DIR", data)
            .arg("--profile")
            .arg(data.join("profile"))
            .arg("--gpu-process")
            .arg(PAGE)
            .env("RUSTOMIUM_AUTOMATION", "stdin")
            .env_remove("RUSTOMIUM_GPU")
            .env_remove("RUSTOMIUM_GPU_PROCESS")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        for (k, v) in env {
            cmd.env(k, v);
        }
        let mut child = cmd.spawn().expect("the browser starts");
        let stdout = child.stdout.take().unwrap();
        let stderr = child.stderr.take().unwrap();
        let (log_tx, log) = mpsc::channel();
        std::thread::spawn(move || {
            for line in BufReader::new(stderr).lines().map_while(Result::ok) {
                eprintln!("[browser] {line}");
                let _ = log_tx.send(line);
            }
        });
        let (tx, replies) = mpsc::channel();
        std::thread::spawn(move || {
            for line in BufReader::new(stdout).lines().map_while(Result::ok) {
                if let Some(rest) = line.strip_prefix("rustomium-automation: ") {
                    let reply = rest.split_once(' ').map_or("", |(_, r)| r).to_owned();
                    let _ = tx.send(reply);
                }
            }
        });
        Browser {
            stdin: child.stdin.take(),
            child,
            replies,
            log,
        }
    }

    fn command(&mut self, line: &str) -> String {
        let stdin = self.stdin.as_mut().expect("stdin open");
        writeln!(stdin, "{line}").unwrap();
        stdin.flush().unwrap();
        let reply = self
            .replies
            .recv_timeout(TIMEOUT)
            .unwrap_or_else(|_| panic!("no reply to {line:?}"));
        assert!(!reply.starts_with("error"), "{line}: {reply}");
        reply
    }

    fn state(&mut self) -> Value {
        serde_json::from_str(&self.command("state")).expect("state JSON")
    }

    /// Waits until `ok(state)` holds.
    fn wait_for(&mut self, what: &str, ok: impl Fn(&Value) -> bool) -> Value {
        let deadline = Instant::now() + TIMEOUT;
        loop {
            let state = self.state();
            if ok(&state) {
                return state;
            }
            assert!(
                self.child.try_wait().unwrap().is_none(),
                "the browser exited while waiting for {what}"
            );
            assert!(Instant::now() < deadline, "{what}: {state}");
            std::thread::sleep(Duration::from_millis(100));
        }
    }

    /// Whether the browser logged a line containing `text` (waiting a
    /// little for its standard error to be read).
    fn logged(&self, text: &str) -> bool {
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            if let Ok(line) = self.log.recv_timeout(Duration::from_millis(100))
                && line.contains(text)
            {
                return true;
            }
        }
        false
    }

    fn quit(mut self) {
        let _ = self.command("quit");
        self.stdin.take();
        let deadline = Instant::now() + TIMEOUT;
        while self.child.try_wait().unwrap().is_none() {
            assert!(Instant::now() < deadline, "the browser did not exit");
            std::thread::sleep(Duration::from_millis(50));
        }
    }
}

fn presented(state: &Value) -> u64 {
    state["windows"][0]["gpu_presented"].as_u64().unwrap_or(0)
}

fn gpu_pid(state: &Value) -> Option<u64> {
    state["gpu_process"]["pid"].as_u64()
}

fn scratch(name: &str) -> PathBuf {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("gpu-process-{name}"));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn kill(pid: u64) {
    let status = std::process::Command::new("taskkill")
        .args(["/F", "/PID", &pid.to_string()])
        .stdout(Stdio::null())
        .status()
        .expect("taskkill");
    assert!(status.success(), "taskkill {pid}");
}

#[test]
#[ignore = "opens a window"]
fn browser_survives_a_killed_gpu_process_and_repaints() {
    let _gpu = support::gpu_lock();
    let data = scratch("kill");
    let mut b = Browser::launch(&data, &[]);
    let state = b.wait_for("first frames from the GPU process", |s| {
        gpu_pid(s).is_some() && presented(s) >= 2 && s["windows"][0]["tabs"][0]["loading"] == false
    });
    let first = gpu_pid(&state).unwrap();
    assert_ne!(first, u64::from(b.child.id()), "a separate process");
    kill(first);
    let state = b.wait_for("a new GPU process", |s| {
        gpu_pid(s).is_some_and(|p| p != first) && s["gpu_process"]["restarts"] == 1
    });
    let before = presented(&state);
    // The new process presents: a compositor scroll draws new frames.
    b.command("wheel 300 300 400");
    let state = b.wait_for("frames from the new GPU process", |s| presented(s) > before);
    assert_eq!(state["gpu_process"]["given_up"], false);
    assert!(
        state["gpu_process"]["path"]
            .as_str()
            .is_some_and(|p| !p.is_empty()),
        "{state}"
    );
    // The browser itself is fine: a new tab still renders.
    b.command("key ctrl+t");
    b.wait_for("a second tab", |s| {
        s["windows"][0]["tabs"]
            .as_array()
            .is_some_and(|t| t.len() == 2)
    });
    b.quit();
}

#[test]
#[ignore = "opens a window"]
fn crash_guard_steps_down_to_the_cpu_in_the_gpu_process() {
    let _gpu = support::gpu_lock();
    let data = scratch("guard");
    let mut b = Browser::launch(&data, &[("RUSTOMIUM_TEST_GPU_CRASH", "gpu")]);
    let state = b.wait_for("CPU presentation in the GPU process", |s| {
        presented(s) >= 1
            && s["gpu_process"]["path"]
                .as_str()
                .is_some_and(|p| p.starts_with("CPU"))
    });
    let restarts = state["gpu_process"]["restarts"].as_u64().unwrap();
    assert!((2..=6).contains(&restarts), "{state}");
    assert_eq!(state["gpu_process"]["given_up"], false);
    let status = std::fs::read_to_string(data.join("gpu-status.txt")).unwrap();
    assert!(status.starts_with("disabled "), "{status}");
    b.quit();
}

#[test]
#[ignore = "opens a window"]
fn browser_renders_itself_when_gpu_processes_keep_crashing() {
    let _gpu = support::gpu_lock();
    let data = scratch("give-up");
    let mut b = Browser::launch(&data, &[("RUSTOMIUM_TEST_GPU_CRASH", "always")]);
    let state = b.wait_for("the browser giving up on GPU processes", |s| {
        s["gpu_process"]["given_up"] == true
    });
    assert!(b.logged("rendering on the CPU in the browser"), "{state}");
    // The window presents itself now (no GPU process counter).
    let frames = state["windows"][0]["frames"].as_u64().unwrap();
    b.command("wheel 300 300 400");
    b.wait_for("frames rendered in the browser", |s| {
        s["windows"][0]["frames"].as_u64().unwrap() > frames
            && s["windows"][0]["gpu_presented"].is_null()
    });
    b.quit();
}
