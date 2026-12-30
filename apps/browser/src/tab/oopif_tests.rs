//! Out-of-process iframes end to end (docs/design-oopif.md): a tab on one
//! site (`127.0.0.1`) embedding a frame of another (`localhost`), both
//! served by a small local HTTP server; renderers run on threads.

use std::io::{BufRead, BufReader, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use rustomium_gfx::{DisplayItem, DisplayList};
use rustomium_net::{NetClient, NetConfig, SiteLock};
use rustomium_renderer::protocol::CrossMessage;
use rustomium_renderer::{ClickModifiers, FromRenderer, MouseButton, RendererOptions, Viewport};

use super::{NavAction, Tab, TabUpdate};

/// Requests seen by the server: (host header, path, origin header).
type Log = Arc<Mutex<Vec<(String, String, String)>>>;

const TOP: &str = r#"<!doctype html><title>top</title>
<style>body{margin:0} iframe{display:block;border:0;width:200px;height:100px;margin:50px 0 0 30px}</style>
<p id=out>-</p>
<iframe id=f name=kid src="http://localhost:PORT/child.html"></iframe>
<script>
  const f = document.getElementById('f');
  const notes = [];
  const note = (s) => { notes.push(s); document.title = notes.join(' | '); };
  // The embedder cannot reach into the cross-site frame.
  let reach;
  try { reach = f.contentWindow.document ? 'readable' : 'none'; } catch (e) { reach = e.name; }
  note('doc ' + reach + ' ' + (f.contentDocument === null));
  window.addEventListener('message', (e) => {
    note('msg ' + e.data + ' from ' + e.origin + ' ' + (e.source === f.contentWindow));
    if (e.data === 'ready') {
      const ch = new MessageChannel();
      ch.port1.onmessage = (m) => note('port ' + m.data);
      f.contentWindow.postMessage('ping', 'http://localhost:PORT', [ch.port2]);
    }
    if (e.data === 'clicked') document.body.removeChild(f);
  });
  f.addEventListener('load', () => note('load'));
</script>"#;

const CHILD: &str = r#"<!doctype html><title>child</title>
<style>html,body{margin:0;height:100%;background:rgb(255,0,0)}</style>
<script>
  const info = [window.parent !== window, window.top === window.parent, window.name,
    window.frameElement === null, parent.frames.kid === window];
  fetch('/data').then((r) => r.text()).then((t) => {
    parent.postMessage('ready', '*');
    window.addEventListener('message', (e) => {
      const p = e.ports[0];
      p.postMessage(e.data + ' ' + e.origin + ' ' + t + ' ' + info.join(','));
    });
  }, (e) => parent.postMessage('fetch failed ' + e, '*'));
  document.addEventListener('click', () => parent.postMessage('clicked', '*'));
</script>"#;

/// A page and its cross-site frame that count what happens to them.
const KEEP_TOP: &str = r#"<!doctype html><title>-</title>
<iframe id=f src="http://localhost:PORT/kid.html"></iframe>
<script>
  let loads = 0, shows = 0, kid = '';
  const tell = () => { document.title = `loads ${loads} shows ${shows} kid ${kid}`; };
  document.getElementById('f').addEventListener('load', () => { loads++; tell(); });
  addEventListener('message', (e) => { kid = e.data; tell(); });
  addEventListener('pageshow', () => {
    shows++; tell();
    setTimeout(() => document.getElementById('f').contentWindow.postMessage('count', '*'), 30);
  });
</script>"#;

const KEEP_KID: &str = r#"<!doctype html>
<script>
  let asked = 0; const events = [];
  if (location.search) globalThis.held = new BroadcastChannel('x');
  addEventListener('pagehide', (e) => events.push('hide:' + e.persisted));
  addEventListener('pageshow', (e) => { if (e.persisted) events.push('show'); });
  addEventListener('message', () => { asked++; parent.postMessage([asked, ...events].join(','), '*'); });
</script>"#;

fn respond(stream: &mut TcpStream, ct: &str, body: &str) {
    let out = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: {ct}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    let _ = stream.write_all(out.as_bytes());
}

fn serve(listener: TcpListener, port: u16, log: Log) {
    for stream in listener.incoming() {
        let Ok(mut stream) = stream else { continue };
        let log = log.clone();
        std::thread::spawn(move || {
            let mut reader = BufReader::new(stream.try_clone().expect("clone"));
            let mut line = String::new();
            if reader.read_line(&mut line).is_err() {
                return;
            }
            let path = line.split_whitespace().nth(1).unwrap_or("").to_owned();
            let (mut host, mut origin) = (String::new(), String::new());
            loop {
                let mut h = String::new();
                if reader.read_line(&mut h).is_err() || h.trim().is_empty() {
                    break;
                }
                let (k, v) = h.split_once(':').unwrap_or((&h, ""));
                match k.trim().to_ascii_lowercase().as_str() {
                    "host" => host = v.trim().to_owned(),
                    "origin" => origin = v.trim().to_owned(),
                    _ => {}
                }
            }
            log.lock()
                .unwrap()
                .push((host.clone(), path.clone(), origin));
            let p = port.to_string();
            match path.as_str() {
                "/top.html" => respond(&mut stream, "text/html", &TOP.replace("PORT", &p)),
                "/child.html" => respond(&mut stream, "text/html", CHILD),
                "/keep.html" => respond(&mut stream, "text/html", &KEEP_TOP.replace("PORT", &p)),
                "/holds.html" => respond(
                    &mut stream,
                    "text/html",
                    &KEEP_TOP
                        .replace("PORT", &p)
                        .replace("kid.html", "kid.html?holds"),
                ),
                "/kid.html" | "/kid.html?holds" => respond(&mut stream, "text/html", KEEP_KID),
                "/plain.html" => respond(
                    &mut stream,
                    "text/html",
                    "<!doctype html><title>plain</title>",
                ),
                "/data" => respond(&mut stream, "text/plain", "same-origin-ok"),
                p if p.starts_with("/deep.html") => respond(&mut stream, "text/html", DEEP),
                _ => respond(&mut stream, "text/plain", ""),
            }
        });
    }
}

fn server() -> (u16, Log) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let port = listener.local_addr().unwrap().port();
    let log: Log = Arc::default();
    let l = log.clone();
    std::thread::spawn(move || serve(listener, port, l));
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

/// Polls `tab` until `done` holds for the title, at most `secs` seconds.
fn pump_until(tab: &mut Tab, secs: u64, mut done: impl FnMut(&str, &Tab) -> bool) -> String {
    let deadline = Instant::now() + Duration::from_secs(secs);
    let mut title = String::new();
    while Instant::now() < deadline {
        for u in tab.poll() {
            if let TabUpdate::Title(t) = u {
                title = t;
            }
        }
        if done(&title, tab) {
            return title;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    title
}

fn has_placeholder(list: &DisplayList) -> bool {
    !list.remote_frames().is_empty()
}

/// Whether `list` (nested lists included) fills something pure red.
fn has_red(list: &DisplayList) -> bool {
    list.items().iter().any(|i| match i {
        DisplayItem::Fill {
            brush: rustomium_gfx::Brush::Solid(c),
            ..
        } => c.r == 255 && c.g == 0 && c.b == 0 && c.a == 255,
        DisplayItem::List(l) => has_red(l),
        _ => false,
    })
}

/// A cross-site frame runs in its own renderer locked to its site: it
/// renders inside the page's picture, makes same-origin requests, talks to
/// the page with postMessage (a MessagePort included), takes input, and
/// goes away with its element. The page cannot read its document.
#[test]
fn cross_site_frame_runs_in_its_own_process() {
    let (port, log) = server();
    let mut tab = tab();
    tab.navigate(
        &format!("http://127.0.0.1:{port}/top.html"),
        NavAction::Push,
        0.0,
    );
    let title = pump_until(&mut tab, 30, |t, _| t.contains("port "));
    assert!(title.contains("doc SecurityError true"), "{title}");
    assert!(
        title.contains("msg ready from http://localhost:"),
        "the frame's message has its origin and source: {title}"
    );
    assert!(
        title.contains(" true"),
        "e.source is the frame's WindowProxy: {title}"
    );
    assert!(
        title.contains("port ping http://127.0.0.1:"),
        "the frame answers through the transferred port: {title}"
    );
    assert!(
        title.contains("same-origin-ok true,true,kid,true,true"),
        "same-origin fetch, parent/top/name/frameElement/frames[name]: {title}"
    );
    // Its same-origin request was same-origin: no `null` origin.
    let data = log
        .lock()
        .unwrap()
        .iter()
        .find(|(_, p, _)| p == "/data")
        .cloned()
        .expect("the frame fetched /data");
    assert!(data.0.starts_with("localhost:"), "{data:?}");
    assert_ne!(data.2, "null", "{data:?}");
    // One frame process, locked to the frame's site.
    assert_eq!(tab.frame_count(), 1);
    let lock = tab.frames[0]
        .renderer
        .as_ref()
        .and_then(|r| r.site_lock().cloned());
    assert_eq!(lock, Some(SiteLock::Site("http://localhost".into())));
    assert_ne!(
        tab.frames[0].renderer.as_ref().map(|r| r.id()),
        tab.renderer.as_ref().map(|r| r.id())
    );
    // Its picture is spliced into the page's at the iframe's content box.
    pump_until(&mut tab, 20, |_, t| {
        t.last_frame.as_ref().is_some_and(|f| has_red(&f.list)) && !t.placements.is_empty()
    });
    let frame = tab.last_frame.clone().expect("a frame");
    assert!(!has_placeholder(&frame.list));
    assert!(
        has_red(&frame.list),
        "the child's background is in the page's picture"
    );
    let p = tab.placements[0].1;
    assert_eq!(p.size, (200.0, 100.0));
    assert!(title.contains("load"), "the iframe fired load: {title}");
    // A click inside the frame reaches the frame (which tells the page,
    // which removes it): the frame process ends.
    let (cx, cy) = (p.visible.x0 + 50.0, p.visible.y0 + 50.0);
    tab.mouse_button(
        true,
        cx,
        cy,
        MouseButton::Primary,
        ClickModifiers::default(),
    );
    tab.mouse_button(
        false,
        cx,
        cy,
        MouseButton::Primary,
        ClickModifiers::default(),
    );
    tab.click(cx, cy, MouseButton::Primary, ClickModifiers::default());
    let title = pump_until(&mut tab, 20, |_, t| t.frame_count() == 0);
    assert!(title.contains("msg clicked"), "{title}");
    assert_eq!(tab.frame_count(), 0, "the removed frame's process ended");
    tab.close();
}

const CRASH_TOP: &str = r#"<!doctype html><title>top</title>
<style>body{margin:0} iframe{border:0;width:120px;height:80px}</style>
<iframe src="http://localhost:PORT/child.html"></iframe>"#;

/// A frame renderer that crashes leaves a sad frame; the page keeps its
/// renderer. Frame renderers that lie about the windows or origins they
/// act for are terminated.
#[test]
fn crashed_and_lying_frames_end_alone() {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let port = listener.local_addr().unwrap().port();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { continue };
            let mut reader = BufReader::new(stream.try_clone().expect("clone"));
            let mut line = String::new();
            let _ = reader.read_line(&mut line);
            loop {
                let mut h = String::new();
                if reader.read_line(&mut h).is_err() || h.trim().is_empty() {
                    break;
                }
            }
            if line.contains("/top.html") {
                respond(
                    &mut stream,
                    "text/html",
                    &CRASH_TOP.replace("PORT", &port.to_string()),
                );
            } else {
                respond(&mut stream, "text/html", CHILD);
            }
        }
    });
    let mut tab = tab();
    tab.navigate(
        &format!("http://127.0.0.1:{port}/top.html"),
        NavAction::Push,
        0.0,
    );
    pump_until(&mut tab, 30, |_, t| {
        t.frame_count() == 1 && t.last_frame.as_ref().is_some_and(|f| has_red(&f.list))
    });
    assert_eq!(tab.frame_count(), 1);
    let main = tab.renderer.as_ref().map(|r| r.id());
    let child = tab.frames[0].renderer.as_ref().unwrap().id();
    let window = tab.frames[0].node.window;

    // A window message claiming the page's origin: terminated.
    let mut out = Vec::new();
    let lie = FromRenderer::FrameMessage(CrossMessage {
        target: tab.top_window(),
        source: window,
        source_origin: format!("http://127.0.0.1:{port}"),
        target_origin: "*".into(),
        payload: Vec::new(),
        links: Vec::new(),
    });
    assert!(tab.frame_request(child, lie, &mut out).is_err());
    // Creating a frame with an id outside its range, or for a parent that
    // is not its own: terminated.
    let forged = FromRenderer::CreateRemoteFrame {
        element: Default::default(),
        frame: main.unwrap() << 32 | 77,
        parent: window,
        url: "http://example.test/".into(),
        name: String::new(),
        sandbox: None,
        allow: None,
        ancestors: Vec::new(),
        csp: None,
        submission: None,
    };
    assert!(tab.frame_request(child, forged, &mut out).is_err());
    let foreign_parent = FromRenderer::CreateRemoteFrame {
        element: Default::default(),
        frame: child << 32 | 5,
        parent: main.unwrap() << 32,
        url: "http://example.test/".into(),
        name: String::new(),
        sandbox: None,
        allow: None,
        ancestors: Vec::new(),
        csp: None,
        submission: None,
    };
    assert!(tab.frame_request(child, foreign_parent, &mut out).is_err());
    // Messages it may send pass.
    let ok = FromRenderer::FrameMessage(CrossMessage {
        target: tab.top_window(),
        source: window,
        source_origin: format!("http://localhost:{port}"),
        target_origin: "*".into(),
        payload: Vec::new(),
        links: Vec::new(),
    });
    assert!(tab.frame_request(child, ok, &mut out).is_ok());

    // The frame's renderer crashes: a sad frame, the page lives on.
    tab.frames[0].renderer.as_ref().unwrap().terminate();
    pump_until(&mut tab, 10, |_, t| {
        t.frames.first().is_some_and(|f| f.renderer.is_none())
    });
    assert!(tab.frames[0].renderer.is_none());
    assert_eq!(tab.renderer.as_ref().map(|r| r.id()), main, "no sad tab");
    let frame = tab.last_frame.clone().expect("a frame");
    assert!(!has_red(&frame.list), "the frame's picture is gone");
    assert!(
        !has_placeholder(&frame.list),
        "the sad frame is drawn instead"
    );
    tab.close();
}

