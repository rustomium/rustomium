//! What the `load` event of a page waits for in its frames, in the process
//! of the page (`127.0.0.1`) and in one of their own (`localhost`).

use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use rustomium_net::{NetClient, NetConfig};
use rustomium_renderer::protocol::ToRenderer;
use rustomium_renderer::{RendererOptions, Viewport};

use super::{NavAction, Tab, TabUpdate};

/// Reports what happened in the page until a moment after its `load`:
/// `<events of the page> | <documents of frames in the order they loaded>`,
/// those with `<` before the page did and those with `>` after it.
const HEAD: &str = r"<!doctype html><title>-</title><script>
const log = [], kids = [], got = (what) => { log.push(what); };
const $ = (id) => document.getElementById(id);
addEventListener('message', (e) => { if (e.data.kid) kids.push(e.data); });
addEventListener('pageshow', () => got('show'));
addEventListener('load', () => {
  const at = performance.timeOrigin + performance.now();
  got('LOAD:' + document.readyState);
  setTimeout(() => {
    kids.sort((a, b) => a.at - b.at);
    const seen = kids.map((k) => k.kid + (k.at <= at ? '<' : '>'));
    fetch('/report', { method: 'POST', body: [...log, '|', ...seen].join(' ') });
  }, 700);
});
</script>";

/// A frame's document, which tells the page when it loaded.
const KID: &str = r"<!doctype html><script>
addEventListener('load', () => {
  top.postMessage({ kid: 'NAME', at: performance.timeOrigin + performance.now() }, '*');
});
</script>";

struct Server {
    port: u16,
    heard: Arc<Mutex<Vec<(String, String)>>>,
}

type Pages = Arc<HashMap<String, String>>;

impl Server {
    /// Serves `pages`, and:
    /// - `/kid/<ms>/<name>`: a document, after a while, with what follows a
    ///   `?` (`(` and `)` for the angle brackets, `+` for a space) in it;
    /// - `/never`: nothing;
    /// - `/none`, `/file`, `/refused`: no document for a frame.
    ///
    /// `HOST` is where its frames are from, `HERE` where the page is.
    fn new(pages: &[(&str, &str)], host: &str) -> Server {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let port = listener.local_addr().expect("address").port();
        let place = {
            let there = format!("http://{host}:{port}");
            let here = format!("http://127.0.0.1:{port}");
            move |s: &str| s.replace("HOST", &there).replace("HERE", &here)
        };
        let pages: Pages = Arc::new(
            (pages.iter())
                .map(|(path, html)| (path.to_string(), place(html)))
                .collect(),
        );
        let heard = Arc::new(Mutex::new(Vec::new()));
        let log = heard.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let (pages, log, place) = (pages.clone(), log.clone(), place.clone());
                std::thread::spawn(move || answer(stream, &pages, &log, &place));
            }
        });
        Server { port, heard }
    }

    fn url(&self, path: &str) -> String {
        format!("http://127.0.0.1:{}{path}", self.port)
    }

    fn heard(&self, path: &str) -> Option<String> {
        let heard = self.heard.lock().unwrap();
        let mut of = heard.iter();
        of.find(|(p, _)| p == path).map(|(_, body)| body.clone())
    }
}

fn answer(
    mut stream: TcpStream,
    pages: &Pages,
    log: &Mutex<Vec<(String, String)>>,
    place: &dyn Fn(&str) -> String,
) {
    let mut reader = BufReader::new(stream.try_clone().expect("clone"));
    let mut line = String::new();
    if reader.read_line(&mut line).is_err() {
        return;
    }
    let path = line.split_whitespace().nth(1).unwrap_or("").to_owned();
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
    let body = String::from_utf8_lossy(&body).into_owned();
    log.lock().unwrap().push((path.clone(), body));
    let (mut status, mut headers) = ("200 OK", "");
    let html = if let Some(kid) = path.strip_prefix("/kid/") {
        let (kid, more) = kid.split_once('?').unwrap_or((kid, ""));
        let (ms, name) = kid.split_once('/').unwrap_or(("0", kid));
        std::thread::sleep(Duration::from_millis(ms.parse().unwrap_or(0)));
        let more = more.replace('(', "<").replace(')', ">");
        let more = more.replace('+', " ").replace("%22", "\"");
        let more = more.replace("%7B", "{").replace("%7D", "}");
        let more = more
            .replace("%60", "`")
            .replace("%28", "(")
            .replace("%29", ")");
        KID.replace("NAME", name) + &place(&more)
    } else {
        match path.as_str() {
            "/never" => {
                std::thread::sleep(Duration::from_secs(60));
                return;
            }
            "/none" => {
                status = "204 No Content";
                String::new()
            }
            "/file" => {
                headers = "Content-Disposition: attachment\r\n";
                KID.into()
            }
            "/refused" => {
                headers = "X-Frame-Options: DENY\r\n";
                KID.into()
            }
            _ => pages.get(&path).cloned().unwrap_or_default(),
        }
    };
    let _ = write!(
        stream,
        "HTTP/1.1 {status}\r\n{headers}Content-Type: text/html\r\nCache-Control: no-store\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{html}",
        html.len()
    );
}

