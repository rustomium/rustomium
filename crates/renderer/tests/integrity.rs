//! Subresource Integrity in the renderer: scripts, modules, stylesheets,
//! fonts and `fetch()` responses that do not match their `integrity` metadata are
//! never used, nor are cross-origin ones requested without CORS. The page
//! comes from `127.0.0.1`, "the CDN" is `localhost` (another origin of the
//! same small HTTP server).

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::{Arc, Mutex};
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

/// A page with an integrity policy (and reporting endpoints) in its
/// headers.
const POLICY_PAGE: &str = r#"<!doctype html><title>pending</title><p id=p>text</p>
<script>
  const results = [];
  const EXPECTED = 13;
  const done = (r) => {
    results.push(r);
    if (results.length !== EXPECTED) return;
    results.push('ran ' + window.ran, getComputedStyle(document.getElementById('p')).color);
    document.title = results.sort().join(' ');
  };
  new ReportingObserver((reports) => {
    for (const r of reports) {
      done(['report', r.body.destination, r.body.blockedURL.split('/').pop(), r.body.reportOnly].join(' '));
    }
  }).observe();
</script>
<script src=/lib.js?1 onload="done('bare load')" onerror="done('bare error')"></script>
<script src=/lib.js?2 crossorigin integrity="LIB_DIGEST" onload="done('good load')" onerror="done('good error')"></script>
<link rel=stylesheet href=/good.css onload="done('css load')" onerror="done('css error')">
<link rel="alternate stylesheet" disabled href=/bad.css id=other onload="done('alternative load')">
<link rel=stylesheet href="about:blank" onload="done('blank load')" onerror="done('blank error')">
<script>
  const get = (name, url, init) => fetch(url, init).then((r) => r.text())
    .then((t) => done(name + ' ' + t), (e) => done(name + ' ' + e.name));
  get('digest good', '/digest-good');
  get('digest bad', '/digest-bad');
  get('unsigned', '/lib.js?3', { integrity: 'KEY' });
  get('unsigned data', 'data:,x', { integrity: 'KEY' });
  new Worker('/worker.js').onmessage = (e) => done('worker ' + e.data);
  addEventListener('load', () => {
    const other = document.getElementById('other');
    if (other.sheet) done('alternative loaded early');
    other.disabled = false;
  });
</script>"#;

const FONT: &[u8] = include_bytes!("../../engine/text/tests/fixtures/ahem-subset.woff2");
const FONT_DIGEST: &str = "sha256-NNjTy6e4whl8Gkr3ecQps8iGAV/ml1mcF6D1Q2OA2Y8=";

/// Fonts of rules and of scripts, with request modifiers in their `url()`.
const FONT_PAGE: &str = r#"<!doctype html><title>pending</title>
<style>
  @font-face { font-family: good; src: url("/font?good" integrity("FONT_DIGEST")) }
  @font-face { font-family: bad; src: url("/font?bad" integrity("WRONG")) }
  @font-face { font-family: next; src: url("/font?first" integrity("WRONG")), url("/font?second") }
  @font-face { font-family: unknown; src: url("/font?unknown" integrity("FONT_DIGEST") other(x)), url("/font?known") }
  @font-face { font-family: credentials; src: url("http://localhost:PORT/credentials/font" cross-origin(use-credentials)) }
  @font-face { font-family: anonymous; src: url("http://localhost:PORT/credentials/font?2" cross-origin(anonymous)) }
  @font-face { font-family: silent; src: url("/font?silent" referrer-policy(no-referrer)) }
  @font-face { font-family: origin; src: url("/font?origin" referrer-policy(origin)) }
</style>
<script>
  const faces = [...document.fonts];
  const script = (name, src) => faces.push(new FontFace(name, src));
  script('script-good', 'url("/font?script-good" integrity("FONT_DIGEST"))');
  script('script-bad', 'url("/font?script-bad" integrity("WRONG"))');
  script('script-next', 'url("/font?script-first" integrity("WRONG")), url("/font?script-second")');
  // (Cookies do not depend on the port, nor go to another host.)
  fetch('http://localhost:PORT/credentials/cookie', { credentials: 'include' })
    .then(() => Promise.allSettled(faces.map((f) => f.load())))
    .then(() => { document.title = faces.map((f) => f.family + ' ' + f.status).join(', '); });
</script>"#;

/// `@import`s of `<style>` elements and of a sheet, with request modifiers
/// in their `url()`. The sheet `/sheet?x` gives the class `x` a color.
const IMPORT_PAGE: &str = r#"<!doctype html><title>pending</title>
<style>
  @import url("/sheet?good" integrity("sha256-Y50v15+Ow+7YTOKNkAiVXrsBB5rvHeVpIQ7URr+buJA="));
  @import url("/sheet?bad" integrity("WRONG"));
  @import url("http://localhost:PORT/sheet?opaque" integrity("sha256-WwPN01APMgUv80ImJEKyrMuKtfhZ9DwBHhHQXUSlNyE="));
  @import url("http://localhost:PORT/credentials/sheet?shared" cross-origin(use-credentials) integrity("sha256-qydV2tE2J0GHn7j2oIZcsZEyI+yS2g1t+ttKUW1jWxs="));
  @import url("http://localhost:PORT/sheet?refused" cross-origin(anonymous));
  @import url("/sheet?silent" referrer-policy(no-referrer));
  @import url("/sheet?unknown" other(x));
  @import url("/sheet?plain");
