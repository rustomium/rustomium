//! `Sec-Fetch-*` end to end: what a server hears of the requests of a page,
//! its frames and workers, and of the navigations from it.

use std::io::{BufRead, BufReader, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use rustomium_net::{NetClient, NetConfig};
use rustomium_renderer::{RendererOptions, Viewport};

use super::{NavAction, Tab, TabUpdate};

/// `path: site mode user dest`.
type Log = Arc<Mutex<Vec<String>>>;

const START: &str = r#"<!doctype html><title>start</title><script src=/script></script>
<img src=/image><iframe src=/frame></iframe><iframe src="http://s1.localhost:PORT/other-frame"></iframe>
<script>
fetch('/fetch'); fetch('http://s1.localhost:PORT/fetch-other', { mode: 'no-cors' });
new Worker('/worker'); new WebSocket('ws://' + location.host + '/socket');
</script>"#;

fn answer(mut stream: TcpStream, port: u16, log: &Log) {
    let mut reader = BufReader::new(stream.try_clone().expect("clone"));
    let mut line = String::new();
    if reader.read_line(&mut line).is_err() {
        return;
    }
    let path = line.split_whitespace().nth(1).unwrap_or("").to_owned();
    let mut sent = ["-"; 4].map(str::to_owned);
    loop {
        let mut h = String::new();
        if reader.read_line(&mut h).is_err() || h.trim().is_empty() {
            break;
        }
        let (k, v) = h.split_once(':').unwrap_or((&h, ""));
        let k = k.to_ascii_lowercase();
        let i = ["site", "mode", "user", "dest"]
            .iter()
            .position(|n| k.strip_prefix("sec-fetch-") == Some(n));
        if let Some(i) = i {
            sent[i] = v.trim().to_owned();
        }
    }
    log.lock()
        .unwrap()
        .push(format!("{path}: {}", sent.join(" ")));
    let (kind, body) = match path.split('?').next().unwrap_or("") {
        "/start" => ("text/html", START.replace("PORT", &port.to_string())),
        "/go" => {
            let to = path.split_once('?').map_or("", |(_, to)| to);
            let html = format!(
                "<!doctype html><title>go</title><script>onload = () => setTimeout(() => {{ location.href = '{to}'; }});</script>"
            );
            ("text/html", html)
        }
        "/hop" => {
            let _ = write!(
                stream,
                "HTTP/1.1 302 Found\r\nLocation: http://s1.localhost:{port}/end?hop\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
            );
            return;
        }
        "/end" => ("text/html", "<!doctype html><title>end</title>".to_owned()),
        "/script" | "/worker" => ("text/javascript", String::new()),
        _ => ("text/html", String::new()),
    };
    let _ = write!(
        stream,
        "HTTP/1.1 200 OK\r\nContent-Type: {kind}\r\nCache-Control: no-store\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
}

fn server() -> (u16, Log) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let port = listener.local_addr().unwrap().port();
    let log: Log = Arc::default();
    let seen = log.clone();
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let log = seen.clone();
            std::thread::spawn(move || answer(stream, port, &log));
        }
    });
    (port, log)
}

fn tab() -> Tab {
    let net = NetClient::launch_in_process(NetConfig::default()).unwrap();
    let options = RendererOptions {
        system_fonts: false,
        ..RendererOptions::default()
    };
    let viewport = Viewport {
        width: 400.0,
        height: 300.0,
        scale: 1.0,
        dark: false,
    };
    Tab::new(1, net, None, options, viewport)
}

/// Runs the tab until the server heard each of `lines`.
fn expect(tab: &mut Tab, log: &Log, lines: &[&str]) {
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        for update in tab.poll() {
            if let TabUpdate::Navigate(url, replace, request) = update {
                let action = if replace {
                    NavAction::Replace
                } else {
                    NavAction::Push
                };
                tab.navigate_as(&url, action, 0.0, request);
            }
        }
        let heard = log.lock().unwrap().clone();
        if !tab.loading && lines.iter().all(|l| heard.iter().any(|h| h == l)) {
            return;
        }
        assert!(Instant::now() < deadline, "{lines:#?}\n{heard:#?}");
        std::thread::sleep(Duration::from_millis(5));
    }
}

#[test]
fn a_page_says_what_it_asks_for() {
    let (port, log) = server();
    let mut tab = tab();
    let url = format!("http://127.0.0.1:{port}/start");
    tab.navigate(&url, NavAction::Push, 0.0);
    expect(
        &mut tab,
        &log,
        &[
            "/start: none navigate ?1 document",
            "/script: same-origin no-cors - script",
            "/image: same-origin no-cors - image",
            "/frame: same-origin navigate - iframe",
            "/other-frame: cross-site navigate - iframe",
            "/fetch: same-origin cors - empty",
            "/fetch-other: cross-site no-cors - empty",
            "/worker: same-origin same-origin - worker",
            "/socket: same-origin websocket - empty",
        ],
    );
}

#[test]
fn navigations_say_who_started_them() {
    let (port, log) = server();
    let (here, other) = (
        format!("http://127.0.0.1:{port}"),
        format!("http://s1.localhost:{port}"),
    );
    for (to, heard) in [
        (
            "/end?own".to_owned(),
            "/end?own: same-origin navigate - document",
        ),
        (
            format!("{other}/end?other"),
            "/end?other: cross-site navigate - document",
        ),
        // (The other site's part of it is loaded in a renderer of its own.)
        (
            "/hop".to_owned(),
            "/end?hop: cross-site navigate - document",
        ),
    ] {
        let mut tab = tab();
        tab.navigate(&format!("{here}/go?{to}"), NavAction::Push, 0.0);
        expect(&mut tab, &log, &[heard]);
        expect_title(&mut tab, "end");
        // Loaded again, it is still that page's doing.
        log.lock().unwrap().clear();
        tab.reload(0.0);
        expect(&mut tab, &log, &[heard]);
        // The user goes there: nobody else's.
        log.lock().unwrap().clear();
        tab.navigate(&format!("{here}/end?user"), NavAction::Push, 0.0);
        expect(&mut tab, &log, &["/end?user: none navigate ?1 document"]);
    }
}

fn expect_title(tab: &mut Tab, title: &str) {
    let deadline = Instant::now() + Duration::from_secs(20);
    while tab.title != title || tab.loading {
        tab.poll();
        assert!(Instant::now() < deadline, "{}", tab.title);
        std::thread::sleep(Duration::from_millis(5));
    }
}