/// A page whose frames nest, each of another site; every one greets the top.
const DEEP: &str = r#"<!doctype html><title>-</title><body><script>
  const n = Number(location.search.slice(1) || 0);
  if (n === 0) {
    const from = {};
    addEventListener('message', (e) => {
      const own = e.origin === `http://s${e.data}.localhost:${location.port}`;
      from[e.data] = own ? 'own' : e.origin;
      document.title = Object.keys(from).length + ' ' + (from[10] || '-') + ' ' + from[1];
    });
  } else {
    top.postMessage(n, '*');
  }
  if (n < 10) {
    const f = document.createElement('iframe');
    f.src = `http://s${n + 1}.localhost:${location.port}/deep.html?${n + 1}`;
    document.body.append(f);
  }
</script>"#;

/// Frames that stay in their embedder's process (nested too deeply here;
/// the limit of frame processes does the same) may post to windows of
/// other processes. They do so as an opaque origin: their real one would
/// be a lie of the renderer to the browser, which ended it.
#[test]
fn a_frame_in_its_embedders_process_can_post_to_other_processes() {
    let (port, _) = server();
    let mut tab = tab();
    tab.navigate(
        &format!("http://127.0.0.1:{port}/deep.html"),
        NavAction::Push,
        0.0,
    );
    let title = pump_until(&mut tab, 40, |t, _| t.starts_with("10 "));
    assert_eq!(title, "10 null own");
    assert!(tab.renderer.is_some(), "the page lives");
    assert!(
        tab.frames.iter().all(|f| f.renderer.is_some()),
        "no frame's renderer was ended"
    );
    tab.close();
}

