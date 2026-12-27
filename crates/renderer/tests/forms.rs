//! End-to-end tests of form controls in the renderer: a rendered gallery of
//! every control (light and dark, compared with golden PNGs), typing,
//! check boxes, drop-down selection, range sliders and submission — with
//! and without JavaScript — interactive validation, and a POST submission
//! to a local HTTP server.
//!
//! Re-bless the goldens with:
//!
//! ```sh
//! RUSTOMIUM_BLESS=1 cargo test -p rustomium-renderer --test forms
//! ```

use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use rustomium_gfx::{CpuRenderer, DisplayList, RgbaImage};
use rustomium_ipc::{ThreadLauncher, Transport};
use rustomium_net::{NetClient, NetConfig};
use rustomium_renderer::{
    ClickModifiers, Frame, FromRenderer, LoadOutcome, MouseButton, NavigationId, RendererHandle,
    RendererOptions, ToRenderer, Viewport, load_blocking, spawn_renderer,
};

const CHANNEL_TOLERANCE: u8 = 24;
const MAX_DIFFERING_FRACTION: f64 = 0.002;

const VIEWPORT: Viewport = Viewport {
    width: 800.0,
    height: 600.0,
    scale: 1.0,
    dark: false,
};

fn pages() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/pages")
}

fn file_url(path: &Path) -> String {
    let s = path.to_string_lossy().replace('\\', "/");
    if s.starts_with('/') {
        format!("file://{s}")
    } else {
        format!("file:///{s}")
    }
}

fn page_url(name: &str) -> String {
    file_url(&pages().join(name))
}

fn renderer(javascript: bool) -> RendererHandle {
    let net = NetClient::launch_in_process(NetConfig::default()).expect("net");
    let launcher = ThreadLauncher {
        transport: Transport::InProcessSerialized,
    };
    spawn_renderer(
        &launcher,
        net,
        RendererOptions {
            system_fonts: false,
            javascript,
            logging: false,
        },
        None,
    )
    .expect("renderer")
}

fn load(r: &RendererHandle, url: &str, viewport: Viewport) -> LoadOutcome {
    let out = load_blocking(r, NavigationId(1), url, viewport, Duration::from_secs(60));
    assert!(out.complete, "{url} did not finish loading");
    out
}

fn raster(frame: &Frame, viewport: Viewport) -> RgbaImage {
    let mut list = DisplayList::new();
    list.push_list(Arc::clone(&frame.list));
    let w = (viewport.width * viewport.scale) as u32;
    let h = (viewport.height * viewport.scale) as u32;
    CpuRenderer::deterministic().render(&list, w, h, viewport.scale, frame.background)
}

fn check(name: &str, actual: &RgbaImage) {
    let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/golden");
    let path = dir.join(format!("{name}.png"));
    if std::env::var_os("RUSTOMIUM_BLESS").is_some() {
        std::fs::create_dir_all(&dir).expect("golden dir");
        actual.save_png(&path).expect("write golden");
        return;
    }
    let expected = RgbaImage::load_png(&path).unwrap_or_else(|e| {
        panic!(
            "missing golden {}: {e}; run with RUSTOMIUM_BLESS=1",
            path.display()
        )
    });
    let diff = actual.compare(&expected, CHANNEL_TOLERANCE);
    if !diff.is_some_and(|d| d.differing_fraction() <= MAX_DIFFERING_FRACTION) {
        let failures =
            PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../target/golden-failures");
        std::fs::create_dir_all(&failures).expect("failure dir");
        let out = failures.join(format!("renderer-{name}.png"));
        actual.save_png(&out).expect("write actual");
        panic!(
            "{name}: differs from golden ({diff:?}); actual at {}",
            out.display()
        );
    }
}

/// Collects messages until `stop` returns true or `timeout` passes;
/// returns them and the newest frame.
fn wait_for(
    r: &RendererHandle,
    timeout: Duration,
    mut stop: impl FnMut(&FromRenderer) -> bool,
) -> (Vec<FromRenderer>, Option<Arc<Frame>>) {
    let deadline = Instant::now() + timeout;
    let mut msgs = Vec::new();
    let mut frame = None;
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            break;
        }
        let Ok(Some(m)) = r.recv_timeout(left) else {
            break;
        };
        if matches!(m, FromRenderer::FrameReady { .. })
            && let Some(f) = r.frames().take()
        {
            frame = Some(f);
        }
        let done = stop(&m);
        msgs.push(m);
        if done {
            break;
        }
    }
    (msgs, frame)
}

