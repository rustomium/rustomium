//! Content Security Policy in the renderer, over a real HTTP server: what a
//! policy forbids is never requested, redirects are checked before they are
//! followed, and violations reach the page and the report endpoints. The
//! page comes from `127.0.0.1`; `localhost` (another origin of the same
//! server) is "the CDN".

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use rustomium_ipc::{ThreadLauncher, Transport};
use rustomium_net::{NetClient, NetConfig};
use rustomium_renderer::{
    FromRenderer, NavigationId, RendererOptions, Viewport, load_blocking, spawn_renderer,
};

/// A request the server got: its host (`page` or `cdn`), target and body.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Seen {
    host: &'static str,
    target: String,
    content_type: String,
    body: String,
}

/// What the server has at a path: (content type, extra headers, body).
type Files = Arc<dyn Fn(&str) -> Option<(String, String, Vec<u8>)> + Send + Sync>;

fn handle(mut stream: TcpStream, port: u16, files: &Files, seen: &Mutex<Vec<Seen>>) {
    let mut reader = BufReader::new(stream.try_clone().expect("clone"));
    let mut line = String::new();
    if reader.read_line(&mut line).is_err() {
        return;
    }
    let (mut length, mut host, mut content_type) = (0, "page", String::new());
    loop {
        let mut h = String::new();
        if reader.read_line(&mut h).is_err() || h.trim().is_empty() {
            break;
        }
        let Some((k, v)) = h.split_once(':') else {
            continue;
        };
        match k.to_ascii_lowercase().as_str() {
            "content-length" => length = v.trim().parse().unwrap_or(0),
            "content-type" => v.trim().clone_into(&mut content_type),
            "host" if v.trim().starts_with("localhost") => host = "cdn",
            _ => {}
        }
    }
    let mut body = vec![0; length];
    if reader.read_exact(&mut body).is_err() {
        return;
    }
    let target = line.split_whitespace().nth(1).unwrap_or("").to_owned();
    seen.lock().expect("seen").push(Seen {
        host,
        target: target.clone(),
        content_type,
        body: String::from_utf8_lossy(&body).into_owned(),
    });
    // `/to-cdn/x` and `/to-page/x` redirect.
    let redirect = [("/to-cdn", "localhost"), ("/to-page", "127.0.0.1")]
        .iter()
        .find_map(|(p, h)| Some(format!("http://{h}:{port}{}", target.strip_prefix(p)?)));
    if let Some(to) = redirect {
        let _ = write!(
            stream,
            "HTTP/1.1 302 Found\r\nLocation: {to}\r\nAccess-Control-Allow-Origin: *\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
        );
        return;
    }
    let (status, ty, headers, body) = match files(&target) {
        Some((ty, headers, body)) => ("200 OK", ty, headers, body),
        None => (
            "404 Not Found",
            "text/plain".into(),
            String::new(),
            Vec::new(),
        ),
    };
    let headers = headers.replace("PORT", &port.to_string());
    let body = if ty == "text/html" {
        String::from_utf8_lossy(&body)
            .replace("PORT", &port.to_string())
            .into_bytes()
    } else {
        body
    };
    let _ = write!(
        stream,
        "HTTP/1.1 {status}\r\nContent-Type: {ty}\r\nContent-Length: {}\r\n{headers}Access-Control-Allow-Origin: *\r\nConnection: close\r\n\r\n",
        body.len()
    );
    let _ = stream.write_all(&body);
}

struct Loaded {
    title: String,
    seen: Vec<Seen>,
}

impl Loaded {
    /// The targets requested from `host`, sorted.
    fn requested(&self, host: &str) -> Vec<&str> {
        let mut out: Vec<&str> = self
            .seen
            .iter()
            .filter(|s| s.host == host)
            .map(|s| s.target.as_str())
            .collect();
        out.sort_unstable();
        out.dedup();
        out
    }
}

