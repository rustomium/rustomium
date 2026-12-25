//! `@import` in `<style>` elements: what is requested, and how the page
//! sees it (through the real loader: a server on the loopback and a
//! renderer; the page reports with a request to `/report?…`).

use std::io::{BufRead, BufReader, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::mpsc::{Sender, channel};
use std::time::Duration;

use rustomium_ipc::{ThreadLauncher, Transport};
use rustomium_net::{NetClient, NetConfig};
use rustomium_renderer::{NavigationId, RendererOptions, ToRenderer, Viewport, spawn_renderer};

/// A request: its path and query, and its headers in lower case.
type Request = (String, Vec<String>);

fn respond(stream: &mut TcpStream, status: &str, headers: &str, body: &str) {
    let response = format!(
        "HTTP/1.1 {status}\r\n{headers}Cache-Control: no-store\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    let _ = stream.write_all(response.as_bytes());
}

fn handle(mut stream: TcpStream, files: &[(&str, &str)], seen: &Sender<Request>) {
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
    let _ = seen.send((path.clone(), headers));
    if path.contains("slow") {
        std::thread::sleep(Duration::from_millis(400));
    }
    let file = path.split('?').next().unwrap_or("");
    let ty = if file.ends_with(".css") {
        "Content-Type: text/css\r\n"
    } else {
        "Content-Type: text/html\r\n"
    };
    match files.iter().find(|(p, _)| *p == file) {
        // (A first line `CSP: …` is the policy.)
        Some((_, body)) => match body.strip_prefix("CSP: ").and_then(|b| b.split_once('\n')) {
            Some((policy, body)) => {
                let headers = format!("{ty}Content-Security-Policy: {policy}\r\n");
                respond(&mut stream, "200 OK", &headers, body);
            }
            None => respond(&mut stream, "200 OK", ty, body),
        },
        None => respond(&mut stream, "404 Not Found", ty, ""),
    }
}

/// Loads `/` of `files`; what the page reported, and the requests before.
fn load(files: &'static [(&'static str, &'static str)]) -> (String, Vec<Request>) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let port = listener.local_addr().expect("addr").port();
    let (seen, requests) = channel();
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let _ = stream.set_nodelay(true);
            let seen = seen.clone();
            std::thread::spawn(move || handle(stream, files, &seen));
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
    r.send(ToRenderer::Resize(Viewport {
        width: 200.0,
        height: 200.0,
        scale: 1.0,
        dark: false,
    }));
    r.send(ToRenderer::Navigate {
        id: NavigationId(1),
        url: format!("http://127.0.0.1:{port}/"),
    });
    let mut before = Vec::new();
    loop {
        let request = requests
            .recv_timeout(Duration::from_secs(20))
            .unwrap_or_else(|_| panic!("no report after {before:?}"));
        if let Some(report) = request.0.strip_prefix("/report?") {
            let report = report.replace("%20", " ").replace("%22", "\"");
            r.send(ToRenderer::Shutdown);
            return (report, before);
        }
        before.push(request);
    }
}

fn paths(requests: &[Request]) -> Vec<&str> {
    let mut paths: Vec<&str> = requests
        .iter()
        .map(|(p, _)| p.as_str())
        .filter(|p| p.ends_with(".css"))
        .collect();
    paths.sort_unstable();
    paths
}

fn header<'a>(requests: &'a [Request], path: &str, name: &str) -> Option<&'a str> {
    let (_, headers) = requests.iter().find(|(p, _)| p == path)?;
    let line = headers.iter().find(|h| h.split(':').next() == Some(name))?;
    Some(line.split_once(':')?.1.trim())
}

/// Chains (with a cycle), conditions, layers, `<base>`, the events, the
/// requests and their timing entries.
#[test]
fn imports_load_and_apply() {
    let (report, requests) = load(&[
        (
            "/",
            r#"<!doctype html><head><base href="/css/"><script>var log = [];</script>
            <style onload="log.push('style')">
              @layer low;
              @import "a.css";
              @import url(m.css) (min-width: 1px);
              @import "p.css" print;
              @import "l.css" layer(low);
              @import "s.css" supports(display: grid);
              @import "no.css" supports(foo: bar);
              #layered { width: 6px }
            </style>
            <style onload="log.push('plain')">p { color: red }</style></head>
            <div id=a></div><div id=b></div><div id=c></div><div id=m></div><div id=layered></div><div id=s></div>
            <script>
            onload = () => {
              const w = (id) => parseInt(getComputedStyle(document.getElementById(id)).width);
              const timing = performance.getEntriesByType('resource')
                .map((e) => e.name.split('/').pop() + '=' + e.initiatorType + '=' + e.renderBlockingStatus).sort();
              location.href; fetch('/report?' + [log.sort(), ['a', 'b', 'c', 'm', 'layered', 's'].map(w), timing].join(';'));
            };
            </script>"#,
        ),
        ("/css/a.css", "@import 'deep/b-slow.css'; #a { width: 1px }"),
        (
            "/css/deep/b-slow.css",
            "@import 'c-slow.css'; #b { width: 2px }",
        ),
        (
            "/css/deep/c-slow.css",
            "@import '../a.css'; @import 'b-slow.css'; #c { width: 3px }",
        ),
        ("/css/m.css", "#m { width: 4px }"),
        ("/css/p.css", "#m { width: 9px !important }"),
        ("/css/l.css", "#layered { width: 9px; }"),
        ("/css/s.css", "#s { width: 5px }"),
    ]);
    assert_eq!(
        report,
        "plain,style;1,2,3,4,6,5;a.css=css=blocking,b-slow.css=css=blocking,c-slow.css=css=blocking,\
         l.css=css=blocking,m.css=css=blocking,p.css=css=non-blocking,s.css=css=blocking"
    );
    assert_eq!(
        paths(&requests),
        [
            "/css/a.css",
            "/css/deep/b-slow.css",
            "/css/deep/c-slow.css",
            "/css/l.css",
            "/css/m.css",
            "/css/p.css",
            "/css/s.css"
        ]
    );
    let at = |path, name| header(&requests, path, name);
    assert_eq!(at("/css/a.css", "sec-fetch-dest"), Some("style"));
    assert_eq!(at("/css/a.css", "sec-fetch-mode"), Some("no-cors"));
    // The referrer is the document, or the sheet with the rule.
    let host = at("/", "host").expect("host").to_owned();
    assert_eq!(
        at("/css/a.css", "referer"),
        Some(&*format!("http://{host}/"))
    );
    assert_eq!(
        at("/css/deep/b-slow.css", "referer"),
        Some(&*format!("http://{host}/css/a.css"))
    );
}