fn wait_title(r: &RendererHandle, prefix: &str) -> String {
    let (msgs, _) = wait_for(
        r,
        Duration::from_secs(10),
        |m| matches!(m, FromRenderer::Title(t) if t.starts_with(prefix)),
    );
    msgs.iter()
        .rev()
        .find_map(|m| match m {
            FromRenderer::Title(t) if t.starts_with(prefix) => Some(t.clone()),
            _ => None,
        })
        .unwrap_or_else(|| panic!("no title starting with {prefix:?} in {msgs:?}"))
}

fn key(r: &RendererHandle, key: &str, text: Option<&str>) {
    for down in [true, false] {
        r.send(ToRenderer::Key {
            down,
            key: key.into(),
            code: String::new(),
            text: if down { text.map(str::to_owned) } else { None },
            modifiers: ClickModifiers::default(),
            repeat: false,
        });
    }
}

fn type_text(r: &RendererHandle, s: &str) {
    for c in s.chars() {
        let t = c.to_string();
        key(r, &t, Some(&t));
    }
}

fn press(r: &RendererHandle, down: bool, x: f32, y: f32) {
    r.send(ToRenderer::PointerMove(Some((x, y))));
    r.send(ToRenderer::MouseButton {
        down,
        x,
        y,
        button: MouseButton::Primary,
        modifiers: ClickModifiers::default(),
    });
}

fn click(r: &RendererHandle, x: f32, y: f32) {
    press(r, true, x, y);
    press(r, false, x, y);
    r.send(ToRenderer::Click {
        x,
        y,
        button: MouseButton::Primary,
        modifiers: ClickModifiers::default(),
    });
}

/// Waits for the renderer to ask the browser for a navigation.
fn wait_navigation(r: &RendererHandle) -> String {
    let (msgs, _) = wait_for(r, Duration::from_secs(10), |m| {
        matches!(m, FromRenderer::Submit { .. })
    });
    msgs.iter()
        .find_map(|m| match m {
            FromRenderer::Submit { url, .. } => Some(url.clone()),
            _ => None,
        })
        .unwrap_or_else(|| panic!("no navigation in {msgs:?}"))
}

/// Lets the renderer process queued input (a quiet period).
fn settle(r: &RendererHandle) {
    let _ = wait_for(r, Duration::from_millis(400), |_| false);
}

#[test]
fn form_gallery_light_and_dark() {
    for (name, dark) in [("forms-gallery", false), ("forms-gallery-dark", true)] {
        let r = renderer(true);
        let vp = Viewport { dark, ..VIEWPORT };
        let out = load(&r, &page_url("forms-gallery.html"), vp);
        assert_eq!(out.title, "Form gallery");
        // The autofocused field gets its focus ring in a later frame.
        let (_, frame) = wait_for(&r, Duration::from_millis(800), |_| false);
        let frame = frame.or(out.frame).expect("a frame");
        check(name, &raster(&frame, vp));
        let _ = r.shutdown();
    }
}

#[test]
fn typing_toggling_selecting_and_submitting_with_scripts() {
    let r = renderer(true);
    let out = load(&r, &page_url("forms-submit.html"), VIEWPORT);
    assert_eq!(out.title, "forms");
    settle(&r);
    type_text(&r, "hi");
    assert_eq!(
        wait_title(&r, "value:hi"),
        "value:hi true bi:insertText,bi:insertText"
    );
    key(&r, "Backspace", None);
    assert_eq!(
        wait_title(&r, "value:h "),
        "value:h true bi:insertText,bi:insertText,bi:deleteContentBackward"
    );
    type_text(&r, "ey");

    // The check box (13x13 at left 14, top 53).
    click(&r, 20.0, 59.0);
    assert_eq!(wait_title(&r, "checked:"), "checked:true true");

    // Open the drop-down (top 80) and pick the third row of the pop-up.
    press(&r, true, 60.0, 90.0);
    press(&r, false, 60.0, 90.0);
    settle(&r);
    press(&r, true, 60.0, 146.0);
    press(&r, false, 60.0, 146.0);
    assert_eq!(wait_title(&r, "select:"), "select:Gamma:2");

    // The range: a press near the right end of the track.
    press(&r, true, 130.0, 208.0);
    press(&r, false, 130.0, 208.0);
    settle(&r);

    // Enter in the text field: implicit submission (the submit event sees
    // the form data).
    click(&r, 100.0, 20.0);
    settle(&r);
    key(&r, "Enter", None);
    let url = wait_navigation(&r);
    assert!(url.contains("target.html?q=hey&c=on&s=Gamma&r="), "{url}");
    assert!(url.ends_with("&ta=&h=x+y"), "{url}");
    let r_value: f64 = url
        .split("&r=")
        .nth(1)
        .and_then(|s| s.split('&').next())
        .and_then(|s| s.parse().ok())
        .expect("a range value");
    assert!(r_value > 80.0, "{url}");
    let _ = r.shutdown();
}

