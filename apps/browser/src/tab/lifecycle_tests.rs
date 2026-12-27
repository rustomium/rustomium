//! Session history and page lifecycle end to end: a tab with a renderer on
//! a thread and pages from a small local HTTP server. The tab is driven as
//! the window drives it (`drive`).

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use rustomium_net::{NetClient, NetConfig};
use rustomium_renderer::{ClickModifiers, MouseButton, RendererOptions, Viewport};

use super::{NavAction, Tab, TabUpdate};

/// Requests seen by the server: `path` or `path body` (POST).
type Log = Arc<Mutex<Vec<String>>>;

/// A single-page application with three views.
const SPA: &str = r#"<!doctype html><script>
const notes = [], goBack = location.search === '?back';
const show = () => { document.title = notes.join('|') + ' ' + location.pathname + ' ' + history.length; };
addEventListener('popstate', (e) => { notes.push('pop ' + JSON.stringify(e.state)); show(); });
addEventListener('load', () => setTimeout(() => {
  history.replaceState({ v: 0 }, '');
  history.pushState({ v: 1 }, '', '/spa/1');
  history.pushState({ v: 2 }, '', '/spa/2');
  notes.push('ready');
  show();
  if (goBack) history.back();
}));
</script>"#;

/// Goes to a fragment of itself.
const FRAGMENT: &str = r#"<!doctype html><p>top</p><script>
const notes = [];
addEventListener('hashchange', () => { notes.push('hash ' + location.hash); document.title = notes.join('|'); });
addEventListener('load', () => setTimeout(() => { location.hash = 'x'; }));
</script>"#;

/// Goes to `/two` the first time.
const ONE: &str = r#"<!doctype html><script>
document.title = 'one ' + history.length + ' ' + JSON.stringify(history.state);
addEventListener('load', () => setTimeout(() => {
  if (history.state) return;
  history.replaceState({ k: 1 }, '');
  location.href = '/two';
}));
</script>"#;

/// Goes back by script.
const TWO: &str = r#"<!doctype html><script>
document.title = 'two ' + history.length;
addEventListener('load', () => setTimeout(() => history.back(), 50));
</script>"#;

/// Tells the server what happened to it when it goes.
const LEAVE: &str = r#"<!doctype html><title>leave</title><script>
const notes = [];
const note = (e) => notes.push(e.type + (e.type === 'visibilitychange' ? ':' + document.visibilityState : ''));
for (const t of ['beforeunload', 'pagehide', 'unload']) addEventListener(t, note);
document.addEventListener('visibilitychange', note);
addEventListener('unload', () => navigator.sendBeacon('/beacon', notes.join()));
</script>"#;

/// Asks to stay.
const DIRTY: &str = r#"<!doctype html><title>dirty</title>
<style>html,body{height:100%;margin:0}</style>
<script>
onbeforeunload = () => 'unsaved';
addEventListener('click', () => { document.title = 'clicked'; });
</script>"#;

/// Its frame's `beforeunload` handler navigates too, which does nothing.
const FRAMES: &str = r#"<!doctype html><title>frames</title><iframe id=f src=/plain></iframe><script>
let asked = 0;
onload = () => {
  onload = null;
  f.onload = () => { document.title = asked + ' ' + f.contentWindow.location.pathname; };
  f.contentWindow.onbeforeunload = () => {
    asked++;
    f.contentWindow.location.href = '/three';
    f.src = '/leave';
  };
  f.contentWindow.location.href = '/two?';
};
</script>"#;

/// Can be kept for Back and Forward, unless its query asks for something
/// that prevents it. Shows its events and what the timer did meanwhile.
const KEEP: &str = r#"<!doctype html><title>keep</title><body style="height:3000px"><script>
const notes = [], what = location.search.slice(1);
let ticks = 0, before = 0;
setInterval(() => ticks++, 10);
addEventListener('pagehide', (e) => { notes.push('hide:' + e.persisted); before = ticks; });
document.addEventListener('visibilitychange', () => notes.push(document.visibilityState));
addEventListener('pageshow', (e) => {
  if (!e.persisted) return;
  notes.push('show', 'ran ' + (ticks - before), history.length);
  document.title = notes.join();
});
if (what === 'unload') addEventListener('unload', () => {});
if (what === 'channel') self.c = new BroadcastChannel('c');
if (what === 'worker') self.w = new Worker(URL.createObjectURL(new Blob([''])));
if (what === 'audio') self.a = new AudioContext();
</script>"#;