/// Elements that scripts insert and change, rules of the CSSOM, shadow
/// trees and frames; what a tree of the page loaded is not asked again.
#[test]
fn scripts_shadow_trees_and_frames() {
    let (report, requests) = load(&[
        (
            "/",
            r#"<!doctype html><style id=changed></style><style id=cssom></style>
            <div id=a></div><div id=b></div><div id=c></div><div id=h></div><div id=h2></div>
            <iframe src="/sub/frame.html"></iframe>
            <script>
            const log = [];
            const w = (e) => parseInt(getComputedStyle(e).width);
            const made = document.createElement('style');
            const events = [];
            const wait = (s) => events.push(new Promise((r) => {
              s.onload = () => { log.push('load'); r(); };
              s.onerror = () => { log.push('error'); r(); };
            }));
            wait(made); wait(changed);
            made.textContent = '@import "a.css"';
            document.head.append(made);
            cssom.sheet.insertRule('@import "c.css"', 0);
            const roots = [h, h2].map((h) => {
              const r = h.attachShadow({ mode: 'open' });
              r.innerHTML = '<style>@import "s.css";</style><link rel=stylesheet href=l.css><p id=s></p><p id=l></p>';
              return r;
            });
            onload = async () => {
              changed.textContent = '@import "b.css"; @import "missing.css";';
              wait(changed);
              await Promise.all(events);
              const f = document.querySelector('iframe').contentDocument;
              const shadow = roots.flatMap((r) => [w(r.getElementById('s')), w(r.getElementById('l'))]);
              fetch('/report?' + [w(a), w(b), w(c), shadow, w(f.getElementById('f')), log].join(';'));
            };
            </script>"#,
        ),
        ("/a.css", "#a { width: 1px }"),
        ("/b.css", "#b { width: 2px }"),
        ("/c.css", "#c { width: 3px }"),
        ("/s.css", "#s { width: 4px }"),
        ("/l.css", "#l { width: 5px }"),
        (
            "/sub/frame.html",
            "<!doctype html><style>@import 'f-slow.css';</style><div id=f></div>",
        ),
        ("/sub/f-slow.css", "#f { width: 6px }"),
    ]);
    assert_eq!(report, "1;2;3;4,5,4,5;6;load,load,error");
    let paths = paths(&requests);
    assert_eq!(paths.iter().filter(|p| **p == "/s.css").count(), 1);
    let host = header(&requests, "/", "host").expect("host");
    assert_eq!(
        header(&requests, "/sub/f-slow.css", "referer"),
        Some(&*format!("http://{host}/sub/frame.html"))
    );
}

/// `style-src` applies to imports, also those of allowed sheets.
#[test]
fn the_policy_applies_to_imports() {
    let (report, requests) = load(&[
        (
            "/",
            "CSP: style-src 'unsafe-inline' http://127.0.0.1:*/ok/\n<!doctype html>
            <script>const log = []; const refused = [];
            document.addEventListener('securitypolicyviolation', (e) =>
              refused.push(e.effectiveDirective + ' ' + e.blockedURI.split('/').pop()));</script>
            <style onload=\"log.push('load')\" onerror=\"log.push('error')\">
            @import '/ok/a.css'; @import '/no.css';</style><div id=a></div>
            <script>onload = () => setTimeout(() => fetch('/report?' +
              [getComputedStyle(a).width, log, refused.sort()].join(';')), 50)</script>",
        ),
        ("/ok/a.css", "@import '/no2.css'; #a { width: 1px }"),
        ("/no.css", "#a { width: 9px !important }"),
        ("/no2.css", "#a { width: 9px !important }"),
    ]);
    assert_eq!(
        report,
        "1px;error;style-src-elem no.css,style-src-elem no2.css"
    );
    assert_eq!(paths(&requests), ["/ok/a.css"]);
}