fn open(server: &Server, path: &str) -> Tab {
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
    tab.navigate(&server.url(path), NavAction::Push, 0.0);
    tab
}

/// Does what the window does until `done` holds.
fn pump(tab: &mut Tab, within: Duration, mut done: impl FnMut(&Tab) -> bool) -> bool {
    let deadline = Instant::now() + within;
    while Instant::now() < deadline {
        drop(tab.poll());
        if done(tab) {
            return true;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    false
}

const LONG: Duration = Duration::from_secs(20);

/// Loads each of the pages (name, body, report) with frames from `host`.
fn check(host: &str, cases: &[(&str, &str, &str)]) {
    let wrong = wrong(host, cases);
    assert!(wrong.is_empty(), "{wrong:#?}");
}

fn check_both(cases: &[(&str, &str, &str)]) {
    let mut both = wrong("127.0.0.1", cases);
    both.extend(wrong("localhost", cases));
    assert!(both.is_empty(), "{both:#?}");
}

/// Loads each of the pages in a tab of its own; the wrong reports.
fn wrong(host: &str, cases: &[(&str, &str, &str)]) -> Vec<String> {
    let mut wrong = Vec::new();
    for (name, body, expected) in cases {
        let server = Server::new(&[("/page", &format!("{HEAD}{body}"))], host);
        let mut tab = open(&server, "/page");
        pump(&mut tab, LONG, |_| server.heard("/report").is_some());
        let seen = server.heard("/report").unwrap_or("no load".into());
        let expected = expected.replace("LOAD", "LOAD:complete show");
        if seen != expected {
            wrong.push(format!("{host}, {name}: {seen:?}, not {expected:?}"));
        }
        let done = pump(&mut tab, Duration::from_secs(2), |t| !t.loading);
        if !done {
            wrong.push(format!("{host}, {name}: the tab is still loading"));
        }
        tab.close();
    }
    wrong
}

/// The document of the frame, its element, then the page.
#[test]
fn load_waits_for_the_frames_there_are() {
    check_both(&[
        (
            "markup",
            "<iframe src=HOST/kid/400/a onload=\"got('f')\"></iframe>",
            "f LOAD | a<",
        ),
        (
            "script",
            "<body><script>const f = document.createElement('iframe'); f.src = 'HOST/kid/400/a';
             f.onload = () => got('f'); document.body.append(f)</script>",
            "f LOAD | a<",
        ),
        (
            "object and embed",
            "<object data=HOST/kid/300/a onload=\"got('o')\"></object>
             <embed src=HOST/kid/600/b onload=\"got('e')\">",
            "o e LOAD | a< b<",
        ),
        (
            "nested",
            "<iframe src='HOST/kid/50/a?(iframe+src=HOST/kid/400/b)(/iframe)' onload=\"got('f')\"></iframe>",
            "f LOAD | b< a<",
        ),
        (
            "nested, back at the page's site",
            "<iframe src='HOST/kid/50/a?(iframe+src=HERE/kid/400/b)(/iframe)' onload=\"got('f')\"></iframe>",
            "f LOAD | b< a<",
        ),
        (
            "in a srcdoc",
            "<iframe srcdoc='<iframe src=HOST/kid/400/a></iframe>' onload=\"got('f')\"></iframe>",
            "f LOAD | a<",
        ),
    ]);
}

#[test]
fn load_waits_for_frames_without_a_request() {
    check(
        "127.0.0.1",
        &[
            (
                "about:blank",
                "<iframe onload=\"got('f')\"></iframe><script>got('s')</script>",
                "f s LOAD |",
            ),
            (
                "srcdoc",
                "<iframe srcdoc='<p>x' onload=\"got('f')\"></iframe>",
                "f LOAD |",
            ),
            (
                "data:",
                "<iframe src='data:text/html,<p>x' onload=\"got('f')\"></iframe>",
                "f LOAD |",
            ),
            (
                "javascript:",
                "<iframe src=\"javascript:'x'\" onload=\"got('f')\"></iframe>",
                "f LOAD |",
            ),
        ],
    );
}

/// Frames that go elsewhere, or away, while the page loads.
#[test]
fn load_waits_for_where_frames_end_up() {
    check_both(&[
        (
            "removed",
            "<iframe id=f src=HOST/never onload=\"got('f')\"></iframe>
             <script>setTimeout(() => $('f').remove(), 200)</script>",
            "LOAD |",
        ),
        (
            "with the frame it is in",
            "<iframe id=f srcdoc='<iframe src=HOST/never></iframe>' onload=\"got('f')\"></iframe>
             <script>setTimeout(() => $('f').remove(), 200)</script>",
            "LOAD |",
        ),
        (
            "sent elsewhere",
            "<iframe id=f src=HOST/never onload=\"got('f')\"></iframe>
             <script>setTimeout(() => { $('f').src = 'HOST/kid/300/b' }, 200)</script>",
            "f LOAD | b<",
        ),
        (
            "given a srcdoc",
            "<iframe id=f src=HOST/kid/500/a onload=\"got('f')\"></iframe>
             <script>setTimeout(() => { $('f').srcdoc = '<p>x' }, 200)</script>",
            "f LOAD |",
        ),
        (
            "by its load handler",
            "<iframe src=HOST/kid/50/a onload=\"got('f'); if (!this.n) { this.n = 1; this.src = 'HOST/kid/400/b' }\"></iframe>",
            "f f LOAD | a< b<",
        ),
        (
            "by its document's load handler",
            "<iframe src='HOST/kid/50/a?(script)onload=e=){location=\"/kid/400/b\"}(/script)'></iframe>",
            "LOAD | a< b<",
        ),
        (
            "to no document, after its first",
            "<iframe id=f src=HOST/kid/0/a></iframe><iframe src=HOST/kid/600/b></iframe>
             <script>setTimeout(() => { $('f').src = 'HOST/none' }, 300)</script>",
            "LOAD | a< b<",
        ),
    ]);
}

/// There is no document, but an end.
#[test]
fn load_does_not_wait_for_documents_that_do_not_come() {
    check_both(&[
        (
            "204",
            "<iframe src=HOST/none onload=\"got('f')\"></iframe>",
            "LOAD |",
        ),
        (
            "download",
            "<iframe src=HOST/file onload=\"got('f')\"></iframe>",
            "LOAD |",
        ),
        (
            "refused",
            "<iframe src=HOST/refused onload=\"got('f')\"></iframe>",
            "f LOAD |",
        ),
        (
            "object",
            "<object data=HOST/none onload=\"got('f')\" onerror=\"got('error')\"></object>",
            "error LOAD |",
        ),
        (
            "stop()",
            "<iframe src=HOST/never onload=\"got('f')\"></iframe><script>setTimeout(stop, 200)</script>",
            "LOAD |",
        ),
    ]);
    check(
        "127.0.0.1",
        &[(
            "no server",
            "<iframe src=http://127.0.0.1:1/ onload=\"got('f')\"></iframe>
             <iframe src=http://localhost:1/ onload=\"got('f')\"></iframe>",
            "f f LOAD |",
        )],
    );
}

#[test]
fn load_does_not_wait_for_lazy_and_later_frames() {
    check_both(&[
        (
            "lazy",
            "<iframe loading=lazy src=HOST/kid/300/a onload=\"got('f')\"></iframe>",
            "LOAD f | a>",
        ),
        (
            "in a lazy one",
            "<iframe loading=lazy srcdoc='<iframe src=HOST/kid/300/a></iframe>' onload=\"got('f')\"></iframe>",
            "LOAD f | a>",
        ),
        (
            "inserted by load",
            "<body><script>addEventListener('load', () => { const f = document.createElement('iframe');
             f.src = 'HOST/kid/50/a'; f.onload = () => got('f'); document.body.append(f) })</script>",
            "LOAD f | a>",
        ),
        (
            "navigated after load",
            "<iframe id=f src=HOST/kid/0/a onload=\"got('f')\"></iframe>
             <script>addEventListener('load', () => { $('f').src = 'HOST/kid/50/b' })</script>",
            "f LOAD f | a< b>",
        ),
    ]);
}