/// Text in a web font, an image, a canvas and a field typed into.
const KEEP_LOOK: &str = r#"<!doctype html><style>
@font-face { font-family: Web; src: url(/font) }
p, input { font: 20px Web }
@keyframes k { to { opacity: 0.5 } }
b { animation: k 1ms forwards }
</style><p>Some text <b>in</b> a web font</p><input id=i><canvas id=c width=20 height=20></canvas>
<img src="data:image/svg+xml,<svg xmlns='http://www.w3.org/2000/svg' width='30' height='30'><circle r='15' fill='red'/></svg>">
<script>
i.value = 'typed';
c.getContext('2d').fillRect(2, 2, 9, 9);
addEventListener('load', () => document.fonts.ready.then(() => { document.title = 'look ' + document.fonts.size; }));
</script>"#;

/// Another page with a web font of the same name.
const KEEP_FONT: &str = r#"<!doctype html><title>font</title><style>
@font-face { font-family: Web; src: url(/font); font-weight: 900 }
p { font: 30px Web }
</style><p>Other text</p>"#;

/// The same for an application with two views.
const KEEP_APP: &str = r#"<!doctype html><script>
const notes = [];
const show = () => { document.title = notes.join('|') + ' ' + location.search + ' ' + history.length; };
addEventListener('popstate', (e) => { notes.push('pop ' + e.state); show(); });
addEventListener('pageshow', (e) => { if (e.persisted) { notes.push('back ' + history.state); show(); } });
addEventListener('load', () => setTimeout(() => {
  history.replaceState(1, '');
  history.pushState(2, '', '?2');
  notes.push('ready');
  show();
}));
</script>"#;

fn page(path: &str) -> Option<&'static str> {
    Some(match path.split('?').next().unwrap_or(path) {
        "/spa" => SPA,
        "/fragment" => FRAGMENT,
        "/one" => ONE,
        "/two" => TWO,
        "/leave" => LEAVE,
        "/dirty" => DIRTY,
        "/frames" => FRAMES,
        "/keep" => KEEP,
        "/keep/app" => KEEP_APP,
        "/keep/look" => KEEP_LOOK,
        "/keep/font" => KEEP_FONT,
        "/keep/plain" => "<!doctype html><title>kept plain</title><p>plain",
        "/plain" => "<!doctype html><title>plain</title>",
        _ => return None,
    })
}

fn answer(mut stream: TcpStream, log: &Log) {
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
    if reader.read_exact(&mut body).is_err() {
        return;
    }
    let mut entry = path.clone();
    if !body.is_empty() {
        entry.push(' ');
        entry.push_str(&String::from_utf8_lossy(&body));
    }
    log.lock().unwrap().push(entry);
    if path == "/font" {
        let font = rustomium_text::BUNDLED_FONT;
        let _ = write!(
            stream,
            "HTTP/1.1 200 OK\r\nContent-Type: font/ttf\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            font.len()
        );
        let _ = stream.write_all(font);
        return;
    }
    let (status, html) = page(&path).map_or(("404 Not Found", ""), |p| ("200 OK", p));
    let cache = if path.starts_with("/keep") && !path.ends_with("?no-store") {
        "no-cache"
    } else {
        "no-store"
    };
    let _ = write!(
        stream,
        "HTTP/1.1 {status}\r\nContent-Type: text/html\r\nCache-Control: {cache}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{html}",
        html.len()
    );
}

fn server() -> (String, Log) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let base = format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port());
    let log: Log = Arc::default();
    let seen = log.clone();
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let log = seen.clone();
            std::thread::spawn(move || answer(stream, &log));
        }
    });
    (base, log)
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