const SAME_SITE_TOP: &str = r#"<!doctype html><title>top</title>
<iframe id=f src="/inner.html"></iframe>
<script>
  f.onload = () => { document.title = 'inner ' + f.contentDocument.body.textContent; };
</script>"#;

/// Same-site frames stay in the page's renderer (direct access works).
#[test]
fn same_site_frames_stay_in_process() {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let port = listener.local_addr().unwrap().port();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { continue };
            let mut reader = BufReader::new(stream.try_clone().expect("clone"));
            let mut line = String::new();
            let _ = reader.read_line(&mut line);
            loop {
                let mut h = String::new();
                if reader.read_line(&mut h).is_err() || h.trim().is_empty() {
                    break;
                }
            }
            if line.contains("/top.html") {
                respond(&mut stream, "text/html", SAME_SITE_TOP);
            } else {
                respond(&mut stream, "text/html", "<p>same-site</p>");
            }
        }
    });
    let mut tab = tab();
    tab.navigate(
        &format!("http://127.0.0.1:{port}/top.html"),
        NavAction::Push,
        0.0,
    );
    let title = pump_until(&mut tab, 30, |t, _| t.starts_with("inner"));
    assert_eq!(title, "inner same-site");
    assert_eq!(tab.frame_count(), 0);
    tab.close();
}