</style>
<style>@import url("/sheet?twice" integrity("WRONG"));</style>
<style media=print>@import url("/sheet?twice");</style>
<link rel=stylesheet href=/nested.css>
<body><script>
  addEventListener('load', () => {
    const names = ['good', 'bad', 'opaque', 'shared', 'refused', 'silent', 'unknown', 'plain', 'twice', 'inner', 'outer'];
    const p = document.body.appendChild(document.createElement('p'));
    document.title = names.filter((name) => {
      p.className = name;
      return getComputedStyle(p).color === 'rgb(1, 2, 3)';
    }).join(' ');
  });
</script>"#;
const NESTED: &str = "@import url('/sheet?inner' integrity('WRONG')); @import '/sheet?outer';";

/// The headers of the policy tests' responses.
fn headers(path: &str) -> &'static str {
    match path {
        "/policy.html" => {
            "Reporting-Endpoints: main=\"/reports\"\r\n\
             Integrity-Policy: blocked-destinations=(script), endpoints=(main)\r\n\
             Integrity-Policy-Report-Only: blocked-destinations=(style)\r\n"
        }
        "/worker.js" => "Integrity-Policy: blocked-destinations=(script)\r\n",
        // (Of "ok" and of another text.)
        "/digest-good" => {
            "Unencoded-Digest: sha-256=:Jok2eyBcFs4y7UIAlCuLix4mLfxw2byfvHfElpmk8d8=:\r\n"
        }
        "/digest-bad" => {
            "Unencoded-Digest: sha-256=:QJJcQK34rjFk0UdgeQE9PuJZrZ6J/G1S25Vzk9HRKdU=:\r\n"
        }
        p if p.starts_with("/cors/") => "Access-Control-Allow-Origin: *\r\n",
        _ => "",
    }
}

fn handle(mut stream: TcpStream, port: u16, reports: &Mutex<Vec<String>>) {
    let mut reader = BufReader::new(stream.try_clone().expect("clone"));
    let mut line = String::new();
    if reader.read_line(&mut line).is_err() {
        return;
    }
    let mut length = 0;
    let (mut referrer, mut cookie) = (String::from("none"), false);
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
            "referer" => v.trim().clone_into(&mut referrer),
            "cookie" => cookie = true,
            _ => {}
        }
    }
    let mut body = vec![0; length];
    if reader.read_exact(&mut body).is_err() {
        return;
    }
    let target = line.split_whitespace().nth(1).unwrap_or("");
    let path = target.split('?').next().unwrap_or("");
    if path == "/reports" {
        reports
            .lock()
            .expect("reports")
            .push(String::from_utf8_lossy(&body).into_owned());
    }
    if path.ends_with("/font") || path.ends_with("/sheet") {
        let referrer = referrer.replace(&format!("http://127.0.0.1:{port}"), "");
        reports
            .lock()
            .expect("reports")
            .push(format!("{target} {referrer} {cookie}"));
    }
    let page = match path {
        "/policy.html" => POLICY_PAGE,
        "/fonts.html" => FONT_PAGE,
        "/imports.html" => IMPORT_PAGE,
        _ => PAGE,
    };
    let page = page
        .replace(
            "KEY",
            "ed25519-JrQLj5P/89iXES9+vFgrIy29clF9CC/oPPsw3c5D0bs=",
        )
        .replace("PORT", &port.to_string())
        .replace("FONT_DIGEST", FONT_DIGEST)
        .replace("LIB_DIGEST", LIB_DIGEST)
        .replace("CSS_DIGEST", CSS_DIGEST)
        .replace("MODULE_DIGEST", MODULE_DIGEST)
        .replace("WRONG", WRONG);
    let js = "text/javascript";
    let name = target.split('?').nth(1).unwrap_or("");
    let nested = NESTED.replace("WRONG", WRONG);
    let sheet = format!(".{name} {{ color: rgb(1, 2, 3) }}");
    let (status, ty, body) = match path {
        "/page.html" | "/policy.html" | "/fonts.html" | "/imports.html" => {
            ("200 OK", "text/html", page.as_str())
        }
        "/lib.js" | "/cors/lib.js" => ("200 OK", js, LIB),
        "/sheet" | "/credentials/sheet" => ("200 OK", "text/css", sheet.as_str()),
        "/nested.css" => ("200 OK", "text/css", nested.as_str()),
        "/good.css" => ("200 OK", "text/css", CSS),
        "/bad.css" => ("200 OK", "text/css", BAD_CSS),
        "/mod.js" | "/map.js" => ("200 OK", js, MODULE),
        "/imports.js" => ("200 OK", js, "import d from 'dep'; window.mod = 100 + d;"),
        "/dep.js" => ("200 OK", js, DEPENDENCY),
        "/worker.js" => (
            "200 OK",
            js,
            "try { importScripts('/lib.js?4'); postMessage('imported'); } catch (e) { postMessage(e.name); }",
        ),
        "/digest-good" | "/digest-bad" => ("200 OK", "text/plain", "ok"),
        "/reports" => ("200 OK", "text/plain", ""),
        // (Their body is not text: see below.)
        "/font" | "/credentials/font" | "/credentials/cookie" => ("200 OK", "font/woff2", ""),
        _ => ("404 Not Found", "text/plain", ""),
    };
    let body = if path.ends_with("/font") {
        FONT
    } else {
        body.as_bytes()
    };
    let headers = if path.starts_with("/credentials/") {
        format!(
            "Access-Control-Allow-Origin: http://127.0.0.1:{port}\r\n\
             Access-Control-Allow-Credentials: true\r\nSet-Cookie: a=b\r\n"
        )
    } else {
        headers(path).to_owned()
    };
    let _ = write!(
        stream,
        "HTTP/1.1 {status}\r\nContent-Type: {ty}\r\nContent-Length: {}\r\n{headers}Connection: close\r\n\r\n",
        body.len()
    );
    let _ = stream.write_all(body);
}