#[test]
fn forms_work_without_javascript() {
    let r = renderer(false);
    let out = load(&r, &page_url("forms-submit.html"), VIEWPORT);
    assert_eq!(out.title, "forms");
    settle(&r);
    // Autofocus works without scripts too.
    type_text(&r, "static");
    click(&r, 20.0, 59.0);
    // Keyboard selection in the drop-down: Tab from the check box.
    key(&r, "Tab", None);
    key(&r, "ArrowDown", None);
    // The text area: Tab twice more (range, then text area), two lines.
    key(&r, "Tab", None);
    key(&r, "Tab", None);
    type_text(&r, "a");
    key(&r, "Enter", None);
    type_text(&r, "b");
    settle(&r);
    // Back to the text field and submit with Enter.
    click(&r, 100.0, 20.0);
    settle(&r);
    key(&r, "End", None);
    key(&r, "Enter", None);
    let url = wait_navigation(&r);
    assert!(
        url.ends_with("target.html?q=static&c=on&s=Beta&r=50&ta=a%0D%0Ab&h=x+y"),
        "{url}"
    );
    let _ = r.shutdown();
}

#[test]
fn invalid_forms_are_not_submitted() {
    for javascript in [true, false] {
        let r = renderer(javascript);
        let out = load(&r, &page_url("forms-invalid.html"), VIEWPORT);
        let before = out.frame.expect("a frame");
        settle(&r);
        key(&r, "Enter", None);
        let (msgs, frame) = wait_for(&r, Duration::from_secs(3), |_| false);
        assert!(
            !msgs
                .iter()
                .any(|m| matches!(m, FromRenderer::Submit { .. })),
            "{msgs:?}"
        );
        if javascript {
            assert!(
                msgs.iter().any(|m| matches!(
                    m,
                    FromRenderer::Title(t) if t == "invalid:q:Please fill out this field."
                )),
                "{msgs:?}"
            );
        }
        // The validation bubble was painted.
        let after = frame.expect("a frame with the bubble");
        let diff = raster(&after, VIEWPORT).compare(&raster(&before, VIEWPORT), 8);
        assert!(
            diff.is_some_and(|d| d.differing_fraction() > 0.001),
            "no bubble"
        );
        // Typing a value makes the form valid.
        type_text(&r, "ok");
        key(&r, "Enter", None);
        let url = wait_navigation(&r);
        assert!(url.ends_with("target.html?q=ok"), "{url}");
        let _ = r.shutdown();
    }
}

/// Reads one HTTP request (head and `Content-Length` body).
fn read_request(s: &mut std::net::TcpStream) -> String {
    let mut buf = Vec::new();
    let mut chunk = [0u8; 4096];
    loop {
        let n = s.read(&mut chunk).unwrap_or(0);
        if n == 0 {
            break;
        }
        buf.extend_from_slice(&chunk[..n]);
        let text = String::from_utf8_lossy(&buf);
        if let Some(end) = text.find("\r\n\r\n") {
            let len = text[..end]
                .lines()
                .find_map(|l| {
                    let (k, v) = l.split_once(':')?;
                    k.eq_ignore_ascii_case("content-length")
                        .then(|| v.trim().parse::<usize>().ok())
                        .flatten()
                })
                .unwrap_or(0);
            if buf.len() >= end + 4 + len {
                break;
            }
        }
    }
    String::from_utf8_lossy(&buf).into_owned()
}

