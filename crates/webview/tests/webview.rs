//! End-to-end tests of the web view: real renderer and network service
//! threads, the bundled font (deterministic text), CPU frames.
//!
//! Re-bless the golden images after an intentional visual change with:
//!
//! ```sh
//! RUSTOMIUM_BLESS=1 cargo test -p rustomium-webview --test webview
//! ```

use std::cell::RefCell;
use std::io::{Read, Write};
use std::path::PathBuf;
use std::rc::Rc;
use std::time::{Duration, Instant};

use rustomium_webview::serde_json::{Value, json};
use rustomium_webview::{
    BridgeAccess, ConsoleLevel, KeyboardEvent, LoadState, Modifiers, MouseButton,
    NavigationDecision, NavigationKind, RgbaImage, SchemeResponse, WebView, WebViewError,
    WebViewEvent, WebViewOptions,
};

const TIMEOUT: Duration = Duration::from_secs(60);
const CHANNEL_TOLERANCE: u8 = 24;
const MAX_DIFFERING_FRACTION: f64 = 0.005;

fn view(width: f32, height: f32) -> WebView {
    WebView::new(WebViewOptions {
        size: (width, height),
        system_fonts: false,
        ..WebViewOptions::default()
    })
    .expect("web view")
}

fn load_html(v: &mut WebView, html: &str, base: Option<&str>) {
    v.load_html(html, base).expect("load_html");
    v.wait_until_loaded(TIMEOUT).expect("loaded");
}

/// Evaluates `script` until it returns `expected` (async page work).
fn eventually(v: &mut WebView, script: &str, expected: &Value) {
    let deadline = Instant::now() + TIMEOUT;
    loop {
        let got = v.evaluate_js_blocking(script, TIMEOUT).expect("evaluate");
        if &got == expected {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "{script}: got {got}, expected {expected}"
        );
        let _ = v.wait_events(Duration::from_millis(20));
    }
}

/// Pumps until a frame of the current state arrived (after DOM changes).
fn settle(v: &mut WebView) {
    let deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < deadline {
        let _ = v.wait_events(Duration::from_millis(50));
    }
}

fn check_golden(name: &str, actual: &RgbaImage) {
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
        let out = failures.join(format!("webview-{name}.png"));
        actual.save_png(&out).expect("write actual");
        panic!(
            "{name}: differs from golden ({diff:?}); actual at {}",
            out.display()
        );
    }
}

fn near(px: [u8; 4], rgb: [u8; 3]) -> bool {
    px[..3].iter().zip(rgb).all(|(a, b)| a.abs_diff(b) <= 8)
}