/// Documents that scripts write.
#[test]
fn load_waits_until_opened_frames_are_closed() {
    check_both(&[
        (
            "closed",
            "<iframe id=f></iframe><script>{ const d = $('f').contentDocument; d.open(); d.write('<p>x');
             setTimeout(() => { got('closing'); d.close() }, 300) }</script>",
            "closing LOAD |",
        ),
        (
            "with a frame in it",
            "<iframe id=f></iframe><script>{ const d = $('f').contentDocument; d.open();
             d.write('<iframe src=HOST/kid/400/a></iframe>'); d.close();
             $('f').contentWindow.onload = () => got('written') }</script>",
            "written LOAD | a<",
        ),
    ]);
}

/// The page is painted meanwhile, and the tab says that it loads.
#[test]
fn a_page_is_shown_while_its_frames_load() {
    for host in ["127.0.0.1", "localhost"] {
        let page = format!("{HEAD}<p>text</p><iframe src=HOST/never></iframe>");
        let server = Server::new(&[("/page", &page), ("/other", "<p>other")], host);
        let mut tab = open(&server, "/page");
        assert!(pump(&mut tab, LONG, |t| t.frames_presented > 0), "{host}");
        pump(&mut tab, Duration::from_millis(1200), |_| false);
        assert!(tab.loading, "{host}: a frame is missing");
        assert_eq!(server.heard("/report"), None, "{host}");
        // The Stop button ends that.
        tab.stop();
        assert!(pump(&mut tab, LONG, |t| !t.loading), "{host}");
        let reported = |_: &Tab| server.heard("/report").is_some();
        assert!(pump(&mut tab, LONG, reported), "{host}: no load");
        // So does another page.
        tab.navigate(&server.url("/page"), NavAction::Push, 0.0);
        pump(&mut tab, Duration::from_millis(600), |_| false);
        assert!(tab.loading, "{host}");
        tab.navigate(&server.url("/other"), NavAction::Push, 0.0);
        assert!(pump(&mut tab, LONG, |t| !t.loading), "{host}: other page");
        assert!(tab.url.ends_with("/other"));
        tab.close();
    }
}