const PORT_TOP: &str = r#"<!doctype html><title>top</title>
<iframe src="http://localhost:PORT/pchild.html"></iframe>
<script>
  addEventListener('message', (e) => {
    if (e.ports.length) e.ports[0].postMessage('reply to ' + e.data);
    else document.title = 'final ' + e.data;
  });
</script>"#;

const PORT_CHILD: &str = r#"<!doctype html><script>
  const ch = new MessageChannel();
  ch.port1.onmessage = (m) => parent.postMessage(m.data, '*');
  parent.postMessage('hello', 'http://127.0.0.1:PORT', [ch.port2]);
</script>"#;

/// A frame hands the page a port; the page answers on it (reCAPTCHA's
/// anchor does this).
#[test]
fn frames_can_hand_ports_to_the_page() {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let port = listener.local_addr().unwrap().port();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { continue };
            let mut reader = BufReader::new(stream.try_clone().expect("clone"));
            let mut line = String::new();
            let _ = reader.read_line(&mut line);
            loop {
                let mut h = String::new();
                if reader.read_line(&mut h).is_err() || h.trim().is_empty() {
                    break;
                }
            }
            let p = port.to_string();
            if line.contains("/top.html") {
                respond(&mut stream, "text/html", &PORT_TOP.replace("PORT", &p));
            } else {
                respond(&mut stream, "text/html", &PORT_CHILD.replace("PORT", &p));
            }
        }
    });
    let mut tab = tab();
    tab.navigate(
        &format!("http://127.0.0.1:{port}/top.html"),
        NavAction::Push,
        0.0,
    );
    let title = pump_until(&mut tab, 30, |t, _| t.starts_with("final"));
    assert_eq!(title, "final reply to hello");
    tab.close();
}

const CHIPS_TOP: &str = r#"<!doctype html><title>top</title>
<iframe src="http://localhost:PORT/chips.html"></iframe>
<script>addEventListener('message', (e) => { document.title = 'frame: ' + e.data; });</script>"#;

const CHIPS_FRAME: &str = r#"<!doctype html><script>
  document.cookie = 'js=1; Secure; SameSite=None; Partitioned';
  document.cookie = 'jsplain=1; Secure; SameSite=None';
  (window.cookieStore ? cookieStore.set({ name: 'cs', value: '1', sameSite: 'none', partitioned: true }) : Promise.resolve())
    .then(() => fetch('/echo')).then((r) => r.text())
    .then(async (sent) => parent.postMessage('sent [' + sent + '] script [' + document.cookie + '] access '
      + [await document.hasStorageAccess(), await document.requestStorageAccess().catch((e) => e.name),
        (await navigator.permissions.query({ name: 'storage-access' })).state], '*'));
</script>"#;

const CHIPS_TOP_LEVEL: &str = r#"<!doctype html><script>
  fetch('/echo').then((r) => r.text()).then((sent) => { document.title = 'top-level [' + sent + '] [' + document.cookie + ']'; });
</script>"#;