/// Loads `/page.html` and waits until its title is no longer `pending` (if
/// it is that), then `linger`.
fn load(files: Files, linger: Duration) -> Loaded {
    let seen = Arc::new(Mutex::new(Vec::new()));
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let port = listener.local_addr().expect("addr").port();
    {
        let seen = seen.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let (files, seen) = (files.clone(), seen.clone());
                std::thread::spawn(move || handle(stream, port, &files, &seen));
            }
        });
    }
    let r = spawn_renderer(
        &ThreadLauncher {
            transport: Transport::InProcessSerialized,
        },
        NetClient::launch_in_process(NetConfig::default()).expect("net"),
        RendererOptions {
            system_fonts: false,
            ..RendererOptions::default()
        },
        None,
    )
    .expect("renderer");
    let viewport = Viewport {
        width: 800.0,
        height: 600.0,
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
    let mut title = out.title;
    let deadline = Instant::now() + Duration::from_secs(20);
    let mut end = Instant::now() + linger;
    loop {
        let until = if title == "pending" { deadline } else { end };
        let left = until.saturating_duration_since(Instant::now());
        if left.is_zero() {
            break;
        }
        if let Ok(Some(FromRenderer::Title(t))) = r.recv_timeout(left) {
            title = t;
            end = Instant::now() + linger;
        }
    }
    let _ = r.shutdown();
    let seen = seen.lock().expect("seen").clone();
    Loaded {
        title: title.replace(&port.to_string(), "PORT"),
        seen,
    }
}

const PNG: &[u8] = &[
    0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a, 0, 0, 0, 0x0d, 0x49, 0x48, 0x44, 0x52, 0, 0, 0,
    1, 0, 0, 0, 1, 8, 6, 0, 0, 0, 0x1f, 0x15, 0xc4, 0x89, 0, 0, 0, 0x0d, 0x49, 0x44, 0x41, 0x54,
    0x78, 0x9c, 0x63, 0xf8, 0xcf, 0xc0, 0xf0, 0x1f, 0, 5, 0, 1, 0xff, 0x89, 0x99, 0x3d, 0x1d, 0, 0,
    0, 0, 0x49, 0x45, 0x4e, 0x44, 0xae, 0x42, 0x60, 0x82,
];

fn page(policy: &str, html: &str) -> Files {
    let headers = policy
        .lines()
        .map(|l| format!("{}\r\n", l.trim()))
        .collect::<String>();
    let html = html.to_owned();
    Arc::new(move |target| {
        let path = target.split('?').next().unwrap_or("");
        let (ty, body): (&str, Vec<u8>) = match path.rsplit('.').next().unwrap_or("") {
            _ if path == "/page.html" => {
                return Some(("text/html".into(), headers.clone(), html.clone().into()));
            }
            "png" | "ico" => ("image/png", PNG.to_vec()),
            "css" if path == "/import.css" => (
                "text/css",
                b"@import '/imported.css'; @import '/to-cdn/x.css';".to_vec(),
            ),
            "css" => ("text/css", b"b { color: rgb(1, 2, 3) }".to_vec()),
            "js" if path == "/worker.js" => (
                "text/javascript",
                b"postMessage('worker'); fetch('/from-worker.txt').then(() => postMessage('ok'), (e) => postMessage(e.name));".to_vec(),
            ),
            // Module workers: the page's policy decides about what they import.
            "js" if path == "/imports.js" => (
                "text/javascript",
                b"import '/empty.js'; postMessage('imported');".to_vec(),
            ),
            "js" if path == "/imports-cdn.js" => (
                "text/javascript",
                b"import '/to-cdn/empty.js'; postMessage('imported from the cdn');".to_vec(),
            ),
            "js" if path == "/imports-data.js" => (
                "text/javascript",
                b"import 'data:text/javascript,1'; postMessage('imported data');".to_vec(),
            ),
            "js" if path == "/sw.js" => (
                "text/javascript",
                b"let evil; try { eval('1'); evil = 'eval ran'; } catch (e) { evil = e.name; }
                oninstall = () => skipWaiting();
                onactivate = (e) => e.waitUntil(clients.claim());
                onmessage = (e) => e.source.postMessage(evil);
                onfetch = (e) => {
                  const u = new URL(e.request.url);
                  if (u.searchParams.has('get')) e.respondWith(fetch(u.searchParams.get('get'), { mode: 'cors' }));
                  else if (u.searchParams.has('make')) e.respondWith(new Response('made'));
                };"
                    .to_vec(),
            ),
            "js" if path == "/empty.js" => ("text/javascript", Vec::new()),
            "js" => ("text/javascript", b"window.ran = (window.ran || 0) + 1;".to_vec()),
            "vtt" => ("text/vtt", b"WEBVTT\n".to_vec()),
            "txt" => ("text/plain", b"text".to_vec()),
            "html" => ("text/html", b"<script>parent.postMessage(location.pathname, '*')</script>".to_vec()),
            _ => return None,
        };
        let headers = match path {
            "/worker.js" => "Content-Security-Policy: connect-src 'none'\r\n",
            "/sw.js" => "Content-Security-Policy: script-src 'self'\r\n",
            "/xfo.html" => "X-Frame-Options: DENY\r\n",
            "/both.html" => {
                "X-Frame-Options: DENY\r\nContent-Security-Policy: frame-ancestors 'self'\r\n"
            }
            "/none.html" => {
                "Content-Security-Policy: frame-ancestors 'none'; report-uri /framed\r\n"
            }
            _ => "",
        };
        Some((ty.into(), headers.into(), body))
    })
}