#[test]
fn load_html_with_css_renders_golden_pixels() {
    let mut v = view(320.0, 200.0);
    load_html(
        &mut v,
        r#"<!doctype html><title>Golden</title>
        <style>
          body { margin: 0; background: #f0f4f8; font: 16px sans-serif }
          .box { position: absolute; left: 20px; top: 20px; width: 120px; height: 60px;
                 background: #2b5797; border-radius: 12px }
          .bar { position: absolute; left: 160px; top: 20px; width: 140px; height: 60px;
                 background: linear-gradient(to right, #b03060, #ffa500) }
          p { position: absolute; left: 20px; top: 100px; margin: 0; color: #222 }
        </style>
        <div class=box></div><div class=bar></div><p>Hello, web view!</p>"#,
        None,
    );
    assert_eq!(v.title(), "Golden");
    assert_eq!(v.load_state(), LoadState::Complete);
    let image = v.render_to_pixels();
    assert_eq!((image.width, image.height), (320, 200));
    assert!(near(image.pixel(80, 50), [0x2b, 0x57, 0x97]), "box colour");
    assert!(near(image.pixel(5, 190), [0xf0, 0xf4, 0xf8]), "background");
    check_golden("css_page", &image);

    // The display list path draws the same document.
    let frame = v.frame().expect("frame");
    assert_eq!(frame.scroll, (0.0, 0.0));
    assert!(!frame.list.is_empty());

    // Device pixel ratio 2: twice the pixels.
    v.set_device_pixel_ratio(2.0);
    settle(&mut v);
    let image = v.render_to_pixels();
    assert_eq!((image.width, image.height), (640, 400));
    assert!(near(image.pixel(160, 100), [0x2b, 0x57, 0x97]));
}

#[test]
fn js_handler_round_trip() {
    let mut v = view(200.0, 100.0);
    let calls = Rc::new(RefCell::new(Vec::new()));
    let seen = calls.clone();
    v.register_handler("add", move |args: Value| {
        seen.borrow_mut().push(args.clone());
        let a = args["a"].as_f64().ok_or("a must be a number")?;
        let b = args["b"].as_f64().ok_or("b must be a number")?;
        Ok(json!(a + b))
    });
    v.register_handler("boom", |_| panic!("handler bug"));
    v.register_async_handler("later", |args, responder| {
        std::thread::spawn(move || responder.resolve(json!({ "echo": args })));
    });
    load_html(
        &mut v,
        r#"<script>
          window.out = {};
          const keep = (k) => (v) => { out[k] = v; };
          const err = (k) => (e) => { out[k] = 'error: ' + e.message; };
          rustomium.invoke('add', { a: 2, b: 40 }).then(keep('sum'), err('sum'));
          rustomium.invoke('add', { a: 'x' }).then(keep('bad'), err('bad'));
          rustomium.invoke('missing').then(keep('missing'), err('missing'));
          rustomium.invoke('boom').then(keep('boom'), err('boom'));
          rustomium.invoke('later', [1, 'two']).then(keep('later'), err('later'));
        </script>"#,
        None,
    );
    eventually(&mut v, "out.sum", &json!(42));
    eventually(&mut v, "out.bad", &json!("error: a must be a number"));
    eventually(
        &mut v,
        "out.missing",
        &json!("error: no host function \"missing\" is available here"),
    );
    eventually(
        &mut v,
        "out.boom",
        &json!("error: the host function panicked"),
    );
    eventually(&mut v, "out.later", &json!({ "echo": [1, "two"] }));
    assert_eq!(calls.borrow()[0], json!({ "a": 2, "b": 40 }));
}

#[test]
fn messages_in_both_directions() {
    let mut v = view(200.0, 100.0);
    load_html(
        &mut v,
        r#"<script>
          window.got = [];
          rustomium.onmessage = (e) => got.push(e.data);
          rustomium.addEventListener('message', (e) => got.push('listener'));
          rustomium.postMessage({ hello: 'host' });
        </script>"#,
        Some("app://ui/"),
    );
    let mut message = None;
    let deadline = Instant::now() + TIMEOUT;
    while message.is_none() && Instant::now() < deadline {
        for e in v.wait_events(Duration::from_millis(20)) {
            if let WebViewEvent::Message { data, url } = e {
                message = Some((data, url));
            }
        }
    }
    assert_eq!(
        message,
        Some((json!({ "hello": "host" }), "app://ui/".to_owned()))
    );
    v.post_message(&json!({ "n": 1 })).expect("post");
    eventually(&mut v, "got", &json!(["listener", { "n": 1 }]));
}

#[test]
fn bridge_is_closed_to_web_content_by_default() {
    let mut v = view(200.0, 100.0);
    v.register_handler("secret", |_| Ok(json!("s3cr3t")));
    v.load_url(
        "data:text/html,<script>rustomium.invoke('secret').then(v => document.title = v, \
         e => document.title = 'denied')</script>",
    )
    .expect("load");
    v.wait_until_loaded(TIMEOUT).expect("loaded");
    eventually(&mut v, "document.title", &json!("denied"));
    assert_eq!(v.post_message(&json!("x")), Err(WebViewError::BridgeDenied));

    // Allowed explicitly: every document.
    v.set_bridge_access(BridgeAccess {
        any_origin: true,
        ..BridgeAccess::default()
    });
    v.reload();
    v.wait_until_loaded(TIMEOUT).expect("reloaded");
    eventually(&mut v, "document.title", &json!("s3cr3t"));
}

#[test]
fn evaluate_js_results() {
    let mut v = view(200.0, 100.0);
    load_html(&mut v, "<p id=p>text</p>", None);
    let eval = |v: &mut WebView, s: &str| v.evaluate_js_blocking(s, TIMEOUT);
    assert_eq!(eval(&mut v, "1 + 2"), Ok(json!(3)));
    assert_eq!(eval(&mut v, "p.textContent"), Ok(json!("text")));
    assert_eq!(
        eval(&mut v, "({ a: [1, true, null], b: 'x' })"),
        Ok(json!({ "a": [1, true, null], "b": "x" }))
    );
    assert_eq!(eval(&mut v, "undefined"), Ok(Value::Null));
    assert_eq!(
        eval(&mut v, "new Promise(r => setTimeout(() => r('later'), 10))"),
        Ok(json!("later"))
    );
    let err = eval(&mut v, "null.x").expect_err("throws");
    assert!(err.message.starts_with("TypeError"), "{err}");
    let err = eval(&mut v, "Promise.reject(new RangeError('no'))").expect_err("rejects");
    assert_eq!(err.message, "RangeError: no");
    let err = eval(&mut v, "syntax error here").expect_err("syntax");
    assert!(err.message.contains("SyntaxError"), "{err}");

    // Also usable as a future (results arrive while the view is pumped).
    let handle = v.evaluate_js("6 * 7");
    let deadline = Instant::now() + TIMEOUT;
    while !handle.is_ready() && Instant::now() < deadline {
        let _ = v.wait_events(Duration::from_millis(10));
    }
    assert_eq!(handle.try_result(), Some(Ok(json!(42))));
}

#[test]
fn custom_scheme_serves_documents_images_and_stylesheets() {
    let mut v = view(200.0, 120.0);
    let mut img = RgbaImage::new(40, 40);
    for px in img.data.chunks_mut(4) {
        px.copy_from_slice(&[0, 200, 0, 255]);
    }
    let png = img.to_png().expect("png");
    v.register_scheme("app", move |r| match r.path().as_str() {
        "/index.html" => SchemeResponse::file(
            "index.html",
            r#"<title>App</title><link rel=stylesheet href="/css/site.css">
               <img src="img/green.png" style="position:absolute;left:10px;top:10px">"#,
        ),
        "/css/site.css" => SchemeResponse::file("site.css", "body { background: rgb(200, 0, 0) }"),
        "/img/green.png" => SchemeResponse::file("green.png", png.clone()),
        "/data.json" => SchemeResponse::ok("application/json", r#"{"k": 7}"#),
        _ => SchemeResponse::not_found(),
    })
    .expect("scheme");
    v.load_url("app://bundle/index.html").expect("load");
    v.wait_until_loaded(TIMEOUT).expect("loaded");
    assert_eq!(v.title(), "App");
    let image = v.render_to_pixels();
    assert!(
        near(image.pixel(30, 30), [0, 200, 0]),
        "image from the scheme"
    );
    assert!(
        near(image.pixel(150, 100), [200, 0, 0]),
        "stylesheet from the scheme"
    );
    // fetch() from the app's own scheme works.
    eventually(
        &mut v,
        "window.k || (fetch('/data.json').then(r => r.json()).then(j => window.k = j.k), 0)",
        &json!(7),
    );

    // A web page cannot use the app's scheme.
    load_html(
        &mut v,
        r#"<body style="margin:0;background:#fff"><img src="app://bundle/img/green.png"
            style="position:absolute;left:10px;top:10px">"#,
        Some("https://example.com/"),
    );
    let image = v.render_to_pixels();
    assert!(
        near(image.pixel(30, 30), [255, 255, 255]),
        "web page loaded app://"
    );

    // Unknown paths fail like a 404.
    v.load_url("app://bundle/missing.html").expect("load");
    v.wait_until_loaded(TIMEOUT).expect("loaded");
    assert_eq!(v.url(), "app://bundle/missing.html");
}

#[test]
fn navigation_policy_can_deny_page_navigations() {
    let mut v = view(300.0, 200.0);
    let asked = Rc::new(RefCell::new(Vec::new()));
    let log = asked.clone();
    v.set_navigation_policy(move |r| {
        log.borrow_mut().push((r.url.clone(), r.kind));
        if r.url.starts_with("https://external.test/") {
            NavigationDecision::Deny
        } else {
            NavigationDecision::Allow
        }
    });
    load_html(
        &mut v,
        r#"<body style="margin:0"><a id=a href="https://external.test/page"
            style="display:block;width:300px;height:100px">external</a>"#,
        Some("app://ui/index.html"),
    );
    // Click the link (a press and release at the same spot).
    v.mouse_move(50.0, 50.0);
    v.mouse_down(50.0, 50.0, MouseButton::Primary, Modifiers::default());
    v.mouse_up(50.0, 50.0, MouseButton::Primary, Modifiers::default());
    let mut denied = None;
    let deadline = Instant::now() + TIMEOUT;
    while denied.is_none() && Instant::now() < deadline {
        for e in v.wait_events(Duration::from_millis(20)) {
            if let WebViewEvent::NavigationDenied { request } = e {
                denied = Some(request);
            }
        }
    }
    let denied = denied.expect("the link click was denied");
    assert_eq!(denied.url, "https://external.test/page");
    assert_eq!(denied.kind, NavigationKind::Link);
    assert_eq!(denied.from, "app://ui/index.html");
    assert_eq!(v.url(), "app://ui/index.html");

    // Script navigations too; the built-in rules apply first (web pages
    // never reach file: URLs, and the policy is not even asked).
    v.evaluate_js_blocking("location.href = 'https://external.test/x'", TIMEOUT)
        .expect("eval");
    load_html(&mut v, "<p>web</p>", Some("https://example.com/"));
    asked.borrow_mut().clear();
    v.evaluate_js_blocking("location.href = 'file:///etc/passwd'", TIMEOUT)
        .expect("eval");
    settle(&mut v);
    assert!(asked.borrow().is_empty(), "{:?}", asked.borrow());
    assert_eq!(v.url(), "https://example.com/");
}

#[test]
fn scrolling_history_and_console() {
    let mut v = view(200.0, 100.0);
    load_html(
        &mut v,
        r#"<title>one</title><body style="margin:0">
        <div style="height:500px;background:linear-gradient(#000,#fff)"></div>
        <script>console.warn('careful'); onscroll = () => document.title = 'scrolled';</script>"#,
        None,
    );
    let events = v.poll_events();
    assert!(
        events.contains(&WebViewEvent::Console {
            level: ConsoleLevel::Warn,
            message: "careful".into()
        }),
        "{events:?}"
    );
    let top = v.render_to_pixels().pixel(100, 50);
    v.mouse_wheel(100.0, 50.0, 0.0, 300.0, Modifiers::default());
    assert_eq!(v.scroll_offset(), (0.0, 300.0));
    v.scroll_by(0.0, 10_000.0);
    assert_eq!(v.scroll_offset(), (0.0, 400.0), "clamped to the document");
    let bottom = v.render_to_pixels().pixel(100, 50);
    assert!(bottom[0] > top[0] + 100, "{top:?} -> {bottom:?}");
    eventually(&mut v, "scrollY", &json!(400));
    eventually(&mut v, "document.title", &json!("scrolled"));
    v.key_down(KeyboardEvent::new("Home"));
    assert_eq!(v.scroll_offset(), (0.0, 0.0));

    load_html(&mut v, "<title>two</title>", None);
    assert_eq!(v.title(), "two");
    assert!(v.can_go_back());
    v.go_back();
    v.wait_until_loaded(TIMEOUT).expect("back");
    assert_eq!(v.title(), "one");
    assert!(v.can_go_forward());
}

#[test]
fn hostile_input_is_harmless() {
    let mut v = view(100.0, 100.0);
    assert!(matches!(
        v.load_url("javascript:alert(1)"),
        Err(WebViewError::InvalidUrl(_))
    ));
    assert!(v.load_url("not a url").is_err());
    assert!(matches!(
        v.register_scheme("http", |_| SchemeResponse::not_found()),
        Err(WebViewError::InvalidScheme(_))
    ));
    v.mouse_move(f32::NAN, 1.0);
    v.mouse_wheel(1.0, 1.0, f32::INFINITY, 0.0, Modifiers::default());
    v.resize(f32::NAN, -1.0);
    v.scroll_to(f32::NAN, 0.0);
    load_html(
        &mut v,
        "<script>rustomium.invoke('x'.repeat(100000)).catch(e => document.title = 'rejected')</script>",
        None,
    );
    eventually(&mut v, "document.title", &json!("rejected"));
    let image = v.render_to_pixels();
    assert!(image.width >= 1 && image.height >= 1);
}

/// A view keeps every frame in its renderer: a form goes to one there, and
/// on after a redirect to another site; so does one for the view itself.
#[test]
fn forms_post_into_frames_and_the_view() {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
    let port = listener.local_addr().expect("address").port();
    let (heard_tx, heard) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        for mut s in listener.incoming().flatten() {
            let mut request = Vec::new();
            let mut chunk = [0; 4096];
            let whole = |r: &[u8]| {
                let text = String::from_utf8_lossy(r).to_ascii_lowercase();
                let length = text.split("content-length: ").nth(1);
                let length = length.and_then(|l| l.lines().next()?.trim().parse().ok());
                text.split_once("\r\n\r\n")
                    .is_some_and(|(_, body)| body.len() >= length.unwrap_or(0))
            };
            while !whole(&request) {
                match s.read(&mut chunk) {
                    Ok(n) if n > 0 => request.extend_from_slice(&chunk[..n]),
                    _ => break,
                }
            }
            let text = String::from_utf8_lossy(&request).into_owned();
            let first = text.lines().next().unwrap_or("").replace(" HTTP/1.1", "");
            let body = text.split_once("\r\n\r\n").map_or("", |(_, b)| b);
            let head = if first.contains("/go") {
                format!("307 X\r\nLocation: http://other.localhost:{port}/end\r\n")
            } else {
                "200 OK\r\nContent-Type: text/html\r\n".to_owned()
            };
            let page = "<script>parent.postMessage('here', '*')</script>";
            let _ = write!(
                s,
                "HTTP/1.1 {head}Content-Length: {}\r\nConnection: close\r\n\r\n{page}",
                page.len()
            );
            if !first.contains("favicon") {
                let _ = heard_tx.send(format!("{first} {body}"));
            }
        }
    });
    let mut v = view(300.0, 200.0);
    let page = format!(
        "<iframe name=f></iframe><form method=post action='http://127.0.0.1:{port}/go'><input name=a value=1></form>
         <script>window.said = ''; addEventListener('message', (e) => said = e.data)</script>"
    );
    load_html(&mut v, &page, Some("app://ui/index.html"));
    v.evaluate_js_blocking(
        "document.forms[0].target = 'f'; document.forms[0].submit()",
        TIMEOUT,
    )
    .expect("submit");
    eventually(&mut v, "said", &json!("here"));
    let next = || heard.recv_timeout(TIMEOUT).expect("a request");
    assert_eq!([next(), next()], ["POST /go a=1", "POST /end a=1"]);
    v.evaluate_js_blocking(
        "document.forms[0].target = ''; document.forms[0].submit()",
        TIMEOUT,
    )
    .expect("submit");
    let deadline = Instant::now() + TIMEOUT;
    while !v.url().ends_with("/end") {
        assert!(Instant::now() < deadline, "{}", v.url());
        let _ = v.wait_events(Duration::from_millis(20));
    }
    assert_eq!([next(), next()], ["POST /go a=1", "POST /end a=1"]);
    assert!(heard.try_recv().is_err(), "once each");
}
