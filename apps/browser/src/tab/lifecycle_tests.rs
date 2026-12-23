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

fn page(path: &str) -> Option<&'static str> {
    Some(match path.split('?').next().unwrap_or(path) {
        "/spa" => SPA,
        "/fragment" => FRAGMENT,
        "/one" => ONE,
        "/two" => TWO,
        "/leave" => LEAVE,
        "/dirty" => DIRTY,
        "/frames" => FRAMES,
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
    let (status, html) = page(&path).map_or(("404 Not Found", ""), |p| ("200 OK", p));
    let _ = write!(
        stream,
        "HTTP/1.1 {status}\r\nContent-Type: text/html\r\nCache-Control: no-store\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{html}",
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
                TabUpdate::Navigate(url, replace) => {
                    let action = if replace {
                        NavAction::Replace
                    } else {
                        NavAction::Push
                    };
                    tab.navigate(&url, action, 0.0);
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