/// Everything a page can ask for, with a policy that allows its own origin
/// only: nothing else is requested, not even by a redirect.
#[test]
fn only_what_the_policy_allows_is_requested() {
    let html = r#"<!doctype html><title>pending</title>
<script>
  const got = [];
  document.addEventListener('securitypolicyviolation', (e) => {
    got.push(e.effectiveDirective + ' ' + e.blockedURI.replace(/^http:\/\/[^/]+/, (h) => h.includes('localhost') ? 'cdn' : ''));
  });
</script>
<link rel=icon href=/icon.png>
<link rel=stylesheet href=/import.css><link rel=stylesheet href=http://localhost:PORT/evil.css>
<style>
  @font-face { font-family: f; src: url(http://localhost:PORT/evil.woff), url(/font.woff) }
  p { font-family: f }
  #a { background: url(http://localhost:PORT/evil-bg.png) } #b { background: url(/bg.png) }
  #c { background: url(/to-cdn/bg.png) }
</style>
<p id=a>x</p><p id=b>x</p><p id=c>x</p>
<img src=/img.png><img src=http://localhost:PORT/evil.png><img src=/to-cdn/img.png>
<video poster=http://localhost:PORT/poster.png src=http://localhost:PORT/evil.mp4></video>
<audio><track default src=/ok.vtt></audio><audio><track default src=http://localhost:PORT/evil.vtt></audio>
<script src=/lib.js></script><script src=http://localhost:PORT/evil.js></script>
<script src=/to-cdn/lib.js></script><script src=/to-page/other.js></script>
<iframe src=/frame.html></iframe><iframe src=http://localhost:PORT/evil.html></iframe>
<iframe src=/to-cdn/frame.html></iframe>
<object data=http://localhost:PORT/evil-object.html></object>
<script>
  const get = (name, p) => p.then(() => got.push(name + ' ok'), (e) => got.push(name + ' ' + e.name));
  const cdn = 'http://localhost:PORT';
  get('fetch', fetch('/a.txt'));
  get('fetch cdn', fetch(cdn + '/a.txt'));
  get('fetch redirect', fetch('/to-cdn/a.txt'));
  get('fetch back', fetch('/to-page/b.txt'));
  navigator.sendBeacon(cdn + '/beacon', 'x');
  try { new WebSocket('ws://localhost:PORT/socket').onerror = () => got.push('socket error'); } catch (e) { got.push('socket ' + e.name); }
  new EventSource(cdn + '/events').onerror = () => got.push('events error');
  const w = new Worker('/worker.js');
  w.onmessage = (e) => got.push('worker says ' + e.data);
  for (const name of ['/imports.js', '/imports-cdn.js', '/imports-data.js']) {
    const m = new Worker(name, { type: 'module' });
    m.onmessage = (e) => got.push('module worker ' + e.data);
    m.onerror = () => got.push('module worker error');
  }
  const blob = new Worker(URL.createObjectURL(new Blob(['postMessage(1)'])));
  blob.onerror = () => got.push('blob worker error');
  import('/module.js').then(() => got.push('import ok'), (e) => got.push('import ' + e.name));
  import(cdn + '/module.js').then(() => got.push('import cdn ok'), (e) => got.push('import cdn ' + e.name));
  onmessage = (e) => got.push('frame ' + e.data);
  setTimeout(() => { got.push('ran ' + window.ran); document.title = got.sort().join('; '); }, 2500);
</script>"#;
    let policy = "Content-Security-Policy: default-src 'self'; \
                  script-src 'self' 'unsafe-inline'; style-src 'self' 'unsafe-inline'";
    let files = page(policy, html);
    let out = load(files, Duration::from_millis(200));
    assert_eq!(out.requested("cdn"), Vec::<&str>::new(), "{}", out.title);
    for wanted in [
        "/a.txt",
        "/b.txt",
        "/bg.png",
        "/font.woff",
        "/frame.html",
        "/icon.png",
        "/img.png",
        "/import.css",
        "/imported.css",
        "/lib.js",
        "/module.js",
        "/ok.vtt",
        "/other.js",
        "/worker.js",
    ] {
        assert!(
            out.requested("page").contains(&wanted),
            "{wanted} in {:?}",
            out.requested("page")
        );
    }
    assert!(!out.requested("page").contains(&"/from-worker.txt"));
    let got: Vec<&str> = out.title.split("; ").collect();
    assert_eq!(
        got,
        [
            "blob worker error",
            "connect-src /to-cdn/a.txt",
            "connect-src cdn/a.txt",
            "connect-src cdn/beacon",
            "connect-src cdn/events",
            "connect-src cdn/socket",
            "events error",
            "fetch back ok",
            "fetch cdn TypeError",
            "fetch ok",
            "fetch redirect TypeError",
            "font-src cdn/evil.woff",
            "frame /frame.html",
            "frame-src /to-cdn/frame.html",
            "frame-src cdn",
            "img-src /to-cdn/bg.png",
            "img-src /to-cdn/img.png",
            "img-src cdn/evil-bg.png",
            "img-src cdn/evil.png",
            "img-src cdn/poster.png",
            "import cdn TypeError",
            "import ok",
            "media-src cdn/evil.mp4",
            "media-src cdn/evil.vtt",
            "module worker error",
            "module worker error",
            "module worker imported",
            "object-src cdn",
            "ran 3",
            "script-src-elem /to-cdn/lib.js",
            "script-src-elem cdn/evil.js",
            "script-src-elem cdn/module.js",
            "socket error",
            "style-src-elem /to-cdn/x.css",
            "style-src-elem cdn/evil.css",
            "worker says TypeError",
            "worker says worker",
            "worker-src /to-cdn/empty.js",
            "worker-src blob",
            "worker-src data",
        ]
    );
}

/// `frame-ancestors` replaces `X-Frame-Options`, and reports for the framed
/// document.
#[test]
fn frame_ancestors_override_frame_options() {
    let out = load(
        page(
            "",
            "<!doctype html><title>pending</title><script>const got = []; onmessage = (e) => got.push(e.data);
             setTimeout(() => document.title = got.sort().join(' '), 1500);</script>
             <iframe src=/xfo.html></iframe><iframe src=/both.html></iframe><iframe src=/none.html></iframe>",
        ),
        Duration::from_millis(300),
    );
    assert_eq!(out.title, "/both.html");
    let report = out.seen.iter().find(|s| s.target == "/framed");
    let report = report.expect("a report");
    assert!(report.body.contains("\"frame-ancestors\""), "{report:?}");
    assert!(report.body.contains("/none.html"), "{report:?}");
}

#[test]
fn violations_are_posted_to_the_endpoints() {
    let out = load(
        page(
            "Content-Security-Policy: img-src 'none'; report-uri /old
             Content-Security-Policy-Report-Only: img-src 'none'; report-uri /ignored; report-to main
             Reporting-Endpoints: main=\"/new\"",
            "<!doctype html><title>pending</title><img src=/x.png?secret#frag><script>
             setTimeout(() => document.title = 'done', 1500);</script>",
        ),
        Duration::from_millis(1500),
    );
    assert!(
        !out.requested("page")
            .iter()
            .any(|t| t.starts_with("/x.png"))
    );
    let old: Vec<_> = out.seen.iter().filter(|s| s.target == "/old").collect();
    let image = old
        .iter()
        .find(|s| s.body.contains("/x.png"))
        .unwrap_or_else(|| panic!("{:?}", out.seen));
    assert_eq!(image.content_type, "application/csp-report");
    for part in [
        "\"csp-report\"",
        "\"effective-directive\":\"img-src\"",
        "/x.png?secret\"",
        "\"disposition\":\"enforce\"",
        "\"original-policy\":\"img-src 'none'; report-uri /old\"",
    ] {
        assert!(image.body.contains(part), "{part} in {}", image.body);
    }
    let new = out.seen.iter().find(|s| s.target == "/new").expect("new");
    assert_eq!(new.content_type, "application/reports+json");
    for part in [
        "\"type\":\"csp-violation\"",
        "\"effectiveDirective\":\"img-src\"",
        "\"disposition\":\"report\"",
    ] {
        assert!(new.body.contains(part), "{part} in {}", new.body);
    }
    assert!(!out.requested("page").contains(&"/ignored"));
}

/// A sandbox without scripts: the page is shown as without JavaScript.
#[test]
fn sandboxed_pages_run_no_scripts() {
    let out = load(
        page(
            "Content-Security-Policy: sandbox; img-src /only.png 'self'",
            "<title>static</title><script>document.title = 'ran'</script>
             <noscript><img src=/noscript.png><img src=http://localhost:1/x.png></noscript>",
        ),
        Duration::from_millis(500),
    );
    assert_eq!(out.title, "static");
    assert!(out.requested("page").contains(&"/noscript.png"));
}

/// Documents without a response of their own have the policy of the page
/// that made them (also in their workers), and it cannot be loosened there.
#[test]
fn local_documents_inherit_the_policy() {
    let html = r#"<!doctype html><title>pending</title><script>
  const got = [];
  onmessage = (e) => got.push(e.data);
  const html = (name) => `<script>
    const seen = [];
    document.addEventListener('securitypolicyviolation', (e) => seen.push(e.effectiveDirective));
    try { eval('1'); seen.push('eval ran'); } catch (e) { seen.push(e.name); }
    const w = new Worker(URL.createObjectURL(new Blob(["fetch('http://localhost:PORT/w.txt').then(() => postMessage('fetched'), (e) => postMessage(e.name))"])));
    w.onmessage = (e) => seen.push('worker ' + e.data);
    setTimeout(() => parent.postMessage('${name}: ' + seen.sort().join(', '), '*'), 1500);
  <\/script><meta http-equiv=Content-Security-Policy content="img-src *"><img src=http://localhost:PORT/${name}.png>`;
  const add = (src, srcdoc) => {
    const f = document.createElement('iframe');
    if (src) f.src = src;
    if (srcdoc) f.srcdoc = srcdoc;
    document.documentElement.appendChild(f);
    return f;
  };
  add('', html('srcdoc'));
  add(URL.createObjectURL(new Blob([html('blob')], { type: 'text/html' })));
  add('data:text/html,' + encodeURIComponent(html('data')));
  const d = add().contentDocument;
  d.open(); d.write(html('blank')); d.close();
  setTimeout(() => document.title = got.sort().join('; '), 4000);
</script>"#;
    let out = load(
        page(
            "Content-Security-Policy: default-src 'self'; script-src 'unsafe-inline'; \
             frame-src data: blob:; worker-src blob:",
            html,
        ),
        Duration::from_millis(200),
    );
    assert_eq!(out.requested("cdn"), Vec::<&str>::new(), "{}", out.title);
    let each = "EvalError, img-src, script-src, worker TypeError";
    assert_eq!(
        out.title,
        ["blank", "blob", "data", "srcdoc"]
            .map(|n| format!("{n}: {each}"))
            .join("; ")
    );
}

/// A service worker has the policy of its script; what it answers a page
/// with has to be from where the page's policy allows.
#[test]
fn service_workers_and_their_answers() {
    let html = r#"<!doctype html><title>pending</title><script>
  const got = [];
  document.addEventListener('securitypolicyviolation', (e) =>
    got.push(e.effectiveDirective + ' ' + new URL(e.blockedURI).pathname));
  const get = (name, url) => fetch(url).then((r) => r.text()).then(
    (t) => got.push(name + ' ' + t), (e) => got.push(name + ' ' + e.name));
  const image = (name, url) => new Promise((done) => {
    const i = new Image();
    i.onload = () => { got.push(name + ' loaded'); done(); };
    i.onerror = () => { got.push(name + ' refused'); done(); };
    i.src = url;
  });
  (async () => {
    const claimed = new Promise((r) => { navigator.serviceWorker.oncontrollerchange = r; });
    await navigator.serviceWorker.register('/sw.js');
    await claimed;
    await get('own', '/one.txt?get=/a.txt');
    await get('cdn', '/two.txt?get=http://localhost:PORT/b.txt');
    await get('made', '/three.txt?make');
    await image('own image', '/four.png?get=/x.png');
    await image('cdn image', '/five.png?get=http://localhost:PORT/y.png');
    const said = new Promise((r) => { navigator.serviceWorker.onmessage = (e) => r(e.data); });
    navigator.serviceWorker.controller.postMessage('');
    got.push('worker ' + await said);
    setTimeout(() => { document.title = got.sort().join('; '); }, 300);
  })().catch((e) => { document.title = 'failed ' + e; });
</script>"#;
    let out = load(
        page(
            "Content-Security-Policy: default-src 'self'; script-src 'self' 'unsafe-inline'",
            html,
        ),
        Duration::from_millis(200),
    );
    assert_eq!(
        out.title.split("; ").collect::<Vec<_>>(),
        [
            "cdn TypeError",
            "cdn image refused",
            "connect-src /two.txt",
            "img-src /five.png",
            "made made",
            "own image loaded",
            "own text",
            "worker EvalError",
        ]
    );
}