/// A frame's process that ends takes nobody's `load` with it, nor does one
/// that never starts.
#[test]
fn load_does_not_wait_for_lost_processes() {
    let page = format!("{HEAD}<iframe src=HOST/never onload=\"got('f')\"></iframe>");
    let server = Server::new(&[("/page", &page)], "localhost");
    let mut tab = open(&server, "/page");
    let asked = |_: &Tab| server.heard("/never").is_some();
    assert!(pump(&mut tab, LONG, asked));
    tab.frames[0].renderer.as_ref().unwrap().terminate();
    let reported = |_: &Tab| server.heard("/report").is_some();
    assert!(pump(&mut tab, LONG, reported), "no load after a crash");
    assert_eq!(server.heard("/report").unwrap(), "LOAD:complete show |");
    tab.close();

    let page = format!("{HEAD}<iframe src=HOST/kid/600/a onload=\"got('f')\"></iframe>");
    let server = Server::new(&[("/page", &page)], "localhost");
    let mut tab = open(&server, "/page");
    assert!(pump(&mut tab, LONG, |t| !t.frames.is_empty()));
    // (As if there were too many processes.)
    let frame = tab.frames[0].node.window;
    tab.retire_all_frames();
    tab.send(ToRenderer::RemoteFrameRefused {
        frame,
        submission: None,
    });
    let reported = |_: &Tab| server.heard("/report").is_some();
    assert!(pump(&mut tab, LONG, reported), "no load without a process");
    assert_eq!(
        server.heard("/report").unwrap(),
        "f LOAD:complete show | a<"
    );
    tab.close();
}

