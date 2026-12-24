//! Resource Timing and Navigation Timing of a page served over HTTP: what
//! the network measured reaches `performance`, and what other origins do
//! not allow stays hidden. The page is at `127.0.0.1`, the other origin is
//! `localhost` on the same server.

use std::io::{BufRead, BufReader, Write};
use std::net::{TcpListener, TcpStream};
use std::time::{Duration, Instant};

use rustomium_ipc::{ThreadLauncher, Transport};
use rustomium_net::{NetClient, NetConfig};
use rustomium_renderer::{
    FromRenderer, NavigationId, RendererHandle, RendererOptions, Viewport, load_blocking,
    spawn_renderer,
};

const PAGE: &str = r#"<!doctype html><title>pending</title>
<link rel=stylesheet href="slow.css">
<script src="s.js"></script>
<body>
<script>
  const other = 'http://localhost:PORT';
  document.write(`<img src="${other}/hidden.png"><img src="${other}/allowed.png"><img src="/redirect">`);
  fetch(other + '/shared.txt').then((r) => r.text());
  const fade = document.body.animate([{ opacity: 0 }, { opacity: 1 }], 10000);
  addEventListener('load', () => setTimeout(() => {
    const p = performance, checks = [];
    const is = (name, ok) => { if (!ok) checks.push(name); };
    const get = (name) => p.getEntriesByType('resource').find((e) => e.name.endsWith(name)) || { missing: true };
    const nav = p.getEntriesByType('navigation')[0];
    is('origin', Math.abs(Date.now() - p.timeOrigin - p.now()) < 20);
    is('nav order', nav.startTime === 0 && nav.fetchStart <= nav.connectStart && nav.connectStart <= nav.connectEnd
      && nav.connectEnd <= nav.requestStart && nav.requestStart < nav.responseStart && nav.responseStart <= nav.responseEnd
      && nav.responseEnd <= nav.loadEventStart);
    is('nav size', nav.encodedBodySize > 500 && nav.transferSize === nav.encodedBodySize + 300);
    is('nav protocol', nav.nextHopProtocol === 'http/1.1' && nav.type === 'navigate' && nav.responseStatus === 200);
    is('server timing', nav.serverTiming.length === 1 && nav.serverTiming[0].duration === 7.5);
    // (The engine's clock starts at the response, the page's at the request.)
    is('animation', Math.abs(getComputedStyle(document.body).opacity * 10000 - fade.currentTime) < 60);
    const css = get('/slow.css');
    is('css', css.initiatorType === 'link' && css.renderBlockingStatus === 'blocking' && css.responseStart - css.requestStart > 80);
    is('script', get('/s.js').initiatorType === 'script' && get('/s.js').contentType === 'text/javascript');
    const hidden = get('/hidden.png');
    is('hidden', hidden.requestStart === 0 && hidden.transferSize === 0 && hidden.responseStatus === 0
      && hidden.nextHopProtocol === '' && hidden.fetchStart === hidden.startTime && hidden.duration > 0);
    const allowed = get('/allowed.png');
    is('allowed', allowed.requestStart > 0 && allowed.nextHopProtocol === 'http/1.1' && allowed.responseStatus === 0);
    const shared = get('/shared.txt');
    is('shared', shared.responseStatus === 200 && shared.encodedBodySize === 4 && shared.requestStart === 0);
    const moved = get('/redirect');
    is('redirect', moved.redirectStart === moved.startTime && moved.redirectEnd > moved.startTime && moved.redirectEnd <= moved.fetchStart);
    document.title = checks.length ? 'failed: ' + checks.join(', ') : 'passed';
  }, 300));
</script>"#;

fn handle(mut stream: TcpStream, port: u16) {
    let mut reader = BufReader::new(stream.try_clone().expect("clone"));
    let mut line = String::new();
    if reader.read_line(&mut line).is_err() {
        return;
    }
    let path = line.split_whitespace().nth(1).unwrap_or("").to_owned();
    while let Ok(n) = reader.read_line(&mut line) {
        if n <= 2 {
            break;
        }
    }
    let page = PAGE.replace("PORT", &port.to_string());
    let (status, more, body) = match path.as_str() {
        "/page.html" => {
            std::thread::sleep(Duration::from_millis(200));
            (
                "200 OK",
                "Content-Type: text/html\r\nServer-Timing: db;dur=7.5\r\n",
                &*page,
            )
        }
        "/slow.css" => {
            std::thread::sleep(Duration::from_millis(100));
            ("200 OK", "Content-Type: text/css\r\n", "p { color: red }")
        }
        "/s.js" => ("200 OK", "Content-Type: text/javascript\r\n", "var x = 1;"),
        "/allowed.png" => ("200 OK", "Timing-Allow-Origin: *\r\n", "x"),
        "/shared.txt" => (
            "200 OK",
            "Content-Type: text/plain\r\nAccess-Control-Allow-Origin: *\r\n",
            "text",
        ),
        "/redirect" => ("302 Found", "Location: /end.png\r\n", ""),
        "/hidden.png" | "/end.png" => ("200 OK", "", "x"),
        _ => ("404 Not Found", "", ""),
    };
    let _ = write!(
        stream,
        "HTTP/1.1 {status}\r\n{more}Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
}

/// `title`, or the first title after it that tells how it went.
fn verdict(r: &RendererHandle, mut title: String) -> String {
    let deadline = Instant::now() + Duration::from_secs(60);
    while title.is_empty() || title == "pending" {
        let left = deadline.saturating_duration_since(Instant::now());
        match r.recv_timeout(left) {
            Ok(Some(FromRenderer::Title(t))) => title = t,
            Ok(Some(_)) if !left.is_zero() => {}
            _ => break,
        }
    }
    title
}

#[test]
fn pages_know_when_their_resources_loaded_and_other_origins_decide_what_shows() {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let port = listener.local_addr().expect("addr").port();
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            std::thread::spawn(move || handle(stream, port));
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
        width: 400.0,
        height: 300.0,
        scale: 1.0,
        dark: false,
    };
    let out = load_blocking(
        &r,
        NavigationId(1),
        &format!("http://127.0.0.1:{port}/page.html"),
        viewport,
        Duration::from_secs(60),
    );
    assert_eq!(verdict(&r, out.title), "passed");
    let _ = r.shutdown();
}