/// CHIPS: a third-party frame stores and gets `Partitioned` cookies (HTTP,
/// `document.cookie`, `cookieStore`) in the partition of the top-level
/// site; its ordinary cookies stay blocked, and the frame's site loaded
/// as a top-level page sees none of the partitioned ones. The Storage Access
/// API says so.
#[test]
fn third_party_frames_get_partitioned_cookies_only() {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let port = listener.local_addr().unwrap().port();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { continue };
            let mut reader = BufReader::new(stream.try_clone().expect("clone"));
            let mut line = String::new();
            let _ = reader.read_line(&mut line);
            let mut cookie = String::new();
            loop {
                let mut h = String::new();
                if reader.read_line(&mut h).is_err() || h.trim().is_empty() {
                    break;
                }
                if let Some(v) = h
                    .strip_prefix("Cookie:")
                    .or_else(|| h.strip_prefix("cookie:"))
                {
                    cookie = v.trim().to_owned();
                }
            }
            let p = port.to_string();
            let (body, extra) = if line.contains("/top.html") {
                (CHIPS_TOP.replace("PORT", &p), "")
            } else if line.contains("/chips.html") {
                (
                    CHIPS_FRAME.to_owned(),
                    "Set-Cookie: http=1; Secure; SameSite=None; Partitioned\r\nSet-Cookie: plain=1; Secure; SameSite=None\r\n",
                )
            } else if line.contains("/toplevel.html") {
                (CHIPS_TOP_LEVEL.to_owned(), "")
            } else {
                (cookie, "")
            };
            let out = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\n{extra}Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = stream.write_all(out.as_bytes());
        }
    });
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
    let mut page = Tab::new(1, net.clone(), None, options, viewport);
    page.navigate(
        &format!("http://127.0.0.1:{port}/top.html"),
        NavAction::Push,
        0.0,
    );
    let title = pump_until(&mut page, 30, |t, _| t.starts_with("frame:"));
    let sent = title
        .split("sent [")
        .nth(1)
        .and_then(|s| s.split(']').next())
        .unwrap_or_default()
        .to_owned();
    for name in ["http=1", "js=1", "cs=1"] {
        assert!(
            sent.contains(name),
            "{name} is sent in the partition: {title}"
        );
    }
    assert!(
        !sent.contains("plain") && !sent.contains("jsplain"),
        "{title}"
    );
    let script = title.split("script [").nth(1).unwrap_or_default();
    assert!(
        script.contains("http=1") && script.contains("js=1"),
        "{title}"
    );
    assert!(!script.contains("plain"), "{title}");
    page.close();
    // The frame's site as a top-level page: another partition (none).
    let mut top = Tab::new(2, net, None, options, viewport);
    top.navigate(
        &format!("http://localhost:{port}/toplevel.html"),
        NavAction::Push,
        0.0,
    );
    let title = pump_until(&mut top, 30, |t, _| t.starts_with("top-level"));
    assert_eq!(title, "top-level [] []");
    top.close();
}

const BUST_TOP: &str = r#"<!doctype html><title>top</title>
<style>body{margin:0} iframe{display:block;border:0;width:200px;height:100px}</style>
<iframe src="http://localhost:PORT/bust.html"></iframe>
<script>addEventListener('message', (e) => { document.title = e.data; });</script>"#;

const BUST_FRAME: &str = r#"<!doctype html><style>html,body{margin:0;height:100%}</style><script>
  const bust = () => { top.location = 'http://127.0.0.1:PORT/busted.html'; };
  bust();
  setTimeout(() => parent.postMessage('tried', '*'), 50);
  document.addEventListener('click', bust);
</script>"#;

