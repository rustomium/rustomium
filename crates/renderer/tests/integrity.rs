//! Subresource Integrity in the renderer: scripts, modules, stylesheets
//! and `fetch()` responses that do not match their `integrity` metadata are
//! never used, nor are cross-origin ones requested without CORS. The page
//! comes from `127.0.0.1`, "the CDN" is `localhost` (another origin of the
//! same small HTTP server).

use std::io::{BufRead, BufReader, Write};
use std::net::{TcpListener, TcpStream};
use std::time::{Duration, Instant};

use rustomium_ipc::{ThreadLauncher, Transport};
use rustomium_net::{NetClient, NetConfig};
use rustomium_renderer::{
    FromRenderer, NavigationId, RendererOptions, Viewport, load_blocking, spawn_renderer,
};

const LIB: &str = "window.ran = (window.ran || 0) + 1;";
const LIB_DIGEST: &str = "sha384-FZSzo7lfYyJApky9WfV0F+17PLVdWtrh82GBzkeaeGHmZmxwZManFfil6eDEy+0L";
const CSS: &str = "#p { color: rgb(1, 2, 3) }";
const CSS_DIGEST: &str = "sha256-WwW/lnHa0GqkF76N52H/gBzTplmtIuGjW69lXulqnr0=";
const BAD_CSS: &str = "#p { background: rgb(9, 9, 9) }";
const MODULE: &str = "window.mod = (window.mod || 0) + 1;";
const MODULE_DIGEST: &str = "sha512-2r0YX0CWw0bG8HoQtVWlcDeW/Ycwv3H3KsS6oKYE2qGrAOcf+CbyDhzh8AnOGK1Z1xBMGvuytV53rH36yFnpKg==";
const DEPENDENCY: &str = "export default 1;";
/// The digest of another content.
const WRONG: &str = "sha384-hk44qyAzC8E49N5FefIIMN7nfaYgxNsrUQGgk8nQSxjHLJQJWX1foB8vpkeuhttj";

const PAGE: &str = r#"<!doctype html><title>pending</title><p id=p>text</p>
<script>
  const results = [];
  const EXPECTED = 17;
  const done = (r) => {
    results.push(r);
    if (results.length !== EXPECTED) return;
    const style = getComputedStyle(document.getElementById('p'));
    results.push('ran ' + window.ran, 'modules ' + window.mod, style.color, style.backgroundColor);
    document.title = results.sort().join('\n');
  };
  const CDN = 'http://localhost:PORT';
</script>
<script type=importmap>{ "imports": { "dep": "/dep.js" }, "integrity": { "/dep.js": "WRONG", "/map.js": "WRONG" } }</script>
<script src=/lib.js?1 integrity="LIB_DIGEST" onload="done('good load')" onerror="done('good error')"></script>
<script src=/lib.js?2 integrity="WRONG" onload="done('bad load')" onerror="done('bad error')"></script>
<script src=http://localhost:PORT/cors/lib.js integrity="LIB_DIGEST" crossorigin onload="done('cdn load')" onerror="done('cdn error')"></script>
<script src=http://localhost:PORT/cors/lib.js?2 integrity="WRONG" crossorigin onload="done('cdn bad load')" onerror="done('cdn bad error')"></script>
<script src=http://localhost:PORT/lib.js integrity="LIB_DIGEST" onload="done('cdn without cors load')" onerror="done('cdn without cors error')"></script>
<script src=http://localhost:PORT/lib.js?3 onload="done('cdn unchecked load')" onerror="done('cdn unchecked error')"></script>
<script src="data:text/javascript,window.ran=100" integrity="WRONG" onload="done('data load')" onerror="done('data error')"></script>
<link rel=stylesheet href=/good.css integrity="CSS_DIGEST" onload="done('css good load')" onerror="done('css good error')">
<link rel=stylesheet href=/bad.css integrity="WRONG" onload="done('css bad load')" onerror="done('css bad error')">
<script type=module src=/mod.js integrity="MODULE_DIGEST" onload="done('module good load')" onerror="done('module good error')"></script>
<script type=module src=/mod.js?2 integrity="WRONG" onload="done('module bad load')" onerror="done('module bad error')"></script>
<script type=module src=/map.js onload="done('mapped load')" onerror="done('mapped error')"></script>
<script type=module src=/imports.js onload="done('import load')" onerror="done('import error')"></script>
<script>
  const s = document.createElement('script');
  s.src = '/lib.js?4';
  s.integrity = 'WRONG';
  s.onload = () => done('dynamic load');
  s.onerror = () => done('dynamic error');
  document.head.append(s);
  const get = (name, url, init) => fetch(url, init).then((r) => r.text())
    .then((t) => done(name + ' ' + t.length), (e) => done(name + ' ' + e.name));
  get('fetch good', '/lib.js?5', { integrity: 'LIB_DIGEST' });
  get('fetch bad', new Request('/lib.js?6', { integrity: 'WRONG' }));
  get('fetch opaque', CDN + '/lib.js?7', { integrity: 'LIB_DIGEST', mode: 'no-cors' });