/// Loads the page at `path` and waits for its title to change; also the
/// bodies posted to `/reports`, or the fonts and `/sheet`s asked for (each with its
/// referrer and whether it came with cookies).
fn run(path: &str) -> (String, Vec<String>) {
    let reports = Arc::new(Mutex::new(Vec::new()));
    let got = reports.clone();
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let port = listener.local_addr().expect("addr").port();
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let got = got.clone();
            std::thread::spawn(move || handle(stream, port, &got));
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
        &format!("http://127.0.0.1:{port}{path}"),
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
    let _ = r.shutdown();
    let reports = reports.lock().expect("reports").clone();
    (title, reports)
}

#[test]
fn integrity_policies_of_the_response_are_enforced_and_reported() {
    let (title, reports) = run("/policy.html");
    let expected = [
        "alternative load",
        "bare error",
        "blank error",
        "css load",
        "digest bad TypeError",
        "digest good ok",
        "good load",
        "ran 1",
        "report script lib.js?1 false",
        "report style bad.css true",
        "report style good.css true",
        "rgb(1, 2, 3)",
        "unsigned TypeError",
        "unsigned data TypeError",
        "worker NetworkError",
    ];
    assert_eq!(title, expected.join(" "));
    // (Only the enforced policy has an endpoint.)
    assert_eq!(reports.len(), 1, "{reports:?}");
    for part in [
        "\"type\":\"integrity-violation\"",
        "/lib.js?1\"",
        "\"reportOnly\":false",
    ] {
        assert!(reports[0].contains(part), "{part} in {}", reports[0]);
    }
}

#[test]
fn resources_that_do_not_match_their_integrity_are_refused() {
    let (title, _) = run("/page.html");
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
}

#[test]
fn fonts_follow_the_request_modifiers_of_their_url() {
    let (title, mut asked) = run("/fonts.html");
    let expected = [
        "good loaded",
        "bad error",
        "next loaded",
        "unknown loaded",
        "credentials loaded",
        "anonymous loaded",
        "silent loaded",
        "origin loaded",
        "script-good loaded",
        "script-bad error",
        "script-next loaded",
    ];
    assert_eq!(title, expected.join(", "));
    asked.sort();
    let page = "/fonts.html false";
    let expected = [
        "/credentials/font / true".to_owned(),
        "/credentials/font?2 / false".to_owned(),
        format!("/font?bad {page}"),
        format!("/font?first {page}"),
        format!("/font?good {page}"),
        format!("/font?known {page}"),
        "/font?origin / false".to_owned(),
        format!("/font?script-bad {page}"),
        format!("/font?script-first {page}"),
        format!("/font?script-good {page}"),
        format!("/font?script-second {page}"),
        format!("/font?second {page}"),
        "/font?silent none false".to_owned(),
    ];
    assert_eq!(asked, expected);
}

#[test]
fn imports_follow_the_request_modifiers_of_their_url() {
    let (title, mut asked) = run("/imports.html");
    assert_eq!(title, "good shared silent plain outer");
    asked.sort();
    let page = "/imports.html false";
    let expected = [
        "/credentials/sheet?shared / false".to_owned(),
        format!("/sheet?bad {page}"),
        format!("/sheet?good {page}"),
        "/sheet?inner /nested.css false".to_owned(),
        "/sheet?opaque / false".to_owned(),
        "/sheet?outer /nested.css false".to_owned(),
        format!("/sheet?plain {page}"),
        "/sheet?refused / false".to_owned(),
        "/sheet?silent none false".to_owned(),
        // (One for each way to ask for it.)
        format!("/sheet?twice {page}"),
        format!("/sheet?twice {page}"),
    ];
    assert_eq!(asked, expected);
}
