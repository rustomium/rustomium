//! What frames show of answers that are not a plain HTML page: error
//! statuses, other types, refused and missing ones, downloads; in the
//! process of the page (`127.0.0.1`) and in one of their own
//! (`localhost`).

use std::collections::{BTreeMap, HashMap};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use rustomium_net::{NetClient, NetConfig};
use rustomium_renderer::protocol::DownloadBody;
use rustomium_renderer::{RendererOptions, Viewport};

use super::{NavAction, Tab, TabUpdate};

/// A page that tells its parent that it runs.
const HELLO: &str = "<!doctype html><meta charset=utf-8><title>hello</title>\
    <script>parent.postMessage('runs ' + location.pathname, '*')</script><p>hello</p>";

/// Loads each of `CASES` (`<element> <host> <path>`) in a frame, and posts
/// what becomes of it to `/report`: `<case> = <loads>x <what is seen>`.
const PROBE: &str = r"<!doctype html><title>-</title><script>
const runs = {};
onmessage = (e) => { runs[(e.origin === 'null' ? '' : new URL(e.origin).hostname) + e.data.slice(5)] = 1; };
const sleep = (ms) => new Promise((r) => setTimeout(r, ms));
function seen(el) {
  let d = null;
  try { d = el.contentDocument; } catch (e) {}
  if (!d) {
    try { void el.contentWindow.document; return 'readable window?'; } catch (e) {}
    return 'closed';
  }
  if (d.URL === 'about:blank') return 'blank';
  const img = d.images[0];
  const text = (d.body || d.documentElement).textContent.trim().slice(0, 24);
  return [new URL(d.URL).pathname, d.contentType, d.characterSet, d.defaultView.origin === origin ? 'own' : 'other',
          img ? img.naturalWidth + 'x' + img.naturalHeight : text].join(' ');
}
async function probe(c) {
  const [kind, host, path] = c.split(' ');
  const [name, ...flags] = kind.split('.');
  const el = document.createElement(name);
  if (flags.length) el.setAttribute('sandbox', flags[0] === 'none' ? '' : flags.join(' '));
  let loads = 0, errors = 0;
  el.onload = () => { loads++; };
  el.onerror = () => { errors++; };
  const url = path.includes('://') ? path : `http://${host}:${location.port}${path}`;
  el[name === 'object' ? 'data' : 'src'] = url;
  if (name === 'object') el.textContent = 'fallback';
  document.body.append(el);
  for (let i = 0; i < (path.includes('://') ? 600 : 100) && !loads && !errors; i++) await sleep(20);
  await sleep(100);
  let out = `${loads}x ${seen(el)}`;
  if (errors) out += ' error';
  if (runs[host + path]) out += ' runs';
  return `${c} = ${out}`;
}
onload = async () => {
  await sleep(50);
  const all = await Promise.all(CASES.map(probe));
  fetch('/report', { method: 'POST', body: all.join('\n') });
};
</script><body>";

#[derive(Debug, Clone)]
struct Heard {
    method: String,
    path: String,
    body: String,
}

struct Server {
    port: u16,
    log: Arc<Mutex<Vec<Heard>>>,
}

type Pages = Arc<HashMap<String, String>>;

impl Server {
    /// Serves `pages` as HTML, and `/<status>/<kind>` (see [`content`]).
    fn new(pages: &[(&str, &str)]) -> Server {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let port = listener.local_addr().expect("address").port();
        let pages: Pages = Arc::new(
            pages
                .iter()
                .map(|(path, html)| (path.to_string(), html.replace("PORT", &port.to_string())))
                .collect(),
        );
        let log = Arc::new(Mutex::new(Vec::new()));
        let heard = log.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let (pages, heard) = (pages.clone(), heard.clone());
                std::thread::spawn(move || answer(stream, &pages, &heard));
            }
        });
        Server { port, log }
    }

    /// One whose `/page` probes `cases`.
    fn probing(cases: &[&str]) -> Server {
        let cases: Vec<String> = cases.iter().map(|c| format!("'{c}'")).collect();
        let page = PROBE.replace("CASES", &format!("[{}]", cases.join(",")));
        Server::new(&[("/page", &page)])
    }

    fn url(&self, path: &str) -> String {
        format!("http://127.0.0.1:{}{path}", self.port)
    }

    fn heard(&self) -> Vec<Heard> {
        self.log.lock().unwrap().clone()
    }

    /// The requests of `path`, as `METHOD body`.
    fn lines(&self, path: &str) -> Vec<String> {
        let heard = self.heard();
        let of = heard.iter().filter(|h| h.path == path);
        of.map(|h| format!("{} {}", h.method, h.body).trim().to_owned())
            .collect()
    }
}