#[test]
fn post_submission_reaches_a_local_server() {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let port = listener.local_addr().expect("addr").port();
    let server = std::thread::spawn(move || {
        let (mut s, _) = listener.accept().expect("accept");
        s.set_read_timeout(Some(Duration::from_secs(10))).ok();
        let request = read_request(&mut s);
        let body = b"<!DOCTYPE html><title>posted</title><p>ok";
        let head = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            body.len()
        );
        let _ = s.write_all(head.as_bytes());
        let _ = s.write_all(body);
        request
    });

    let action = format!("http://127.0.0.1:{port}/submit");
    let html = format!(
        "<!DOCTYPE html><title>post</title><form method=post action='{action}'>\
         <input name=a value=1><input name=b value='two words' autofocus>\n         <button>Send</button></form>"
    );
    let r = renderer(true);
    let url = format!("data:text/html,{}", html.replace('#', "%23"));
    load(&r, &url, VIEWPORT);
    settle(&r);
    key(&r, "Enter", None);
    let (msgs, _) = wait_for(&r, Duration::from_secs(10), |m| {
        matches!(m, FromRenderer::Submit { .. })
    });
    let (post_url, body, content_type) = msgs
        .iter()
        .find_map(|m| match m {
            FromRenderer::Submit {
                url, submission, ..
            } => {
                let post = submission.post.clone()?;
                Some((url.clone(), post.body, post.content_type))
            }
            _ => None,
        })
        .unwrap_or_else(|| panic!("no POST navigation in {msgs:?}"));
    assert_eq!(post_url, action);
    assert_eq!(body, b"a=1&b=two+words");
    assert_eq!(content_type, "application/x-www-form-urlencoded");
    // What the browser does with it.
    r.send(ToRenderer::NavigatePost {
        id: NavigationId(2),
        url: post_url,
        body,
        content_type,
    });
    assert_eq!(wait_title(&r, "posted"), "posted");
    let request = server.join().expect("server");
    assert!(
        request.starts_with("POST /submit HTTP/1.1\r\n"),
        "{request}"
    );
    assert!(
        request
            .to_ascii_lowercase()
            .contains("content-type: application/x-www-form-urlencoded"),
        "{request}"
    );
    assert!(request.ends_with("\r\n\r\na=1&b=two+words"), "{request}");
    let _ = r.shutdown();
}

/// Real-world check (needs the network; run with `--ignored`): types a query
/// into DuckDuckGo's HTML search form, submits it (a POST form) and checks
/// the results page. Writes `target/forms-duckduckgo.png`.
#[test]
#[ignore = "needs the network"]
fn real_world_duckduckgo_search() {
    let r = renderer(true);
    let vp = Viewport {
        width: 1000.0,
        height: 800.0,
        ..VIEWPORT
    };
    let out = load(&r, "https://html.duckduckgo.com/html/", vp);
    assert!(!out.error, "{out:?}");
    settle(&r);
    // Click into the search field (it is also autofocused).
    click(&r, 450.0, 424.0);
    settle(&r);
    type_text(&r, "rust programming language");
    key(&r, "Enter", None);
    let (msgs, _) = wait_for(&r, Duration::from_secs(15), |m| {
        matches!(m, FromRenderer::Submit { .. })
    });
    let nav = msgs.into_iter().find_map(|m| match m {
        FromRenderer::Submit {
            url, submission, ..
        } => Some(match submission.post {
            Some(post) => ToRenderer::NavigatePost {
                id: NavigationId(2),
                url,
                body: post.body,
                content_type: post.content_type,
            },
            None => ToRenderer::Navigate {
                id: NavigationId(2),
                url,
            },
        }),
        _ => None,
    });
    let nav = nav.expect("the search form was submitted");
    eprintln!("submission: {nav:?}");
    r.send(nav);
    let title = wait_title(&r, "rust programming language");
    eprintln!("results page title: {title}");
    let (_, frame) = wait_for(&r, Duration::from_secs(5), |_| false);
    if let Some(frame) = frame {
        let path =
            PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../target/forms-duckduckgo.png");
        raster(&frame, vp).save_png(&path).expect("png");
        eprintln!("screenshot: {}", path.display());
    }
    let _ = r.shutdown();
}