/// A link to a download, or to nothing, leaves the page as it is: it goes
/// on loading.
#[test]
fn load_comes_after_a_navigation_without_a_document() {
    for host in ["127.0.0.1", "localhost"] {
        let page = format!("{HEAD}<iframe src=HOST/kid/900/a></iframe>");
        let server = Server::new(&[("/page", &page)], host);
        let mut tab = open(&server, "/page");
        let asked = |_: &Tab| server.heard("/kid/900/a").is_some();
        assert!(pump(&mut tab, LONG, asked), "{host}");
        tab.navigate(&server.url("/none"), NavAction::Push, 0.0);
        let reported = |_: &Tab| server.heard("/report").is_some();
        assert!(pump(&mut tab, LONG, reported), "{host}: no load");
        assert!(!tab.loading, "{host}");
        tab.close();
    }
}

/// A frame whose scripts write into it as it loads, and close nothing, is
/// waited for no longer than others.
#[test]
fn frames_that_write_themselves_end() {
    check_both(&[(
        "document.write()",
        "<iframe src='HOST/kid/50/a?(script)document.write`text`(/script)' onload=\"got('f')\"></iframe>",
        "f LOAD | a<",
    )]);
}

/// A page that is loaded again scrolls back as soon as only its frames are
/// missing.
#[test]
fn scrolling_back_does_not_wait_for_frames() {
    let page = format!("{HEAD}<p style='height:3000px'>text</p><iframe src=HOST/never></iframe>");
    let server = Server::new(&[("/page", &page)], "localhost");
    let mut tab = open(&server, "/page");
    assert!(pump(&mut tab, LONG, |t| t.frames_presented > 0));
    tab.navigate(&server.url("/page"), NavAction::Reload, 700.0);
    let deadline = Instant::now() + LONG;
    let mut to = Vec::new();
    while !to.contains(&700.0) && Instant::now() < deadline {
        to.extend(tab.poll().into_iter().filter_map(|u| match u {
            TabUpdate::ScrollTo(_, y) => Some(y),
            _ => None,
        }));
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(to.contains(&700.0), "{to:?}");
    assert!(tab.loading);
    tab.close();
}

/// Frames that never come to rest, or are not seen, load all the same.
#[test]
fn load_waits_for_frames_however_they_are_shown() {
    check_both(&[
        (
            "animated",
            "<iframe src='HOST/kid/200/a?(style)@keyframes+k{to{margin-left:90px}}p{animation:k+1s+infinite}(/style)(p)x' onload=\"got('f')\"></iframe>",
            "f LOAD | a<",
        ),
        (
            "drawn by scripts",
            "<iframe src='HOST/kid/200/a?(p+id=p)x(/p)(script)let+n=0;const+t=e=){p.textContent=n-=1;requestAnimationFrame%28t%29};t%28%29(/script)' onload=\"got('f')\"></iframe>",
            "f LOAD | a<",
        ),
        (
            "not displayed",
            "<iframe style='display:none' src=HOST/kid/200/a onload=\"got('f')\"></iframe>",
            "f LOAD | a<",
        ),
        (
            "invisible",
            "<iframe style='visibility:hidden' src=HOST/kid/200/a onload=\"got('f')\"></iframe>",
            "f LOAD | a<",
        ),
        (
            "without a size",
            "<iframe width=0 height=0 style='border:0' src=HOST/kid/200/a onload=\"got('f')\"></iframe>",
            "f LOAD | a<",
        ),
        (
            "far below",
            "<p style='height:20000px'><iframe src=HOST/kid/200/a onload=\"got('f')\"></iframe>",
            "f LOAD | a<",
        ),
    ]);
}

/// So do those of a tab in the background.
#[test]
fn load_comes_in_hidden_tabs() {
    for host in ["127.0.0.1", "localhost"] {
        let page = format!("{HEAD}<iframe src=HOST/kid/400/a onload=\"got('f')\"></iframe>");
        let server = Server::new(&[("/page", &page)], host);
        let mut tab = open(&server, "/page");
        tab.set_hidden(true);
        let reported = |_: &Tab| server.heard("/report").is_some();
        assert!(pump(&mut tab, LONG, reported), "{host}: no load");
        let report = server.heard("/report").unwrap();
        assert_eq!(report, "f LOAD:complete show | a<", "{host}");
        assert!(pump(&mut tab, LONG, |t| !t.loading), "{host}");
        tab.close();
    }
}