/// Status headers and body of `/<status>/<kind>`.
fn content(kind: &str) -> (String, Vec<u8>) {
    let typed = |t: &str| format!("Content-Type: {t}\r\n");
    let html = || HELLO.as_bytes().to_vec();
    let with = |h: &str| (format!("{}{h}\r\n", typed("text/html")), html());
    match kind {
        "text" => (typed("text/plain"), b"\n<b>text</b> \xc3\xa9".to_vec()),
        "latin" => (
            typed("text/plain; charset=windows-1252"),
            b"caf\xe9".to_vec(),
        ),
        "json" => (typed("application/json"), br#"{"a":1}"#.to_vec()),
        "js" => (typed("text/javascript"), b"let a = 1;".to_vec()),
        "css" => (typed("text/css"), b"a { }".to_vec()),
        "png" => (typed("image/png"), png()),
        "svg" => (
            typed("image/svg+xml"),
            b"<svg xmlns='http://www.w3.org/2000/svg'><title>svg</title></svg>".to_vec(),
        ),
        "xml" => (typed("text/xml"), b"<a>xml</a>".to_vec()),
        "untyped" => (String::new(), html()),
        "bogus" => (typed("html"), html()),
        "nosniff" => ("X-Content-Type-Options: nosniff\r\n".into(), html()),
        "lying" => (typed("text/plain"), html()),
        "empty" => (typed("text/html"), Vec::new()),
        "bin" => (typed("application/octet-stream"), b"\0\x01".to_vec()),
        "video" => (typed("video/mp4"), b"\0\0\0".to_vec()),
        "attached" => with("Content-Disposition: attachment; filename=\"a.html\""),
        "deny" => with("X-Frame-Options: DENY"),
        "sameorigin" => with("X-Frame-Options: SAMEORIGIN"),
        "alone" => with("Content-Security-Policy: frame-ancestors 'none'"),
        "textalone" => (
            format!(
                "{}Content-Security-Policy: frame-ancestors 'none'\r\n",
                typed("text/plain")
            ),
            b"secret".to_vec(),
        ),
        "strict" => (
            format!(
                "{}Content-Security-Policy: default-src 'none'\r\n",
                typed("text/plain")
            ),
            b"strict".to_vec(),
        ),
        "strictpng" => (
            format!(
                "{}Content-Security-Policy: default-src 'none'\r\n",
                typed("image/png")
            ),
            png(),
        ),
        "pdf" => (typed("application/pdf"), b"%PDF-1.4 broken".to_vec()),
        "boxedpdf" => (
            format!(
                "{}Content-Security-Policy: default-src 'none'; sandbox\r\n",
                typed("application/pdf")
            ),
            b"%PDF-1.4 broken".to_vec(),
        ),
        "boxed" => (
            format!(
                "{}Content-Security-Policy: sandbox\r\n",
                typed("application/json")
            ),
            b"{}".to_vec(),
        ),
        _ => (typed("text/html"), html()),
    }
}

/// A white image of 3 by 2 pixels.
fn png() -> Vec<u8> {
    b"\x89\x50\x4e\x47\x0d\x0a\x1a\x0a\x00\x00\x00\x0d\x49\x48\x44\x52\x00\x00\x00\x03\
        \x00\x00\x00\x02\x08\x00\x00\x00\x00\xb8\x1f\x39\xc6\x00\x00\x00\x10\x49\x44\x41\
        \x54\x78\xda\x63\xf8\xff\xff\x3f\xc3\xff\xff\xff\x01\x17\xf0\x05\xfb\xc7\x2f\x46\
        \xdd\x00\x00\x00\x00\x49\x45\x4e\x44\xae\x42\x60\x82"
        .to_vec()
}

fn answer(mut stream: TcpStream, pages: &Pages, log: &Mutex<Vec<Heard>>) {
    let mut reader = BufReader::new(stream.try_clone().expect("clone"));
    let mut line = String::new();
    if reader.read_line(&mut line).is_err() {
        return;
    }
    let mut words = line.split_whitespace().map(str::to_owned);
    let method = words.next().unwrap_or_default();
    let path = words.next().unwrap_or_default();
    let mut length = 0;
    loop {
        let mut h = String::new();
        if reader.read_line(&mut h).is_err() || h.trim().is_empty() {
            break;
        }
        if let Some(v) = h.to_ascii_lowercase().strip_prefix("content-length:") {
            length = v.trim().parse().unwrap_or(0);
        }
    }
    let mut body = vec![0; length];
    let _ = reader.read_exact(&mut body);
    log.lock().unwrap().push(Heard {
        method,
        path: path.clone(),
        body: String::from_utf8_lossy(&body).into_owned(),
    });
    let mut parts = path.trim_start_matches('/').splitn(2, '/');
    let status: Option<u16> = parts.next().and_then(|s| s.parse().ok());
    let (status, headers, body) = match (pages.get(&path), status) {
        (Some(html), _) => (
            200,
            "Content-Type: text/html\r\n".into(),
            html.clone().into(),
        ),
        (None, Some(status)) => {
            let (headers, body) = content(parts.next().unwrap_or(""));
            let none = matches!(status, 204 | 304);
            (status, headers, if none { Vec::new() } else { body })
        }
        (None, None) => (200, String::new(), Vec::new()),
    };
    let _ = write!(
        stream,
        "HTTP/1.1 {status} X\r\n{headers}Cache-Control: no-store\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    let _ = stream.write_all(&body);
}

fn open(server: &Server) -> Tab {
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
    let mut tab = Tab::new(1, net, None, options, viewport);
    tab.navigate(&server.url("/page"), NavAction::Push, 0.0);
    tab
}

type Downloads = Vec<(String, Option<DownloadBody>)>;

/// Does what the window does until `done` holds; the downloads the page
/// asked for.
fn pump(tab: &mut Tab, within: Duration, mut done: impl FnMut(&Tab) -> bool) -> (bool, Downloads) {
    let mut downloads = Vec::new();
    let deadline = Instant::now() + within;
    while Instant::now() < deadline {
        for update in tab.poll() {
            match update {
                TabUpdate::Navigate(url, _, request) => {
                    tab.navigate_as(&url, NavAction::Push, 0.0, request);
                }
                TabUpdate::Download { url, body, .. } => {
                    downloads.push((url, body.map(|b| *b)));
                }
                _ => {}
            }
        }
        if done(tab) {
            return (true, downloads);
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    (false, downloads)
}

/// What became of each of `cases`, with the paths that were downloaded.
fn probe(cases: &[&str]) -> (BTreeMap<String, String>, Vec<String>) {
    let server = Server::probing(cases);
    let mut tab = open(&server);
    let (seen, downloads) = pump(&mut tab, Duration::from_secs(30), |_| {
        !server.lines("/report").is_empty()
    });
    assert!(seen, "no report; heard: {:#?}", server.heard());
    let report = server.lines("/report").remove(0);
    let report = report
        .trim_start_matches("POST ")
        .lines()
        .filter_map(|l| l.split_once(" = "))
        .map(|(case, what)| (case.to_owned(), what.to_owned()))
        .collect();
    let origin = |url: &str| url.splitn(4, '/').nth(3).unwrap_or("").to_owned();
    let mut downloads: Vec<String> = downloads.iter().map(|(u, _)| origin(u)).collect();
    downloads.sort();
    (report, downloads)
}

/// Compares everything at once, to see it all when something is wrong.
fn check(expected: &[(&str, &str)]) -> Vec<String> {
    let cases: Vec<&str> = expected.iter().map(|(c, _)| *c).collect();
    let (seen, downloads) = probe(&cases);
    let wrong: Vec<String> = expected
        .iter()
        .filter(|(case, what)| seen.get(*case).map(String::as_str) != Some(*what))
        .map(|(case, what)| format!("{case}: {:?}, not {what:?}", seen.get(*case)))
        .collect();
    assert!(wrong.is_empty(), "{wrong:#?}\ndownloads: {downloads:?}");
    downloads
}

#[test]
fn error_statuses_show_their_document() {
    check(&[
        (
            "iframe 127.0.0.1 /404/html",
            "1x /404/html text/html UTF-8 own hello runs",
        ),
        (
            "iframe 127.0.0.1 /403/html",
            "1x /403/html text/html UTF-8 own hello runs",
        ),
        (
            "iframe 127.0.0.1 /500/json",
            "1x /500/json application/json UTF-8 own {\"a\":1}",
        ),
        (
            "iframe 127.0.0.1 /404/png",
            "1x /404/png image/png UTF-8 own 3x2",
        ),
        ("embed 127.0.0.1 /501/html", "1x closed runs"),
        ("iframe localhost /404/html", "1x closed runs"),
        ("iframe localhost /500/json", "1x closed"),
    ]);
}

#[test]
fn texts_and_images_have_documents() {
    check(&[
        (
            "iframe 127.0.0.1 /200/text",
            "1x /200/text text/plain UTF-8 own <b>text</b> \u{e9}",
        ),
        (
            "iframe 127.0.0.1 /200/latin",
            "1x /200/latin text/plain windows-1252 own caf\u{e9}",
        ),
        (
            "iframe 127.0.0.1 /200/json",
            "1x /200/json application/json UTF-8 own {\"a\":1}",
        ),
        (
            "iframe 127.0.0.1 /200/js",
            "1x /200/js text/javascript UTF-8 own let a = 1;",
        ),
        (
            "iframe 127.0.0.1 /200/css",
            "1x /200/css text/css UTF-8 own a { }",
        ),
        (
            "iframe 127.0.0.1 /200/png",
            "1x /200/png image/png UTF-8 own 3x2",
        ),
        (
            "iframe 127.0.0.1 /200/svg",
            "1x /200/svg image/svg+xml UTF-8 own svg",
        ),
        (
            "iframe 127.0.0.1 /200/xml",
            "1x /200/xml text/xml UTF-8 own xml",
        ),
        (
            "object 127.0.0.1 /200/text",
            "1x /200/text text/plain UTF-8 own <b>text</b> \u{e9}",
        ),
        ("iframe localhost /200/text", "1x closed"),
        ("iframe localhost /200/png", "1x closed"),
    ]);
}

#[test]
fn types_are_guessed_as_in_tabs_only_if_they_may_be() {
    check(&[
        (
            "iframe 127.0.0.1 /200/untyped",
            "1x /200/untyped text/html UTF-8 own hello runs",
        ),
        (
            "iframe 127.0.0.1 /200/bogus",
            "1x /200/bogus text/html UTF-8 own hello runs",
        ),
        (
            "iframe 127.0.0.1 /200/nosniff",
            "1x /200/nosniff text/plain UTF-8 own <!doctype html><meta cha",
        ),
        (
            "iframe 127.0.0.1 /200/lying",
            "1x /200/lying text/plain UTF-8 own <!doctype html><meta cha",
        ),
        ("iframe localhost /200/untyped", "1x closed runs"),
        ("iframe localhost /200/nosniff", "1x closed"),
    ]);
}

#[test]
fn refused_and_failed_documents_look_like_those_of_others() {
    let gone = "iframe 127.0.0.1 http://127.0.0.1:1/gone";
    check(&[
        (gone, "1x closed"),
        ("iframe 127.0.0.1 /200/deny", "1x closed"),
        ("iframe 127.0.0.1 /404/deny", "1x closed"),
        ("iframe 127.0.0.1 /200/alone", "1x closed"),
        ("iframe 127.0.0.1 /200/textalone", "1x closed"),
        ("iframe 127.0.0.1 /500/alone", "1x closed"),
        (
            "iframe 127.0.0.1 /200/sameorigin",
            "1x /200/sameorigin text/html UTF-8 own hello runs",
        ),
        ("iframe localhost /200/deny", "1x closed"),
        ("iframe localhost /404/alone", "1x closed"),
        ("iframe localhost /200/textalone", "1x closed"),
        ("iframe localhost /200/sameorigin", "1x closed"),
        ("iframe localhost http://localhost:1/gone", "1x closed"),
    ]);
}

#[test]
fn policies_hold_for_made_documents_but_not_for_their_markup() {
    check(&[
        (
            "iframe 127.0.0.1 /200/strict",
            "1x /200/strict text/plain UTF-8 own strict",
        ),
        (
            "iframe 127.0.0.1 /200/strictpng",
            "1x /200/strictpng image/png UTF-8 own 3x2",
        ),
        ("iframe 127.0.0.1 /200/boxed", "1x closed"),
        ("iframe.none 127.0.0.1 /404/text", "1x closed"),
    ]);
}

#[test]
fn a_pdf_keeps_its_policies() {
    let (seen, _) = probe(&[
        "iframe 127.0.0.1 /200/pdf",
        "iframe 127.0.0.1 /404/pdf",
        "iframe 127.0.0.1 /200/boxedpdf",
    ]);
    for path in ["/200/pdf", "/404/pdf"] {
        let what = &seen[&format!("iframe 127.0.0.1 {path}")];
        let expected = format!("1x {path} application/pdf UTF-8 own ");
        assert!(what.starts_with(&expected), "{what}");
    }
    assert_eq!(seen["iframe 127.0.0.1 /200/boxedpdf"], "1x closed");
}

#[test]
fn objects_fall_back_and_embeds_stay_empty() {
    let downloads = check(&[
        ("object 127.0.0.1 /404/html", "0x closed error"),
        ("object 127.0.0.1 /500/text", "0x closed error"),
        ("object 127.0.0.1 /200/bin", "0x closed error"),
        ("object 127.0.0.1 /200/alone", "0x closed error"),
        (
            "object 127.0.0.1 /200/html",
            "1x /200/html text/html UTF-8 own hello runs",
        ),
        ("object localhost /404/html", "0x closed error"),
        ("object localhost /200/bin", "0x closed error"),
        ("object localhost /200/deny", "0x closed error"),
        ("object localhost /200/html", "1x closed runs"),
        ("embed 127.0.0.1 /200/bin", "0x closed"),
    ]);
    assert_eq!(downloads, [""; 0]);
}

#[test]
fn no_document_leaves_the_one_that_is_there() {
    let downloads = check(&[
        ("iframe 127.0.0.1 /204/html", "0x blank"),
        ("iframe 127.0.0.1 /205/html", "0x blank"),
        ("iframe localhost /204/html", "0x blank"),
    ]);
    assert_eq!(downloads, [""; 0]);
}

#[test]
fn attachments_and_unknown_types_are_downloads() {
    let downloads = check(&[
        ("iframe 127.0.0.1 /200/attached", "0x blank"),
        ("iframe 127.0.0.1 /200/bin", "0x blank"),
        ("iframe localhost /200/attached", "0x blank"),
        ("iframe localhost /200/video", "0x blank"),
        ("iframe.none 127.0.0.1 /201/bin", "0x closed"),
        ("iframe.allow-same-origin localhost /201/bin", "0x blank"),
        (
            "iframe.allow-same-origin.allow-downloads 127.0.0.1 /202/bin",
            "0x blank",
        ),
    ]);
    let started = [
        "200/attached",
        "200/attached",
        "200/bin",
        "200/video",
        "202/bin",
    ];
    assert_eq!(downloads, started);
}

/// The page keeps what the frame showed before.
#[test]
fn a_frame_keeps_its_document_when_a_link_is_no_document() {
    let page = "<!doctype html><title>-</title><iframe src='/200/html'></iframe><script>
        const f = document.querySelector('iframe'), said = [];
        let loads = 0;
        const sleep = (ms) => new Promise((r) => setTimeout(r, ms));
        f.onload = async () => {
          if (++loads > 1) return;
          for (const p of ['/204/html', '/205/html', '/200/attached']) {
            f.contentWindow.location = p;
            await sleep(400);
            said.push(loads + ' ' + new URL(f.contentDocument.URL).pathname);
          }
          f.contentWindow.location = '/404/text';
          await sleep(400);
          said.push(loads + ' ' + f.contentDocument.contentType);
          document.title = said.join(' | ');
        };</script>";
    let server = Server::new(&[("/page", page)]);
    let mut tab = open(&server);
    let (seen, downloads) = pump(&mut tab, Duration::from_secs(20), |t| t.title.contains('|'));
    assert!(seen, "{}", tab.title);
    assert_eq!(
        tab.title,
        "1 /200/html | 1 /200/html | 1 /200/html | 2 text/plain"
    );
    assert_eq!(downloads, [(server.url("/200/attached"), None)]);
}

fn form(host: &str, target: &str) -> String {
    format!(
        "<!doctype html><title>-</title><iframe name=f></iframe>
         <form method=post target=f action='http://{host}:PORT{target}'><input name=a value=1></form>
         <script>onload = () => setTimeout(() => {{
           let loads = 0;
           document.querySelector('iframe').onload = (e) => {{
             const d = e.target.contentDocument;
             document.title = ++loads + ' loads ' + (d ? d.body.textContent.trim() + ' ' +
               (d.images[0] ? d.images[0].naturalWidth : '') : 'closed');
           }};
           document.forms[0].submit();
         }}, 50);</script>"
    )
}

#[test]
fn answers_to_forms_are_shown_whatever_they_are() {
    for (host, target, title) in [
        ("127.0.0.1", "/500/html", "1 loads hello"),
        ("127.0.0.1", "/422/json", "1 loads {\"a\":1}"),
        ("127.0.0.1", "/200/png", "1 loads 3"),
        ("localhost", "/500/html", "1 loads closed"),
        ("localhost", "/200/png", "1 loads closed"),
    ] {
        let server = Server::new(&[("/page", &form(host, target))]);
        let mut tab = open(&server);
        let (seen, _) = pump(&mut tab, Duration::from_secs(20), |t| {
            t.title.contains("loads")
        });
        assert!(seen, "{host}{target}: {}", tab.title);
        assert!(
            tab.title.starts_with(title),
            "{host}{target}: {}",
            tab.title
        );
        pump(&mut tab, Duration::from_millis(300), |_| false);
        // (Once, images included.)
        assert_eq!(server.lines(target), ["POST a=1"], "{host}{target}");
    }
}

/// The file is the answer to the form, from a frame and from the tab.
#[test]
fn an_attachment_that_answers_a_form_is_not_asked_for_again() {
    let own = form("127.0.0.1", "/200/attached").replace(" target=f", "");
    for page in [
        form("127.0.0.1", "/200/attached"),
        form("localhost", "/200/attached"),
        own,
    ] {
        let server = Server::new(&[("/page", &page)]);
        let mut tab = open(&server);
        let mut downloads = Vec::new();
        for _ in 0..200 {
            downloads.extend(pump(&mut tab, Duration::from_millis(50), |_| false).1);
            if !downloads.is_empty() {
                break;
            }
        }
        assert_eq!(downloads.len(), 1, "{page}");
        let body = downloads[0].1.as_ref().expect("the answer");
        assert_eq!(body.bytes.as_deref(), Ok(HELLO.as_bytes()));
        assert_eq!(
            body.disposition.as_deref(),
            Some("attachment; filename=\"a.html\"")
        );
        pump(&mut tab, Duration::from_millis(200), |_| false);
        assert_eq!(server.lines("/200/attached"), ["POST a=1"]);
        assert!(tab.url.ends_with("/page"), "{}", tab.url);
        assert_eq!(tab.title, "-");
    }
}

/// The page is complete with frames that got none.
#[test]
fn the_page_loads_with_frames_that_get_no_document() {
    let page = "<!doctype html><title>-</title>
        <iframe src='/204/html'></iframe><iframe src='http://localhost:PORT/204/html'></iframe>
        <iframe src='/200/bin'></iframe><iframe src='http://localhost:PORT/200/bin'></iframe>
        <iframe src='/200/deny'></iframe><object data='/404/html'>no</object>
        <iframe src='/404/png' onload='ok(this.contentDocument.images[0].naturalWidth)'></iframe>
        <script>const loaded = new Promise((r) => { onload = r; });
        function ok(w) { loaded.then(() => { document.title = 'loaded ' + w; }); }</script>";
    let server = Server::new(&[("/page", page)]);
    let mut tab = open(&server);
    let (seen, _) = pump(&mut tab, Duration::from_secs(20), |t| {
        t.title.starts_with("loaded")
    });
    assert!(seen, "{}", tab.title);
    assert_eq!(tab.title, "loaded 3");
}

/// Tabs go by the same rules.
#[test]
fn a_tab_keeps_its_page_too() {
    let page = "<!doctype html><title>here</title><script>
        onload = () => setTimeout(() => { location = '/204/html'; }, 50);</script>";
    let server = Server::new(&[("/page", page)]);
    let mut tab = open(&server);
    let (seen, _) = pump(&mut tab, Duration::from_secs(20), |_| {
        !server.lines("/204/html").is_empty()
    });
    assert!(seen);
    pump(&mut tab, Duration::from_millis(300), |_| false);
    assert_eq!(tab.title, "here");
    assert!(!tab.loading);
}
