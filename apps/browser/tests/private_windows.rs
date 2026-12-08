//! Private windows end to end: the real browser with windows, driven over
//! standard input (`RUSTOMIUM_AUTOMATION=stdin`), against a local HTTP
//! server. Cookies set in a private window never reach a normal one and the
//! other way round, and nothing of the private window lands in the profile
//! directory.
//!
//! Opens real windows, so it is ignored by default:
//! `cargo test -p rustomium --test private_windows -- --ignored`.

use std::io::{BufRead, BufReader, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Stdio};
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::Value;

#[allow(dead_code)] // `run` and the GPU lock are not used here
mod support;

const TIMEOUT: Duration = Duration::from_secs(60);
/// A marker that must never be written to the profile directory.
const SECRET: &str = "privsecret7f3a";

/// Requests seen: (path, `Cookie` header).
type Seen = Arc<Mutex<Vec<(String, String)>>>;

/// `/set/<name>/<value>/...` sets a cookie and stores the value in
/// `localStorage`; every request's `Cookie` header is recorded.
fn server() -> (String, Seen) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let seen: Seen = Arc::default();
    let log = seen.clone();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { break };
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut request = String::new();
            let _ = reader.read_line(&mut request);
            let path = request.split(' ').nth(1).unwrap_or("/").to_owned();
            let mut cookie = String::new();
            loop {
                let mut line = String::new();
                if reader.read_line(&mut line).unwrap_or(0) == 0 || line == "\r\n" {
                    break;
                }
                if let Some((k, v)) = line.split_once(':')
                    && k.eq_ignore_ascii_case("cookie")
                {
                    cookie = v.trim().to_owned();
                }
            }
            log.lock().unwrap().push((path.clone(), cookie));
            let mut parts = path.trim_start_matches('/').split('/');
            let (set, body) = match (parts.next(), parts.next(), parts.next()) {
                (Some("set"), Some(n), Some(v)) => (
                    format!("Set-Cookie: {n}={v}; Path=/; Max-Age=86400\r\n"),
                    format!(
                        "<!doctype html><title>{n}</title><script>\
                         localStorage.setItem('{n}', '{v}');\
                         indexedDB.open('{n}-{v}');</script>set"
                    ),
                ),
                _ => (
                    String::new(),
                    "<!doctype html><title>t</title>ok".to_owned(),
                ),
            };
            let _ = write!(
                stream,
                "HTTP/1.1 200 OK\r\n{set}Content-Type: text/html\r\nContent-Length: {}\r\n\
                 Cache-Control: max-age=3600\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
        }
    });
    (base, seen)
}

/// The `Cookie` header of the request for `path`, once it arrived.
fn cookie_of(seen: &Seen, path: &str) -> String {
    let deadline = Instant::now() + TIMEOUT;
    loop {
        let found = seen
            .lock()
            .unwrap()
            .iter()
            .rev()
            .find(|(p, _)| p == path)
            .map(|(_, c)| c.clone());
        if let Some(c) = found {
            return c;
        }
        assert!(Instant::now() < deadline, "{path} was never requested");
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// The browser under automation; killed when dropped.
struct Browser {
    child: Child,
    stdin: Option<ChildStdin>,
    replies: mpsc::Receiver<String>,
}

impl Drop for Browser {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Browser {
    fn launch(profile: &Path, url: &str) -> Browser {
        let mut child = support::browser()
            .arg("--profile")
            .arg(profile)
            .arg(url)
            .env("RUSTOMIUM_AUTOMATION", "stdin")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("the browser starts");
        let stdout = child.stdout.take().unwrap();
        let stderr = child.stderr.take().unwrap();
        std::thread::spawn(move || {
            for line in BufReader::new(stderr).lines().map_while(Result::ok) {
                eprintln!("[browser] {line}");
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

    /// Waits until window `w`'s active tab shows `url` and stopped loading.
    fn wait_loaded(&mut self, w: usize, url: &str) {
        let deadline = Instant::now() + TIMEOUT;
        loop {
            let state = self.state();
            let window = &state["windows"][w];
            let active = window["active"].as_u64().unwrap_or(0) as usize;
            let tab = &window["tabs"][active];
            if tab["url"] == url && tab["loading"] == false {
                return;
            }
            assert!(Instant::now() < deadline, "{url} did not load: {state}");
            std::thread::sleep(Duration::from_millis(100));
        }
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

/// Every file under `dir` (recursively).
fn files(dir: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let Ok(entries) = std::fs::read_dir(dir) else {
        return out;
    };
    for e in entries.flatten() {
        let p = e.path();
        if p.is_dir() {
            out.extend(files(&p));
        } else {
            out.push(p);
        }
    }
    out
}

fn contains(haystack: &[u8], needle: &[u8]) -> bool {
    haystack.windows(needle.len()).any(|w| w == needle)
}

#[test]
#[ignore = "opens browser windows"]
fn private_windows_share_nothing_with_the_profile() {
    let (base, seen) = server();
    let root = Path::new(env!("CARGO_TARGET_TMPDIR")).join("private-windows");
    let _ = std::fs::remove_dir_all(&root);
    let profile = root.join("profile");
    std::fs::create_dir_all(&profile).unwrap();

    let normal_url = format!("{base}/set/normal/one");
    let mut b = Browser::launch(&profile, &normal_url);
    cookie_of(&seen, "/set/normal/one");
    b.wait_loaded(0, &normal_url);

    // Ctrl+Shift+N: a private window.
    b.command("key ctrl+shift+n");
    let deadline = Instant::now() + TIMEOUT;
    while b.state()["windows"].as_array().map_or(0, Vec::len) < 2 {
        assert!(Instant::now() < deadline, "no private window");
        std::thread::sleep(Duration::from_millis(100));
    }
    let state = b.state();
    assert_eq!(state["windows"][0]["private"], false);
    assert_eq!(state["windows"][1]["private"], true);

    b.command("window 1");
    let private_url = format!("{base}/set/private/{SECRET}");
    b.command(&format!("open {private_url}"));
    cookie_of(&seen, &format!("/set/private/{SECRET}"));
    b.wait_loaded(1, &private_url);
    // The page sets its storage; give the services a moment.
    std::thread::sleep(Duration::from_millis(500));
    let check = format!("{base}/check-private");
    b.command(&format!("open {check}"));
    b.wait_loaded(1, &check);
    assert_eq!(
        cookie_of(&seen, "/check-private"),
        format!("private={SECRET}"),
        "the private window sees its own cookie only"
    );

    b.command("window 0");
    let check = format!("{base}/check-normal");
    b.command(&format!("open {check}"));
    b.wait_loaded(0, &check);
    assert_eq!(
        cookie_of(&seen, "/check-normal"),
        "normal=one",
        "the normal window never sees the private cookie"
    );
    b.quit();

    // Nothing of the private window in the profile: no history, session,
    // cookies, storage or cache entry carries the marker.
    let leaks: Vec<PathBuf> = files(&profile)
        .into_iter()
        .filter(|f| std::fs::read(f).is_ok_and(|d| contains(&d, SECRET.as_bytes())))
        .collect();
    assert!(leaks.is_empty(), "private data on disk: {leaks:?}");
    // The normal window's visit is there (the scan can find things).
    let found = files(&profile)
        .into_iter()
        .any(|f| std::fs::read(&f).is_ok_and(|d| contains(&d, b"check-normal")));
    assert!(found, "the normal history was saved");
    let _ = std::fs::remove_dir_all(&root);
}