/// Does what the window does with the tab's updates until `done` holds, at
/// most 20 seconds; returns the last title.
fn drive(tab: &mut Tab, mut done: impl FnMut(&str, &Tab) -> bool) -> String {
    let deadline = Instant::now() + Duration::from_secs(20);
    while Instant::now() < deadline {
        for update in tab.poll() {
            match update {
                TabUpdate::Navigate(url, replace, request) => {
                    let action = if replace {
                        NavAction::Replace
                    } else {
                        NavAction::Push
                    };
                    tab.navigate_as(&url, action, 0.0, request);
                }
                TabUpdate::HistoryGo(delta) => tab.go(delta, 0.0),
                _ => {}
            }
        }
        if done(&tab.title, tab) {
            return tab.title.clone();
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    panic!("timed out: title {:?}, url {}", tab.title, tab.url);
}

fn requests(log: &Log, path: &str) -> usize {
    let log = log.lock().unwrap();
    log.iter()
        .filter(|l| l.split(['?', ' ']).next() == Some(path))
        .count()
}

/// Back and Forward between the views of a single-page application fire
/// `popstate` with the view's state; nothing is loaded.
#[test]
fn back_and_forward_within_a_document_do_not_load() {
    let (base, log) = server();
    let mut tab = tab();
    tab.navigate(&format!("{base}/spa"), NavAction::Push, 0.0);
    drive(&mut tab, |t, _| t == "ready /spa/2 3");
    tab.back(0.0);
    drive(&mut tab, |t, _| t == r#"ready|pop {"v":1} /spa/1 3"#);
    assert_eq!(tab.url, format!("{base}/spa/1"));
    tab.back(0.0);
    drive(&mut tab, |t, _| {
        t == r#"ready|pop {"v":1}|pop {"v":0} /spa 3"#
    });
    assert!(!tab.history.can_go_back() && tab.history.can_go_forward());
    tab.go(2, 0.0);
    drive(&mut tab, |t, _| t.ends_with(r#"|pop {"v":2} /spa/2 3"#));
    assert!(!tab.history.can_go_forward());
    assert_eq!(requests(&log, "/spa"), 1);
    assert_eq!(requests(&log, "/spa/1"), 0);
}

/// `history.back()` between views moves the tab's position too.
#[test]
fn a_page_going_back_by_itself_moves_the_tab() {
    let (base, _log) = server();
    let mut tab = tab();
    tab.navigate(&format!("{base}/spa?back"), NavAction::Push, 0.0);
    drive(&mut tab, |t, _| t.contains(r#"pop {"v":1}"#));
    drive(&mut tab, |_, tab| tab.url.ends_with("/spa/1"));
    assert_eq!(tab.history.index(), Some(1));
    assert!(tab.history.can_go_forward());
    // Back from here is the first view, not the one just left.
    tab.back(0.0);
    drive(&mut tab, |t, _| t.contains(r#"pop {"v":0}"#));
}

/// Back from a fragment is a move within the document.
#[test]
fn back_from_a_fragment_does_not_load() {
    let (base, log) = server();
    let mut tab = tab();
    tab.navigate(&format!("{base}/fragment"), NavAction::Push, 0.0);
    drive(&mut tab, |t, _| t == "hash #x");
    tab.back(0.0);
    drive(&mut tab, |t, _| t == "hash #x|hash");
    assert_eq!(requests(&log, "/fragment"), 1);
}

/// A new document continues the tab's history: `history.length`,
/// `history.back()` to another document, and that entry's state there.
#[test]
fn the_history_goes_on_across_documents() {
    let (base, log) = server();
    let mut tab = tab();
    tab.navigate(&format!("{base}/one"), NavAction::Push, 0.0);
    drive(&mut tab, |t, _| t == "two 2");
    drive(&mut tab, |t, _| t == r#"one 2 {"k":1}"#);
    assert_eq!(requests(&log, "/one"), 2);
    assert_eq!(tab.history.index(), Some(0));
    assert!(tab.history.can_go_forward());
}

/// What the page's events are when it goes, as it tells the server.
const GOING: &str = "/beacon beforeunload,pagehide,visibilitychange:hidden,unload";

fn wait_for_request(log: &Log, request: &str) {
    let deadline = Instant::now() + Duration::from_secs(20);
    while !log.lock().unwrap().iter().any(|l| l == request) {
        assert!(Instant::now() < deadline, "no {request}: {log:?}");
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// A page left for another of its site gets `beforeunload`, `pagehide`,
/// `visibilitychange` and `unload`, and what it sends then arrives.
#[test]
fn a_page_is_unloaded_by_a_navigation() {
    let (base, log) = server();
    let mut tab = tab();
    tab.navigate(&format!("{base}/leave"), NavAction::Push, 0.0);
    drive(&mut tab, |t, tab| t == "leave" && !tab.loading);
    tab.navigate(&format!("{base}/plain"), NavAction::Push, 0.0);
    drive(&mut tab, |t, _| t == "plain");
    wait_for_request(&log, GOING);
}

/// So does one left for another site, whose renderer exits.
#[test]
fn a_page_is_unloaded_by_a_cross_site_navigation() {
    let (base, log) = server();
    let mut tab = tab();
    tab.navigate(&format!("{base}/leave"), NavAction::Push, 0.0);
    drive(&mut tab, |t, tab| t == "leave" && !tab.loading);
    let other = base.replace("127.0.0.1", "localhost");
    tab.navigate(&format!("{other}/plain"), NavAction::Push, 0.0);
    drive(&mut tab, |t, _| t == "plain");
    wait_for_request(&log, GOING);
}

/// And one whose tab is closed.
#[test]
fn a_page_is_unloaded_when_its_tab_closes() {
    let (base, log) = server();
    let mut tab = tab();
    tab.navigate(&format!("{base}/leave"), NavAction::Push, 0.0);
    drive(&mut tab, |t, tab| t == "leave" && !tab.loading);
    tab.close();
    wait_for_request(&log, GOING);
}

/// A page nobody touched cannot hold the user back.
#[test]
fn an_untouched_page_does_not_ask() {
    let (base, _log) = server();
    let mut tab = tab();
    tab.navigate(&format!("{base}/dirty"), NavAction::Push, 0.0);
    drive(&mut tab, |t, tab| t == "dirty" && !tab.loading);
    assert!(!tab.asks_before_closing());
    tab.navigate(&format!("{base}/plain"), NavAction::Push, 0.0);
    drive(&mut tab, |t, _| t == "plain");
}

/// One the user interacted with asks before a navigation and before its
/// tab closes; the user decides.
#[test]
fn a_touched_page_asks_before_it_is_left() {
    let (base, _log) = server();
    let mut tab = tab();
    tab.navigate(&format!("{base}/dirty"), NavAction::Push, 0.0);
    drive(&mut tab, |t, tab| {
        t == "dirty" && !tab.loading && tab.frames_presented > 0
    });
    for down in [true, false] {
        tab.mouse_button(
            down,
            50.0,
            50.0,
            MouseButton::Primary,
            ClickModifiers::default(),
        );
    }
    tab.click(50.0, 50.0, MouseButton::Primary, ClickModifiers::default());
    drive(&mut tab, |t, tab| {
        t == "clicked" && tab.asks_before_closing()
    });
    let asked = |tab: &mut Tab| {
        let deadline = Instant::now() + Duration::from_secs(10);
        while Instant::now() < deadline {
            for u in tab.poll() {
                if let TabUpdate::ConfirmLeaving { closing } = u {
                    return closing;
                }
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        panic!("the page did not ask");
    };
    tab.ask_to_close();
    assert!(asked(&mut tab));
    assert!(
        !tab.user_answered(false)
            .iter()
            .any(|u| matches!(u, TabUpdate::Closable))
    );
    tab.navigate(&format!("{base}/plain"), NavAction::Push, 0.0);
    assert!(!asked(&mut tab));
    tab.user_answered(false);
    assert_eq!(tab.title, "clicked");
    assert!(tab.url.ends_with("/dirty"));
    tab.navigate(&format!("{base}/plain"), NavAction::Push, 0.0);
    assert!(!asked(&mut tab));
    tab.user_answered(true);
    drive(&mut tab, |t, _| t == "plain");
    assert!(!tab.asks_before_closing());
}

/// A frame that navigates gets `beforeunload` once, whatever its handler
/// does.
#[test]
fn a_navigating_frame_is_asked_once() {
    let (base, _log) = server();
    let mut tab = tab();
    tab.navigate(&format!("{base}/frames"), NavAction::Push, 0.0);
    let title = drive(&mut tab, |t, _| t.starts_with("1 "));
    assert_ne!(title, "1 /three");
}

/// Loads `url` in the tab and waits until it is there and at rest.
fn load(tab: &mut Tab, url: &str, title: &str) {
    tab.navigate(url, NavAction::Push, 0.0);
    drive(tab, |t, tab| t == title && !tab.loading);
}

/// Back to a page shows it as it was left, without a request: its timers
/// stood still, and it hears of it. So does Forward.
#[test]
fn back_shows_the_kept_page() {
    let (base, log) = server();
    let mut tab = tab();
    load(&mut tab, &format!("{base}/keep"), "keep");
    load(&mut tab, &format!("{base}/keep/plain"), "kept plain");
    std::thread::sleep(Duration::from_millis(300));
    tab.back(0.0);
    let title = drive(&mut tab, |t, tab| t.contains("show") && !tab.loading);
    assert_eq!(title, "hide:true,hidden,visible,show,ran 0,2");
    assert_eq!(tab.url, format!("{base}/keep"));
    assert!(!tab.history.can_go_back() && tab.history.can_go_forward());
    tab.forward(0.0);
    drive(&mut tab, |t, tab| t == "kept plain" && !tab.loading);
    tab.back(0.0);
    drive(&mut tab, |t, _| t.matches("show").count() == 2);
    assert_eq!(requests(&log, "/keep"), 1);
    assert_eq!(requests(&log, "/keep/plain"), 1);
}

/// A kept page is shown at the scroll offset it was left at.
#[test]
fn a_kept_page_comes_back_scrolled() {
    let (base, _log) = server();
    let mut tab = tab();
    load(&mut tab, &format!("{base}/keep"), "keep");
    tab.navigate(&format!("{base}/keep/plain"), NavAction::Push, 700.0);
    drive(&mut tab, |t, tab| t == "kept plain" && !tab.loading);
    tab.back(0.0);
    let deadline = Instant::now() + Duration::from_secs(20);
    let mut scrolls = Vec::new();
    while scrolls.is_empty() || tab.loading {
        assert!(Instant::now() < deadline, "not scrolled");
        for u in tab.poll() {
            if let TabUpdate::ScrollTo(_, y) = u {
                scrolls.push(y);
            }
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(scrolls, [700.0]);
}

/// A kept page looks as it did, though the page after it had fonts of its
/// own; and that one does too.
#[test]
fn a_kept_page_looks_the_same() {
    let (base, log) = server();
    let mut tab = tab();
    let look = |tab: &mut Tab, title: &str| {
        // (Until nothing more is painted.)
        let mut last = (0, Instant::now());
        drive(tab, |t, tab| {
            if tab.frames_presented != last.0 {
                last = (tab.frames_presented, Instant::now());
            }
            t == title && !tab.loading && last.1.elapsed() > Duration::from_millis(400)
        });
        let frame = tab.main_frame.clone().expect("a frame");
        assert!(!frame.list.items().is_empty());
        format!("{:?}", frame.list)
    };
    tab.navigate(&format!("{base}/keep/look"), NavAction::Push, 0.0);
    let first = look(&mut tab, "look 1");
    tab.navigate(&format!("{base}/keep/font"), NavAction::Push, 0.0);
    let second = look(&mut tab, "font");
    for _ in 0..2 {
        tab.back(0.0);
        assert!(look(&mut tab, "look 1") == first, "the first page changed");
        tab.forward(0.0);
        assert!(look(&mut tab, "font") == second, "the second page changed");
    }
    assert_eq!(requests(&log, "/keep/look"), 1);
    assert_eq!(requests(&log, "/font"), 2);
}

/// The views of a kept application are still its own.
#[test]
fn a_kept_application_keeps_its_views() {
    let (base, log) = server();
    let mut tab = tab();
    load(&mut tab, &format!("{base}/keep/app"), "ready ?2 2");
    load(&mut tab, &format!("{base}/keep/plain"), "kept plain");
    tab.back(0.0);
    drive(&mut tab, |t, tab| t == "ready|back 2 ?2 3" && !tab.loading);
    tab.back(0.0);
    drive(&mut tab, |t, _| t == "ready|back 2|pop 1 3");
    assert!(!tab.history.can_go_back());
    tab.go(2, 0.0);
    drive(&mut tab, |t, tab| t == "kept plain" && !tab.loading);
    // The entry it is at now.
    tab.go(-2, 0.0);
    drive(&mut tab, |t, _| t == "ready|back 2|pop 1|back 1 3");
    assert_eq!(requests(&log, "/keep/app"), 1);
}

/// Pages that hold something, may not be stored or were left by a reload
/// are loaded again.
#[test]
fn some_pages_are_not_kept() {
    for what in ["unload", "channel", "worker", "audio", "no-store"] {
        let (base, log) = server();
        let mut tab = tab();
        load(&mut tab, &format!("{base}/keep?{what}"), "keep");
        load(&mut tab, &format!("{base}/keep/plain"), "kept plain");
        tab.back(0.0);
        drive(&mut tab, |t, tab| t == "keep" && !tab.loading);
        assert_eq!(requests(&log, "/keep"), 2, "{what}");
    }
}

/// Clearing browsing data takes the kept pages with it.
#[test]
fn kept_pages_are_forgotten() {
    let (base, log) = server();
    let mut tab = tab();
    load(&mut tab, &format!("{base}/keep"), "keep");
    load(&mut tab, &format!("{base}/keep/plain"), "kept plain");
    // (The count itself is every tab's.)
    tab.cleared = tab.cleared.wrapping_sub(1);
    tab.back(0.0);
    drive(&mut tab, |t, tab| t == "keep" && !tab.loading);
    assert_eq!(requests(&log, "/keep"), 2);
}

/// Back to a page of another site shows it as it was left too, in the
/// renderer it was in; and so on for each site.
#[test]
fn back_to_another_site_shows_the_kept_page() {
    let (base, log) = server();
    let other = base.replace("127.0.0.1", "localhost");
    let mut tab = tab();
    load(&mut tab, &format!("{base}/keep"), "keep");
    let first = tab.renderer().expect("a renderer").id();
    load(&mut tab, &format!("{other}/keep/plain"), "kept plain");
    let second = tab.renderer().expect("a renderer").id();
    assert_ne!(first, second);
    assert_eq!(tab.parked_renderers().count(), 1);
    std::thread::sleep(Duration::from_millis(300));
    for shows in 1..=3 {
        tab.back(0.0);
        let title = drive(&mut tab, |t, tab| {
            t.matches("show").count() == shows && !tab.loading
        });
        assert!(
            title.ends_with("hide:true,hidden,visible,show,ran 0,2"),
            "{title}"
        );
        assert_eq!(tab.renderer().expect("a renderer").id(), first);
        assert_eq!(tab.url, format!("{base}/keep"));
        assert!(!tab.history.can_go_back() && tab.history.can_go_forward());
        tab.forward(0.0);
        drive(&mut tab, |t, tab| t == "kept plain" && !tab.loading);
        assert_eq!(tab.renderer().expect("a renderer").id(), second);
        assert_eq!(tab.parked_renderers().count(), 1);
    }
    assert_eq!(requests(&log, "/keep"), 1);
    assert_eq!(requests(&log, "/keep/plain"), 1);
    // A new page of the first site uses its renderer; the way back from
    // there leads through both.
    load(&mut tab, &format!("{base}/keep/look"), "look 1");
    assert_eq!(tab.renderer().expect("a renderer").id(), first);
    tab.back(0.0);
    drive(&mut tab, |t, tab| t == "kept plain" && !tab.loading);
    tab.back(0.0);
    drive(&mut tab, |t, _| t.matches("show").count() == 4);
    tab.go(2, 0.0);
    drive(&mut tab, |t, tab| t == "look 1" && !tab.loading);
    assert_eq!(requests(&log, "/keep"), 1);
    assert_eq!(requests(&log, "/keep/plain"), 1);
    assert_eq!(requests(&log, "/keep/look"), 1);
}

/// The renderer of a page that cannot be kept exits, once the page got its
/// last events; so do those of sites the history lost, and all of them
/// when browsing data is cleared.
#[test]
fn renderers_that_keep_nothing_exit() {
    let (base, log) = server();
    let other = base.replace("127.0.0.1", "localhost");
    let mut tab = tab();
    load(&mut tab, &format!("{base}/leave"), "leave");
    load(&mut tab, &format!("{other}/keep/plain"), "kept plain");
    drive(&mut tab, |_, tab| tab.parked_renderers().count() == 0);
    wait_for_request(&log, GOING);
    // The site is no longer in the history.
    tab.back(0.0);
    drive(&mut tab, |t, tab| t == "leave" && !tab.loading);
    assert_eq!(tab.parked_renderers().count(), 1);
    load(&mut tab, &format!("{base}/plain"), "plain");
    assert_eq!(tab.parked_renderers().count(), 0);
    // Cleared data.
    load(&mut tab, &format!("{base}/keep"), "keep");
    load(&mut tab, &format!("{other}/keep/plain"), "kept plain");
    assert_eq!(tab.parked_renderers().count(), 1);
    tab.cleared = tab.cleared.wrapping_sub(1);
    tab.back(0.0);
    drive(&mut tab, |t, tab| t == "keep" && !tab.loading);
    assert_eq!(requests(&log, "/keep"), 2);
}

/// A parked renderer that is gone only means that the page is loaded.
#[test]
fn a_kept_page_whose_renderer_is_gone_is_loaded() {
    let (base, log) = server();
    let other = base.replace("127.0.0.1", "localhost");
    let mut tab = tab();
    load(&mut tab, &format!("{base}/keep"), "keep");
    load(&mut tab, &format!("{other}/keep/plain"), "kept plain");
    let parked = tab.parked_renderers().next().expect("a parked renderer");
    parked.send(rustomium_renderer::ToRenderer::Shutdown);
    drive(&mut tab, |_, tab| tab.parked_renderers().count() == 0);
    assert_eq!(tab.title, "kept plain");
    tab.back(0.0);
    drive(&mut tab, |t, tab| t == "keep" && !tab.loading);
    assert_eq!(requests(&log, "/keep"), 2);
}

/// The renderers parked first give way, but never the one gone back to.
#[test]
fn few_renderers_are_parked() {
    let (base, log) = server();
    let mut tab = tab();
    let port = base.rsplit(':').next().expect("a port").to_owned();
    // Sites of their own at the same server.
    let site = |i: usize| match i {
        0 => base.clone(),
        i => format!("http://s{i}.localhost:{port}"),
    };
    for i in 0..6 {
        load(
            &mut tab,
            &format!("{}/keep/plain?{i}", site(i)),
            "kept plain",
        );
    }
    assert_eq!(tab.parked_renderers().count(), 4);
    assert_eq!(requests(&log, "/keep/plain"), 6);
    for i in (1..5).rev() {
        tab.back(0.0);
        let url = format!("{}/keep/plain?{i}", site(i));
        drive(&mut tab, |_, tab| tab.url == url && !tab.loading);
        assert_eq!(requests(&log, "/keep/plain"), 6, "site {i}");
        assert_eq!(tab.parked_renderers().count(), 4);
    }
    tab.back(0.0);
    drive(&mut tab, |_, tab| tab.url.ends_with("?0") && !tab.loading);
    assert_eq!(requests(&log, "/keep/plain"), 7);
}
