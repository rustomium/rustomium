//! The GPU process (docs/design-gpu-process.md, stages 1 and 2) end to end: the
//! real browser with `--gpu-process`, driven over standard input
//! (`RUSTOMIUM_AUTOMATION=stdin`). Killing the GPU process leaves the
//! browser running; a new GPU process presents again (also after a
//! compositor scroll). A GPU process that keeps crashing on the GPU makes
//! the crash guard step down to the CPU, and one that crashes whatever it
//! does makes the browser render on the CPU itself. Frames go through
//! shared memory, the display clock paces them while something moves and
//! stops when nothing does, and the Settings switch turns the GPU process
//! on and off for the next start.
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
const PAGE: &str = "data:text/html,<title>gp</title><body%20style=margin:0><h1>GPU%20process</h1>\
<div%20style=height:4000px;background:linear-gradient(red,blue)></div>";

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
        Browser::launch_with(data, env, Some("--gpu-process"), PAGE)
    }

    /// The browser with `flag` (`--gpu-process`, `--in-process-gpu` or
    /// none: the profile's preference) showing `url`.
    fn launch_with(data: &Path, env: &[(&str, &str)], flag: Option<&str>, url: &str) -> Browser {
        let mut cmd = support::browser();
        cmd.env("RUSTOMIUM_DATA_DIR", data)
            .arg("--profile")
            .arg(data.join("profile"));
        if let Some(flag) = flag {
            cmd.arg(flag);
        }
        cmd.arg(url)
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

#[test]
#[ignore = "opens a window"]
fn frames_use_shared_memory_and_the_display_clock() {
    let _gpu = support::gpu_lock();
    let data = scratch("pacing");
    // A page that draws every animation frame.
    let animated = "data:text/html,<div%20id=d>0</div><script>(function%20f(){                    d.textContent=performance.now();requestAnimationFrame(f)})()</script>";
    let mut b = Browser::launch_with(&data, &[], Some("--gpu-process"), animated);
    let state = b.wait_for("frames paced by the display clock", |s| {
        s["gpu_process"]["pacing"] == true
            && s["gpu_process"]["begin_frames"].as_u64().unwrap() > 10
            && presented(s) > 10
    });
    assert_eq!(state["gpu_process"]["inline_frames"], 0, "{state}");
    assert!(
        state["gpu_process"]["shared_frames"].as_u64().unwrap() >= presented(&state),
        "{state}"
    );
    // A static page: the clock stops.
    b.command(&format!("open {PAGE}"));
    b.wait_for("the static page", |s| {
        s["windows"][0]["tabs"].as_array().is_some_and(|tabs| {
            tabs.iter()
                .any(|t| t["title"] == "gp" && t["loading"] == false)
        })
    });
    let idle = b.wait_for("the display clock to stop", |s| {
        s["gpu_process"]["pacing"] == false
    });
    // (A tick or two already on the way when the browser said stop may
    // still arrive; a running clock would send about 60 a second.)
    std::thread::sleep(Duration::from_secs(1));
    let later = b.state();
    let ticks = |s: &Value| s["gpu_process"]["begin_frames"].as_u64().unwrap();
    assert!(
        ticks(&later) <= ticks(&idle) + 3,
        "no ticks while idle: {idle} {later}"
    );
    b.quit();
}

/// Animations that change nothing on screen: of a `display: none` box,
/// of `visibility: hidden` ones, of a box scaled to nothing, one that
/// finished.
const HIDDEN_ANIMATIONS: &str = "<!doctype html><title>idle</title><style>
@keyframes p { from { opacity: .2; transform: scale(.5) } to { opacity: 1; transform: scale(1) } }
@keyframes z { from { opacity: 0; transform: scale(0) } to { opacity: .5; transform: scale(0) } }
.a { width: 50px; height: 50px; background: red; animation: p 1s infinite }
</style><h1>Idle</h1>
<div style=\"display: none\"><div class=a></div></div>
<div class=a style=\"visibility: hidden\"></div>
<section style=\"visibility: hidden\"><div class=a></div></section>
<div class=a style=\"animation: z 1s infinite\"></div>
<div class=a style=\"animation: p .2s 2 forwards\"></div>";

/// An idle page whose animations change nothing on screen draws no
/// frames, with the GPU process and without it (the window's frame count
/// stays flat, and the display clock stops).
#[test]
#[ignore = "opens a window"]
fn hidden_animations_draw_no_frames() {
    let _gpu = support::gpu_lock();
    for flag in ["--gpu-process", "--in-process-gpu"] {
        let data = scratch(&format!("idle{flag}"));
        let page = data.join("idle.html");
        std::fs::write(&page, HIDDEN_ANIMATIONS).unwrap();
        let url = format!("file:///{}", page.display().to_string().replace('\\', "/"));
        let mut b = Browser::launch_with(&data, &[], Some(flag), &url);
        b.wait_for("the page", |s| {
            s["windows"][0]["frames"].as_u64().unwrap_or(0) > 0
                && s["windows"][0]["tabs"][0]["title"] == "idle"
                && s["windows"][0]["tabs"][0]["loading"] == false
        });
        // The finished animation ends, the clock winds down.
        std::thread::sleep(Duration::from_secs(2));
        let frames = |s: &Value| s["windows"][0]["frames"].as_u64().unwrap();
        let before = b.state();
        std::thread::sleep(Duration::from_secs(3));
        let after = b.state();
        assert!(
            frames(&after) <= frames(&before) + 1,
            "{flag}: frames while idle: {before} {after}"
        );
        if flag == "--gpu-process" {
            assert_eq!(after["gpu_process"]["pacing"], false, "{after}");
            let ticks = |s: &Value| s["gpu_process"]["begin_frames"].as_u64().unwrap();
            assert!(ticks(&after) <= ticks(&before) + 3, "{before} {after}");
        }
        b.quit();
    }
}

#[test]
#[ignore = "opens a window"]
fn settings_switch_the_gpu_process_for_the_next_start() {
    let _gpu = support::gpu_lock();
    let data = scratch("settings");
    let start = |url: &str| {
        let mut b = Browser::launch_with(&data, &[], None, url);
        let state = b.wait_for("the page", |s| {
            s["windows"][0]["tabs"][0]["loading"] == false && s["windows"][0]["frames"] != 0
        });
        (b, state)
    };
    let (b, _) = start("rustomium://settings/set?gpu-process=0");
    b.quit();
    let (b, state) = start("rustomium://settings/set?gpu-process=1");
    assert!(state["gpu_process"].is_null(), "switched off: {state}");
    b.quit();
    let (mut b, _) = start(PAGE);
    let state = b.wait_for("a GPU process", |s| presented(s) >= 1);
    assert!(gpu_pid(&state).is_some(), "{state}");
    b.quit();
}

/// Writes `html` to a file in `data` and returns its URL.
fn page_url(data: &Path, html: &str) -> String {
    let page = data.join("page.html");
    std::fs::write(&page, html).unwrap();
    format!("file:///{}", page.display().to_string().replace('\\', "/"))
}

/// A small box sliding back and forth on a large page.
const SMALL_ANIMATION: &str = "<!doctype html><title>small</title><style>
@keyframes s { from { transform: translateX(0); opacity: .3 } to { transform: translateX(40px); opacity: 1 } }
.a { width: 20px; height: 20px; background: red; animation: s 1s infinite alternate linear }
</style><h1>Small damage</h1><p>Some text that does not move.</p><div class=a></div>
<div style=\"height: 3000px; background: linear-gradient(#eee, #39f)\"></div>";

/// A small infinite animation re-rasterizes only around itself: most
/// frames are partial and each draws a small part of the window, with the
/// GPU process and without it.
#[test]
#[ignore = "opens a window"]
fn small_animations_draw_small_damage() {
    let _gpu = support::gpu_lock();
    for flag in ["--gpu-process", "--in-process-gpu"] {
        let data = scratch(&format!("damage{flag}"));
        let url = page_url(&data, SMALL_ANIMATION);
        let mut b = Browser::launch_with(&data, &[], Some(flag), &url);
        b.wait_for("the page", |s| {
            s["windows"][0]["tabs"][0]["title"] == "small"
                && s["windows"][0]["tabs"][0]["loading"] == false
        });
        let damage = |s: &Value, k: &str| s["windows"][0]["damage"][k].as_u64().unwrap();
        // (The first frames are drawn whole.)
        let before = b.wait_for("the animation", |s| damage(s, "partial") >= 5);
        let after = b.wait_for("partial frames", |s| {
            damage(s, "partial") >= damage(&before, "partial") + 30
        });
        let inner = &after["windows"][0]["inner_size"];
        let area = inner[0].as_u64().unwrap() * inner[1].as_u64().unwrap();
        let partial = damage(&after, "partial") - damage(&before, "partial");
        let full = damage(&after, "full") - damage(&before, "full");
        let px = damage(&after, "total_px") - damage(&before, "total_px");
        let frames = partial + full;
        assert!(
            full * 10 <= partial,
            "{flag}: mostly partial: {before} {after}"
        );
        assert!(
            px / frames <= area / 20,
            "{flag}: {} px a frame of {area}: {after}",
            px / frames
        );
        assert!(damage(&after, "last_px") <= area / 20, "{flag}: {after}");
        b.quit();
    }
}

/// Animations outside the viewport, or clipped away by an
/// `overflow: hidden` ancestor, wait for a scroll or a layout instead of
/// drawing frames.
const UNSEEN_ANIMATIONS: &str = "<!doctype html><title>unseen</title><style>
@keyframes p { from { opacity: .2; transform: scale(.5) } to { opacity: 1; transform: scale(1) } }
.a { width: 50px; height: 50px; background: red; animation: p 1s infinite }
</style><h1>Unseen</h1>
<div style=\"height: 6000px\"></div><div class=a></div>
<div style=\"overflow: hidden; height: 40px\"><div style=\"height: 400px\"></div><div class=a></div></div>";

#[test]
#[ignore = "opens a window"]
fn offscreen_and_clipped_animations_draw_no_frames() {
    let _gpu = support::gpu_lock();
    for flag in ["--gpu-process", "--in-process-gpu"] {
        let data = scratch(&format!("unseen{flag}"));
        let url = page_url(&data, UNSEEN_ANIMATIONS);
        let mut b = Browser::launch_with(&data, &[], Some(flag), &url);
        b.wait_for("the page", |s| {
            s["windows"][0]["frames"].as_u64().unwrap_or(0) > 0
                && s["windows"][0]["tabs"][0]["title"] == "unseen"
                && s["windows"][0]["tabs"][0]["loading"] == false
        });
        if flag == "--gpu-process" {
            // The window draws itself until the GPU process is up, which
            // then draws the page anew.
            b.wait_for("frames from the GPU process", |s| presented(s) >= 1);
        }
        std::thread::sleep(Duration::from_secs(1));
        let frames = |s: &Value| s["windows"][0]["frames"].as_u64().unwrap();
        let before = b.state();
        std::thread::sleep(Duration::from_secs(3));
        let after = b.state();
        assert!(
            frames(&after) <= frames(&before) + 1,
            "{flag}: frames while idle: {before} {after}"
        );
        // Scrolled to, the animation draws again.
        for _ in 0..12 {
            b.command("wheel 300 300 600");
        }
        b.wait_for("frames of the animation scrolled to", |s| {
            frames(s) > frames(&after) + 20
        });
        b.quit();
    }
}
