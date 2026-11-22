//! Content that scripts render after the `load` event from `fetch()` data,
//! like GitHub's file list (commit messages and dates fetched from
//! `/tree-commit-info` with `Accept: application/json`, `X-Requested-With`
//! and `GitHub-Verified-Fetch` headers and the session cookie, then rendered
//! by React a moment later). The requests must carry those headers and the
//! site's cookie, and a frame taken with `settle_after_load` must show the
//! result (a headless screenshot taken at `load` showed loading skeletons).

use std::io::{BufRead, BufReader, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use rustomium_gfx::{CpuRenderer, DisplayList};
use rustomium_ipc::{ThreadLauncher, Transport};
use rustomium_net::{NetClient, NetConfig};
use rustomium_renderer::{
    NavigationId, RendererOptions, Viewport, load_blocking, settle_after_load, spawn_renderer,
};

const PAGE: &str = r#"<!doctype html><title>loading</title>
<style>body { margin: 0; background: white } .row { width: 100px; height: 100px } .skeleton { background: #eee }</style>
<div id=row class="row skeleton"></div>
<script>
  addEventListener('load', () => {
    fetch('/repo/tree-commit-info/main', {
      headers: { Accept: 'application/json', 'X-Requested-With': 'XMLHttpRequest', 'GitHub-Verified-Fetch': 'true' },
    })
      .then((r) => { if (!r.ok) throw new Error('status ' + r.status); return r.json(); })
      // A framework renders the data a little later (a scheduler task).
      .then((data) => new Promise((resolve) => setTimeout(() => resolve(data), 300)))
      .then((data) => {
        const row = document.getElementById('row');
        row.className = 'row';
        row.style.background = data.color;
        document.title = data.message;
      })
      .catch((e) => { document.title = 'failed ' + e; });
  });
</script>"#;

fn respond(stream: &mut TcpStream, headers: &[(&str, &str)], body: &str) {
    let mut out = format!(
        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n",
        body.len()
    );
    for (k, v) in headers {
        out.push_str(&format!("{k}: {v}\r\n"));
    }
    out.push_str("\r\n");
    out.push_str(body);
    let _ = stream.write_all(out.as_bytes());
}

fn handle(mut stream: TcpStream, seen: &Mutex<Vec<String>>) {
    let mut reader = BufReader::new(stream.try_clone().expect("clone"));
    let mut line = String::new();
    if reader.read_line(&mut line).is_err() {
        return;
    }
    let path = line.split_whitespace().nth(1).unwrap_or("").to_owned();
    let mut headers = Vec::new();
    loop {
        let mut h = String::new();
        if reader.read_line(&mut h).is_err() || h.trim().is_empty() {
            break;
        }
        headers.push(h.trim().to_ascii_lowercase());
    }
    match path.as_str() {
        "/repo" => respond(
            &mut stream,
            &[
                ("Content-Type", "text/html"),
                ("Set-Cookie", "user_session=abc; Path=/; HttpOnly"),
            ],
            PAGE,
        ),
        "/repo/tree-commit-info/main" => {
            seen.lock().expect("lock").extend(headers);
            respond(
                &mut stream,
                &[
                    ("Content-Type", "application/json; charset=utf-8"),
                    ("Vary", "X-Requested-With, Accept-Encoding, Accept"),
                ],
                r#"{"message":"Auto merge of #1","color":"rgb(0, 128, 0)"}"#,
            );
        }
        _ => respond(&mut stream, &[], ""),
    }
}

#[test]
fn data_fetched_after_load_reaches_the_settled_frame() {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let port = listener.local_addr().expect("addr").port();
    let seen = Arc::new(Mutex::new(Vec::new()));
    let s = seen.clone();
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let s = s.clone();
            std::thread::spawn(move || handle(stream, &s));
        }
    });
    let net = NetClient::launch_in_process(NetConfig::default()).expect("net");
    let r = spawn_renderer(
        &ThreadLauncher {
            transport: Transport::InProcessSerialized,
        },
        net,
        RendererOptions {
            system_fonts: false,
            ..RendererOptions::default()
        },
        None,
    )
    .expect("renderer");
    let viewport = Viewport {
        width: 200.0,
        height: 200.0,
        scale: 1.0,
        dark: false,
    };
    let id = NavigationId(1);
    let mut out = load_blocking(
        &r,
        id,
        &format!("http://127.0.0.1:{port}/repo"),
        viewport,
        Duration::from_secs(60),
    );
    assert!(out.complete);
    settle_after_load(
        &r,
        id,
        &mut out,
        Duration::from_millis(1500),
        Duration::from_secs(20),
    );
    assert_eq!(out.title, "Auto merge of #1");

    let headers = seen.lock().expect("lock").clone();
    for h in [
        "accept: application/json",
        "x-requested-with: xmlhttprequest",
        "github-verified-fetch: true",
        "cookie: user_session=abc",
    ] {
        assert!(
            headers.iter().any(|x| x == h),
            "missing {h:?} in {headers:?}"
        );
    }

    let frame = out.frame.expect("a frame");
    let mut list = DisplayList::new();
    list.push_list(Arc::clone(&frame.list));
    let image = CpuRenderer::deterministic().render(&list, 200, 200, 1.0, frame.background);
    let [r_, g, b, _] = image.pixel(50, 50);
    assert!(
        r_ < 40 && g > 100 && b < 40,
        "the frame still shows the placeholder: {:?}",
        [r_, g, b]
    );
    let _ = r.shutdown();
}