</script>"#;

fn handle(mut stream: TcpStream, port: u16) {
    let mut reader = BufReader::new(stream.try_clone().expect("clone"));
    let mut line = String::new();
    if reader.read_line(&mut line).is_err() {
        return;
    }
    loop {
        let mut h = String::new();
        if reader.read_line(&mut h).is_err() || h.trim().is_empty() {
            break;
        }
    }
    let target = line.split_whitespace().nth(1).unwrap_or("");
    let path = target.split('?').next().unwrap_or("");
    let page = PAGE
        .replace("PORT", &port.to_string())
        .replace("LIB_DIGEST", LIB_DIGEST)
        .replace("CSS_DIGEST", CSS_DIGEST)
        .replace("MODULE_DIGEST", MODULE_DIGEST)
        .replace("WRONG", WRONG);
    let js = "text/javascript";
    let (status, ty, body) = match path {
        "/page.html" => ("200 OK", "text/html", page.as_str()),
        "/lib.js" | "/cors/lib.js" => ("200 OK", js, LIB),
        "/good.css" => ("200 OK", "text/css", CSS),
        "/bad.css" => ("200 OK", "text/css", BAD_CSS),
        "/mod.js" | "/map.js" => ("200 OK", js, MODULE),
        "/imports.js" => ("200 OK", js, "import d from 'dep'; window.mod = 100 + d;"),
        "/dep.js" => ("200 OK", js, DEPENDENCY),
        _ => ("404 Not Found", "text/plain", ""),
    };
    let cors = if path.starts_with("/cors/") {
        "Access-Control-Allow-Origin: *\r\n"
    } else {
        ""
    };
    let _ = write!(
        stream,
        "HTTP/1.1 {status}\r\nContent-Type: {ty}\r\nContent-Length: {}\r\n{cors}Connection: close\r\n\r\n{body}",
        body.len()
    );
}

#[test]
fn resources_that_do_not_match_their_integrity_are_refused() {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let port = listener.local_addr().expect("addr").port();
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            std::thread::spawn(move || handle(stream, port));
        }
    });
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
    // The last results may come after the load is reported complete.
    let mut title = out.title;
    let deadline = Instant::now() + Duration::from_secs(30);
    while title == "pending" {
        let left = deadline.saturating_duration_since(Instant::now());
        match r.recv_timeout(left) {
            Ok(Some(FromRenderer::Title(t))) => title = t,
            Ok(Some(_)) if !left.is_zero() => {}
            _ => break,
        }
    }
    // (A title's white space is collapsed.)
    let expected = [
        "bad error",
        "cdn bad error",
        "cdn load",
        "cdn unchecked load",
        "cdn without cors error",
        "css bad error",
        "css good load",
        "data error",
        "dynamic error",
        "fetch bad TypeError",
        "fetch good 35",
        "fetch opaque TypeError",
        "good load",
        "import error",
        "mapped error",
        "module bad error",
        "module good load",
        "modules 1",
        "ran 3",
        "rgb(1, 2, 3)",
        "rgba(0, 0, 0, 0)",
    ];
    assert_eq!(title, expected.join(" "));
    let _ = r.shutdown();
}