/// A cross-site frame may not navigate the top window before the user
/// interacted with it (Chrome's frame-busting rule, D-26/Q4); after a
/// click in it, it may.
#[test]
fn frames_navigate_top_only_after_user_activation() {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let port = listener.local_addr().unwrap().port();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { continue };
            let mut reader = BufReader::new(stream.try_clone().expect("clone"));
            let mut line = String::new();
            let _ = reader.read_line(&mut line);
            loop {
                let mut h = String::new();
                if reader.read_line(&mut h).is_err() || h.trim().is_empty() {
                    break;
                }
            }
            let p = port.to_string();
            let body = if line.contains("/top.html") {
                BUST_TOP.replace("PORT", &p)
            } else if line.contains("/bust.html") {
                BUST_FRAME.replace("PORT", &p)
            } else {
                "<!doctype html><title>busted</title>".to_owned()
            };
            respond(&mut stream, "text/html", &body);
        }
    });
    let mut tab = tab();
    let top = format!("http://127.0.0.1:{port}/top.html");
    tab.navigate(&top, NavAction::Push, 0.0);
    let mut navigated = None;
    let deadline = Instant::now() + Duration::from_secs(30);
    let mut tried = false;
    while Instant::now() < deadline && !tried {
        for u in tab.poll() {
            match u {
                TabUpdate::Title(t) if t == "tried" => tried = true,
                TabUpdate::Navigate(url, ..) => navigated = Some(url),
                _ => {}
            }
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(tried, "the frame ran");
    // Give a late navigation request time to arrive.
    pump_until(&mut tab, 1, |_, _| false);
    assert_eq!(navigated, None, "blocked without user activation");
    // The browser enforces it too (a renderer that skips its own check).
    let child = tab.frames[0].renderer.as_ref().unwrap().id();
    let mut out = Vec::new();
    let forged = FromRenderer::NavigateWindow {
        target: tab.top_window(),
        url: format!("http://127.0.0.1:{port}/busted.html"),
        replace: false,
        submission: None,
    };
    assert!(tab.frame_request(child, forged, &mut out).is_ok());
    assert!(!out.iter().any(|u| matches!(u, TabUpdate::Navigate(..))));
    // A click in the frame activates it: now it may.
    pump_until(&mut tab, 20, |_, t| !t.placements.is_empty());
    let p = tab.placements[0].1;
    let (x, y) = (p.visible.x0 + 20.0, p.visible.y0 + 20.0);
    tab.mouse_button(true, x, y, MouseButton::Primary, ClickModifiers::default());
    tab.mouse_button(false, x, y, MouseButton::Primary, ClickModifiers::default());
    tab.click(x, y, MouseButton::Primary, ClickModifiers::default());
    let deadline = Instant::now() + Duration::from_secs(20);
    while Instant::now() < deadline && navigated.is_none() {
        for u in tab.poll() {
            if let TabUpdate::Navigate(url, ..) = u {
                navigated = Some(url);
            }
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(
        navigated,
        Some(format!("http://127.0.0.1:{port}/busted.html"))
    );
    tab.close();
}

const IO_TOP: &str = r#"<!doctype html><title>top</title>
<style>body{margin:0} .spacer{height:1000px} iframe{display:block;border:0;width:200px;height:100px}</style>
<div class=spacer></div><iframe src="http://localhost:PORT/io.html"></iframe><div class=spacer></div>
<script>const seen = []; addEventListener('message', (e) => { seen.push(e.data); document.title = seen.join(' '); });</script>"#;

const IO_FRAME: &str = r#"<!doctype html><style>html,body{margin:0;height:100%}</style><div id=t style="height:50px"></div><script>
  new IntersectionObserver((entries) => {
    for (const e of entries) parent.postMessage((e.isIntersecting ? 'in' : 'out') + ':' + (e.rootBounds === null), '*');
  }).observe(document.getElementById('t'));
</script>"#;

/// IntersectionObserver in an out-of-process frame uses the tab's
/// viewport as its implicit root: a frame below the fold is not
/// intersecting until the page scrolls it into view (and its root bounds
/// are null: the top-level document is cross-origin).
#[test]
fn intersection_observers_in_frames_see_the_tab_viewport() {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let port = listener.local_addr().unwrap().port();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { continue };
            let mut reader = BufReader::new(stream.try_clone().expect("clone"));
            let mut line = String::new();
            let _ = reader.read_line(&mut line);
            loop {
                let mut h = String::new();
                if reader.read_line(&mut h).is_err() || h.trim().is_empty() {
                    break;
                }
            }
            let body = if line.contains("/top.html") {
                IO_TOP.replace("PORT", &port.to_string())
            } else {
                IO_FRAME.to_owned()
            };
            respond(&mut stream, "text/html", &body);
        }
    });
    let mut tab = tab();
    tab.navigate(
        &format!("http://127.0.0.1:{port}/top.html"),
        NavAction::Push,
        0.0,
    );
    // The first observation once the browser said what shows: nothing.
    let title = pump_until(&mut tab, 30, |t, _| t.contains("out"));
    assert!(
        title.starts_with("out:true") || title.contains("out:true"),
        "{title}"
    );
    assert!(!title.contains("in:"), "below the fold: {title}");
    // The page scrolls the frame into view (the 300 px viewport at 900).
    tab.scrolled(0.0, 900.0);
    let title = pump_until(&mut tab, 20, |t, _| t.contains("in:"));
    assert!(title.ends_with("in:true"), "{title}");
    tab.close();
}

const SCREEN_TOP: &str = r#"<!doctype html><title>top</title>
<style>body{margin:0} iframe{border:0;width:200px;height:100px}</style>
<iframe src="http://localhost:PORT/screen.html"></iframe>
<script>
  const own = [screen.width, screen.availHeight, outerWidth, outerHeight, screenX, screenY, innerWidth, Notification.permission].join(',');
  addEventListener('message', (e) => { document.title = 'top ' + own + ' frame ' + e.data; });
</script>"#;

const SCREEN_FRAME: &str = r#"<!doctype html><script>
  const tell = () => parent.postMessage([screen.width, screen.availHeight, outerWidth, outerHeight, screenX, screenY, innerWidth, Notification.permission].join(','), '*');
  tell();
  addEventListener('resize', tell);
</script>"#;

/// `screen`, `outerWidth`/`outerHeight` and `screenX`/`screenY` are the
/// tab's screen and window in every frame, out-of-process ones included
/// (only `innerWidth` is the frame's own). Notifications are blocked in
/// cross-origin frames, as in Chrome, also out of process.
#[test]
fn frames_see_the_tabs_screen_and_window() {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let port = listener.local_addr().unwrap().port();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { continue };
            let mut reader = BufReader::new(stream.try_clone().expect("clone"));
            let mut line = String::new();
            let _ = reader.read_line(&mut line);
            loop {
                let mut h = String::new();
                if reader.read_line(&mut h).is_err() || h.trim().is_empty() {
                    break;
                }
            }
            let body = if line.contains("/top.html") {
                SCREEN_TOP.replace("PORT", &port.to_string())
            } else {
                SCREEN_FRAME.to_owned()
            };
            respond(&mut stream, "text/html", &body);
        }
    });
    let mut tab = tab();
    tab.set_screen(Some(rustomium_renderer::ScreenInfo {
        x: 0.0,
        y: 0.0,
        width: 1920.0,
        height: 1080.0,
        avail_x: 0.0,
        avail_y: 0.0,
        avail_width: 1920.0,
        avail_height: 1040.0,
        color_depth: 24,
        window_x: 100.0,
        window_y: 50.0,
        window_width: 1024.0,
        window_height: 768.0,
        max_touch_points: 0,
    }));
    tab.navigate(
        &format!("http://127.0.0.1:{port}/top.html"),
        NavAction::Push,
        0.0,
    );
    // (The frame may run before the page's first layout has sized it: it
    // tells again when it is resized.)
    let title = pump_until(&mut tab, 30, |t, _| t.contains(",200,"));
    assert_eq!(
        title,
        "top 1920,1040,1024,768,100,50,400,default frame 1920,1040,1024,768,100,50,200,denied"
    );
    assert_eq!(tab.frame_count(), 1, "the frame ran in its own process");
    tab.close();
}

/// Content Security Policy across processes: the page's `frame-src` holds
/// for a frame's redirects and its own later navigations; the frame's
/// `frame-ancestors` sees the page; `form-action` holds for the redirects
/// of a submission that may end in another process.
#[test]
fn policies_reach_the_frames_process() {
    const TOP: &str = r#"<!doctype html><title>top</title>
<iframe src="http://localhost:PORT/ok/says.html"></iframe>
<iframe src="http://localhost:PORT/ok/leaves.html"></iframe>
<iframe src="http://localhost:PORT/ok/redirects"></iframe>
<iframe src="http://localhost:PORT/ok/nobody.html"></iframe>
<iframe src="http://localhost:PORT/ok/page-only.html"></iframe>
<form id=f action="/submit" method=post><input name=a value=b></form>
<script>
  const notes = [];
  onmessage = (e) => { notes.push(e.data); document.title = notes.sort().join(' '); };
  setTimeout(() => { document.title = 'end ' + document.title; f.submit(); }, 4000);
</script>"#;
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let port = listener.local_addr().unwrap().port();
    let log: Log = Arc::default();
    let seen = log.clone();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { continue };
            let mut reader = BufReader::new(stream.try_clone().expect("clone"));
            let mut line = String::new();
            let _ = reader.read_line(&mut line);
            loop {
                let mut h = String::new();
                if reader.read_line(&mut h).is_err() || h.trim().is_empty() {
                    break;
                }
            }
            let path = line.split_whitespace().nth(1).unwrap_or("").to_owned();
            seen.lock()
                .unwrap()
                .push((String::new(), path.clone(), String::new()));
            let says = "<script>parent.postMessage(location.pathname, '*')</script>";
            let cdn = format!("http://localhost:{port}");
            let (head, body) = match path.as_str() {
                "/top.html" => (
                    format!("Content-Security-Policy: frame-src {cdn}/ok/; form-action 'self'\r\n"),
                    TOP.replace("PORT", &port.to_string()),
                ),
                "/ok/leaves.html" => (
                    String::new(),
                    format!("{says}<script>location = '/elsewhere.html'</script>"),
                ),
                // (A redirect is matched without its path: another host.)
                "/ok/redirects" => (
                    format!("Location: http://127.0.0.2:{port}/redirected.html\r\n"),
                    String::new(),
                ),
                "/submit" => (format!("Location: {cdn}/stolen\r\n"), String::new()),
                "/ok/nobody.html" => (
                    "Content-Security-Policy: frame-ancestors 'self'\r\n".into(),
                    says.into(),
                ),
                "/ok/page-only.html" => (
                    format!(
                        "X-Frame-Options: DENY\r\nContent-Security-Policy: frame-ancestors http://127.0.0.1:{port}\r\n"
                    ),
                    says.into(),
                ),
                _ => (String::new(), says.into()),
            };
            let status = if head.starts_with("Location") {
                "302 Found"
            } else {
                "200 OK"
            };
            let _ = write!(
                stream,
                "HTTP/1.1 {status}\r\nContent-Type: text/html\r\nContent-Length: {}\r\n{head}Connection: close\r\n\r\n{body}",
                body.len()
            );
        }
    });
    let mut tab = tab();
    tab.navigate(
        &format!("http://127.0.0.1:{port}/top.html"),
        NavAction::Push,
        0.0,
    );
    // (The window carries out the navigations a tab asks for.)
    let deadline = Instant::now() + Duration::from_secs(12);
    let mut title = String::new();
    while Instant::now() < deadline {
        for u in tab.poll() {
            match u {
                TabUpdate::Title(t) if t.starts_with("end") => title = t,
                TabUpdate::Navigate(url, _, request) => {
                    tab.navigate_as(&url, NavAction::Push, 0.0, request);
                }
                _ => {}
            }
        }
        let submitted = log.lock().unwrap().iter().any(|l| l.1 == "/submit");
        if submitted && !tab.loading {
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(
        title,
        "end /ok/leaves.html /ok/page-only.html /ok/says.html"
    );
    let paths: Vec<String> = log.lock().unwrap().iter().map(|l| l.1.clone()).collect();
    assert!(paths.iter().any(|p| p == "/submit"), "{paths:?}");
    for never in ["/elsewhere.html", "/redirected.html", "/stolen"] {
        assert!(!paths.iter().any(|p| p == never), "{never} in {paths:?}");
    }
    tab.close();
}

fn hits(log: &Log, path: &str) -> usize {
    log.lock().unwrap().iter().filter(|l| l.1 == path).count()
}

/// Goes to `url` and waits until `title` shows and it is loaded.
fn open_page(tab: &mut Tab, url: &str, title: &str) {
    tab.navigate(url, NavAction::Push, 0.0);
    let got = pump_until(tab, 20, |_, tab| tab.title == title && !tab.loading);
    assert_eq!(tab.title, title, "{got}");
}

/// A kept page's frames in other processes come back as they were, whether
/// the tab went to a page of the same site or of another one.
#[test]
fn frames_of_a_kept_page_come_back() {
    let (port, log) = server();
    for next in ["127.0.0.1", "s1.localhost"] {
        let before = hits(&log, "/kid.html");
        let mut tab = tab();
        let page = format!("http://127.0.0.1:{port}/keep.html");
        open_page(&mut tab, &page, "loads 1 shows 1 kid 1");
        let frame = tab.frame_renderers().next().expect("a frame").0.id();
        for back in 1..=2 {
            let plain = format!("http://{next}:{port}/plain.html");
            if back == 1 {
                open_page(&mut tab, &plain, "plain");
            } else {
                tab.forward(0.0);
                pump_until(&mut tab, 20, |_, tab| tab.title == "plain" && !tab.loading);
            }
            assert_eq!(tab.frame_count(), 0);
            pump_until(&mut tab, 1, |_, _| false);
            assert_eq!(tab.kept_frame_renderers().count(), 1, "{next}");
            tab.back(0.0);
            let events = ",hide:true,show".repeat(back);
            // (The frame did not load again.)
            let title = format!("loads 1 shows {} kid {}{events}", back + 1, back + 1);
            pump_until(&mut tab, 20, |_, tab| tab.title == title && !tab.loading);
            assert_eq!(tab.title, title, "{next}");
            assert_eq!(tab.frame_renderers().next().expect("a frame").0.id(), frame);
            assert_eq!(tab.kept_frame_renderers().count(), 0);
        }
        assert_eq!(hits(&log, "/kid.html"), before + 1);
    }
}

/// A page is not kept if a frame of it cannot be; going back before that is
/// known shows the page with its frame loaded again.
#[test]
fn a_frame_that_cannot_be_kept_stops_its_page() {
    let (port, log) = server();
    for next in ["127.0.0.1", "s1.localhost"] {
        let before = hits(&log, "/holds.html");
        let mut tab = tab();
        let page = format!("http://127.0.0.1:{port}/holds.html");
        open_page(&mut tab, &page, "loads 1 shows 1 kid 1");
        open_page(
            &mut tab,
            &format!("http://{next}:{port}/plain.html"),
            "plain",
        );
        pump_until(&mut tab, 1, |_, _| false);
        assert_eq!(tab.kept_frame_renderers().count(), 0, "{next}");
        assert_eq!(tab.parked_renderers().count(), 0, "{next}");
        tab.back(0.0);
        pump_until(&mut tab, 20, |_, tab| {
            tab.title == "loads 1 shows 1 kid 1" && !tab.loading
        });
        assert_eq!(tab.title, "loads 1 shows 1 kid 1", "{next}");
        assert_eq!(hits(&log, "/holds.html"), before + 2);
        assert_eq!(tab.frame_count(), 1);
        // At once.
        open_page(
            &mut tab,
            &format!("http://{next}:{port}/plain.html"),
            "plain",
        );
        tab.back(0.0);
        pump_until(&mut tab, 20, |_, tab| {
            tab.title.contains("kid 1") && tab.frame_count() == 1 && !tab.loading
        });
        assert!(tab.title.contains("kid 1"), "{next}: {}", tab.title);
        assert_eq!(tab.frame_count(), 1);
    }
}

/// The frames of a kept page go with it, and give way to others.
#[test]
fn kept_frames_end_with_their_page() {
    let (port, log) = server();
    let mut tab = tab();
    let page = format!("http://127.0.0.1:{port}/keep.html");
    let plain = format!("http://127.0.0.1:{port}/plain.html");
    open_page(&mut tab, &page, "loads 1 shows 1 kid 1");
    open_page(&mut tab, &plain, "plain");
    pump_until(&mut tab, 1, |_, _| false);
    assert_eq!(tab.kept_frame_renderers().count(), 1);
    // Room is needed: the page is forgotten.
    assert!(tab.drop_oldest_frames());
    assert!(!tab.drop_oldest_frames());
    pump_until(&mut tab, 1, |_, _| false);
    tab.back(0.0);
    pump_until(&mut tab, 20, |_, tab| {
        tab.title == "loads 1 shows 1 kid 1" && !tab.loading
    });
    assert_eq!(tab.title, "loads 1 shows 1 kid 1");
    assert_eq!(hits(&log, "/keep.html"), 2);
    // Its entry leaves the history.
    open_page(&mut tab, &plain, "plain");
    pump_until(&mut tab, 1, |_, _| false);
    assert_eq!(tab.kept_frame_renderers().count(), 1);
    tab.navigate(&plain, NavAction::Replace, 0.0);
    pump_until(&mut tab, 1, |_, _| false);
    assert_eq!(tab.kept_frame_renderers().count(), 1);
    tab.send_existing(rustomium_renderer::ToRenderer::DropKept);
    pump_until(&mut tab, 1, |_, _| false);
    assert_eq!(tab.kept_frame_renderers().count(), 0);
}
