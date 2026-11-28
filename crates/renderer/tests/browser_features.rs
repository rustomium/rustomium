//! Renderer side of downloads, the HTTP cache and the password manager,
//! against a local HTTP server: navigation responses that are downloads,
//! `<a download>`, reloads revalidating with the cache (304), sign-in
//! forms reported, credentials captured on submission, filling saved and
//! generated passwords.

use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use rustomium_ipc::{ThreadLauncher, Transport};
use rustomium_net::{NetClient, NetConfig};
use rustomium_renderer::protocol::LoginFieldKind;
use rustomium_renderer::{
    ClickModifiers, FromRenderer, LoadState, MouseButton, NavigationId, RendererHandle,
    RendererOptions, ToRenderer, Viewport, load_blocking, spawn_renderer,
};

const VIEWPORT: Viewport = Viewport {
    width: 800.0,
    height: 600.0,
    scale: 1.0,
    dark: false,
};

const LOGIN: &str = "<!doctype html><title>login</title>\
<style>body{margin:0} input{position:absolute;left:20px;width:200px;height:30px;font:16px sans-serif}</style>\
<form action=/welcome method=get>\
<input id=u name=user style=top:20px oninput=\"document.title='u:'+this.value\">\
<input id=p name=pass type=password style=top:80px oninput=\"document.title='p:'+this.value\">\
<button style=position:absolute;left:20px;top:140px;width:80px;height:30px>Go</button></form>";

const SIGNUP: &str = "<!doctype html><title>signup</title>\
<style>body{margin:0} input{position:absolute;left:20px;width:200px;height:30px}</style>\
<form><input name=user autocomplete=username style=top:20px>\
<input id=n type=password autocomplete=new-password style=top:80px>\
<input id=c type=password style=top:140px oninput=\"document.title='c:'+this.value+':'+document.getElementById('n').value\"></form>";

/// Requests per path, and whether `/etag` saw `If-None-Match`.
type Hits = Arc<Mutex<HashMap<String, Vec<String>>>>;

fn server() -> (String, Hits) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let hits: Hits = Arc::default();
    let h = hits.clone();
    std::thread::spawn(move || {
        for s in listener.incoming() {
            let Ok(mut s) = s else { continue };
            let h = h.clone();
            std::thread::spawn(move || {
                // The whole request head: it may arrive in pieces (a
                // header left unread would also make the close a reset).
                let mut head = Vec::new();
                let mut buf = [0u8; 4096];
                while !head.windows(4).any(|w| w == b"\r\n\r\n") {
                    match s.read(&mut buf) {
                        Ok(0) | Err(_) => return,
                        Ok(n) => head.extend_from_slice(&buf[..n]),
                    }
                }
                let req = String::from_utf8_lossy(&head).to_string();
                let path = req.split_whitespace().nth(1).unwrap_or("/").to_owned();
                let path = path.split('?').next().unwrap_or("/").to_owned();
                h.lock()
                    .unwrap()
                    .entry(path.clone())
                    .or_default()
                    .push(req.clone());
                let inm = req
                    .lines()
                    .any(|l| l.to_ascii_lowercase().starts_with("if-none-match: \"v1\""));
                let (status, ctype, extra, body): (&str, &str, &str, Vec<u8>) = match path.as_str() {
                    "/attach" => (
                        "200 OK",
                        "text/plain",
                        "Content-Disposition: attachment; filename=\"a.txt\"\r\n",
                        b"attached".to_vec(),
                    ),
                    "/binary" => ("200 OK", "application/zip", "", b"PK".to_vec()),
                    "/links" => (
                        "200 OK",
                        "text/html",
                        "",
                        b"<!doctype html><style>body{margin:0}a{position:absolute;left:10px;top:10px;width:200px;height:30px;display:block}</style><a href=/file.txt download=\"saved name.txt\">get</a>".to_vec(),
                    ),
                    "/etag" if inm => ("304 Not Modified", "text/html", "ETag: \"v1\"\r\n", Vec::new()),
                    "/etag" => (
                        "200 OK",
                        "text/html",
                        "ETag: \"v1\"\r\nCache-Control: max-age=600\r\n",
                        b"<!doctype html><title>cached</title><script src=/app.js></script>".to_vec(),
                    ),
                    "/app.js" => (
                        "200 OK",
                        "text/javascript",
                        "Cache-Control: max-age=600\r\n",
                        b"document.title='cached+js'".to_vec(),
                    ),
                    "/login" => ("200 OK", "text/html", "", LOGIN.as_bytes().to_vec()),
                    "/signup" => ("200 OK", "text/html", "", SIGNUP.as_bytes().to_vec()),
                    "/welcome" => (
                        "200 OK",
                        "text/html",
                        "",
                        b"<!doctype html><title>welcome</title>".to_vec(),
                    ),
                    "/favicon.ico" => ("200 OK", "image/x-icon", "", red_icon()),
                    "/noicon" => ("200 OK", "text/html", "", b"<!doctype html><title>plain</title>".to_vec()),
                    "/iconpage" => (
                        "200 OK",
                        "text/html",
                        "",
                        b"<!doctype html><title>icons</title>                          <link rel=icon href=/small.png sizes=16x16>                          <link rel=\"shortcut icon\" href=/icon.svg sizes=any type=image/svg+xml>                          <link rel=apple-touch-icon href=/touch.png>"
                            .to_vec(),
                    ),
                    "/icon.svg" => (
                        "200 OK",
                        "image/svg+xml",
                        "",
                        b"<svg xmlns='http://www.w3.org/2000/svg' viewBox='0 0 8 8'><rect width='8' height='8' fill='#0000ff'/></svg>".to_vec(),
                    ),
                    "/swap" => (
                        "200 OK",
                        "text/html",
                        "",
                        b"<!doctype html><title>swap</title><link id=i rel=icon href=/icon.svg>                          <script>setTimeout(() => document.getElementById('i').href = '/favicon.ico', 300)</script>"
                            .to_vec(),
                    ),
                    _ => ("404 Not Found", "text/plain", "", b"nope".to_vec()),
                };
                let head = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: {ctype}\r\nContent-Length: {}\r\n{extra}Connection: close\r\n\r\n",
                    body.len()
                );
                let _ = s.write_all(head.as_bytes());
                let _ = s.write_all(&body);
            });
        }
    });
    (format!("http://{addr}"), hits)
}

fn renderer(net: NetClient) -> RendererHandle {
    spawn_renderer(
        &ThreadLauncher {
            transport: Transport::InProcessSerialized,
        },
        net,
        RendererOptions {
            system_fonts: false,
            javascript: true,
            logging: false,
        },
        None,
    )
    .expect("renderer")
}

fn net(cache: bool) -> NetClient {
    let n = NetClient::launch_in_process(NetConfig::default()).expect("net");
    if cache {
        n.enable_http_cache(None, 16 * 1024 * 1024);
    }
    n
}

/// How long a step may take before the test fails. Generous: on a loaded
/// machine (a full workspace test run next to other builds) whole seconds
/// pass before a server thread accepts a connection; seen: 7 s in several
/// test processes at once. The tests pass in well under a second alone.
const STEP_TIMEOUT: Duration = Duration::from_secs(60);

/// Collects messages until `stop` holds (or a timeout).
fn wait_for(r: &RendererHandle, mut stop: impl FnMut(&FromRenderer) -> bool) -> Vec<FromRenderer> {
    let deadline = Instant::now() + STEP_TIMEOUT;
    let mut msgs = Vec::new();
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            panic!("timed out; got {msgs:?}");
        }
        let Ok(Some(m)) = r.recv_timeout(left) else {
            continue;
        };
        if matches!(m, FromRenderer::FrameReady { .. }) {
            let _ = r.frames().take();
        }
        let done = stop(&m);
        msgs.push(m);
        if done {
            return msgs;
        }
    }
}

fn click(r: &RendererHandle, x: f32, y: f32, modifiers: ClickModifiers) {
    r.send(ToRenderer::PointerMove(Some((x, y))));
    for down in [true, false] {
        r.send(ToRenderer::MouseButton {
            down,
            x,
            y,
            button: MouseButton::Primary,
            modifiers,
        });
    }
    r.send(ToRenderer::Click {
        x,
        y,
        button: MouseButton::Primary,
        modifiers,
    });
}

fn type_text(r: &RendererHandle, s: &str) {
    for c in s.chars() {
        let t = c.to_string();
        for down in [true, false] {
            r.send(ToRenderer::Key {
                down,
                key: t.clone(),
                code: String::new(),
                text: down.then(|| t.clone()),
                modifiers: ClickModifiers::default(),
                repeat: false,
            });
        }
    }
}

/// A 16×16 icon file of one opaque red 32-bit image.
fn red_icon() -> Vec<u8> {
    let mut dib = Vec::new();
    for v in [40u32, 16, 32] {
        dib.extend(v.to_le_bytes());
    }
    dib.extend(1u16.to_le_bytes());
    dib.extend(32u16.to_le_bytes());
    dib.extend([0u8; 24]);
    for _ in 0..16 * 16 {
        dib.extend([0, 0, 255, 255]);
    }
    dib.extend([0u8; 16 * 4]);
    let mut v = vec![0, 0, 1, 0, 1, 0, 16, 16, 0, 0, 1, 0, 32, 0];
    v.extend((dib.len() as u32).to_le_bytes());
    v.extend(22u32.to_le_bytes());
    v.extend(dib);
    v
}

/// Navigates and waits for the page's icon; returns its size and first
/// pixel.
fn favicon_of(r: &RendererHandle, id: u64, url: &str) -> (u32, u32, Vec<u8>) {
    r.send(ToRenderer::Resize(VIEWPORT));
    r.send(ToRenderer::Navigate {
        id: NavigationId(id),
        url: url.to_owned(),
    });
    let msgs = wait_for(r, |m| matches!(m, FromRenderer::Favicon(_)));
    match msgs.last() {
        Some(FromRenderer::Favicon(i)) => (i.width, i.height, i.rgba[..4].to_vec()),
        _ => panic!("no icon for {url}"),
    }
}

fn load(r: &RendererHandle, id: u64, url: &str) {
    let out = load_blocking(r, NavigationId(id), url, VIEWPORT, STEP_TIMEOUT);
    assert!(out.complete, "{url} did not load");
}

#[test]
fn attachments_and_undisplayable_responses_become_downloads() {
    let (base, _) = server();
    let r = renderer(net(false));
    load(&r, 1, &format!("{base}/welcome"));
    for (id, path) in [(2, "/attach"), (3, "/binary")] {
        r.send(ToRenderer::Navigate {
            id: NavigationId(id),
            url: format!("{base}{path}"),
        });
        let msgs = wait_for(
            &r,
            |m| matches!(m, FromRenderer::LoadState { id: n, state: LoadState::Complete } if n.0 == id),
        );
        let download = msgs.iter().find_map(|m| match m {
            FromRenderer::Download { url, referrer, .. } => Some((url.clone(), referrer.clone())),
            _ => None,
        });
        assert_eq!(
            download,
            Some((format!("{base}{path}"), Some(format!("{base}/welcome")))),
            "{msgs:?}"
        );
        // The page stays: nothing was committed.
        assert!(
            !msgs
                .iter()
                .any(|m| matches!(m, FromRenderer::Committed { .. })),
            "{msgs:?}"
        );
    }
    r.shutdown();
}

#[test]
fn download_attribute_and_alt_click() {
    let (base, _) = server();
    let r = renderer(net(false));
    load(&r, 1, &format!("{base}/links"));
    click(&r, 50.0, 20.0, ClickModifiers::default());
    let msgs = wait_for(&r, |m| matches!(m, FromRenderer::Download { .. }));
    let Some(FromRenderer::Download {
        url,
        suggested_name,
        ..
    }) = msgs.last()
    else {
        unreachable!()
    };
    assert_eq!(url, &format!("{base}/file.txt"));
    assert_eq!(suggested_name.as_deref(), Some("saved name.txt"));
    // No navigation happened.
    assert!(
        !msgs
            .iter()
            .any(|m| matches!(m, FromRenderer::OpenUrl { .. }))
    );
    r.shutdown();
}

#[test]
fn cache_hits_and_reload_revalidates_with_304() {
    let (base, hits) = server();
    let r = renderer(net(true));
    let url = format!("{base}/etag");
    load(&r, 1, &url);
    load(&r, 2, &url);
    {
        let h = hits.lock().unwrap();
        // The page and its script came from the cache the second time.
        assert_eq!(h.get("/etag").map_or(0, Vec::len), 1);
        assert_eq!(h.get("/app.js").map_or(0, Vec::len), 1);
    }
    // A reload revalidates the page: If-None-Match, 304, same content.
    r.send(ToRenderer::Reload {
        id: NavigationId(3),
        url: url.clone(),
        bypass_cache: false,
    });
    let msgs = wait_for(
        &r,
        |m| matches!(m, FromRenderer::Title(t) if t == "cached+js"),
    );
    assert!(
        msgs.iter()
            .any(|m| matches!(m, FromRenderer::Committed { error: false, .. }))
    );
    {
        let h = hits.lock().unwrap();
        let reqs = h.get("/etag").unwrap();
        assert_eq!(reqs.len(), 2);
        assert!(
            reqs[1]
                .to_ascii_lowercase()
                .contains("if-none-match: \"v1\""),
            "{}",
            reqs[1]
        );
    }
    // A hard reload goes to the network without validators.
    r.send(ToRenderer::Reload {
        id: NavigationId(4),
        url: url.clone(),
        bypass_cache: true,
    });
    wait_for(
        &r,
        |m| matches!(m, FromRenderer::Title(t) if t == "cached+js"),
    );
    let h = hits.lock().unwrap();
    let reqs = h.get("/etag").unwrap();
    assert_eq!(reqs.len(), 3);
    assert!(!reqs[2].to_ascii_lowercase().contains("if-none-match"));
    drop(h);
    r.shutdown();
}

#[test]
fn sign_in_forms_are_reported_captured_and_filled() {
    let (base, _) = server();
    let r = renderer(net(false));
    let url = format!("{base}/login");
    r.send(ToRenderer::Navigate {
        id: NavigationId(1),
        url: url.clone(),
    });
    let msgs = wait_for(&r, |m| matches!(m, FromRenderer::LoginFormsFound { .. }));
    assert!(matches!(msgs.last(), Some(FromRenderer::LoginFormsFound { url: u }) if *u == url));

    // The browser fills a saved sign-in for this exact origin.
    r.send(ToRenderer::FillCredentials {
        origin: base.clone(),
        username: "saved-user".into(),
        password: "saved-pw".into(),
    });
    wait_for(
        &r,
        |m| matches!(m, FromRenderer::Title(t) if t == "p:saved-pw"),
    );
    // Not for another origin (the document's origin is checked again).
    r.send(ToRenderer::FillCredentials {
        origin: "http://evil.test".into(),
        username: "x".into(),
        password: "evil".into(),
    });

    // Focus reports for the dropdown.
    click(&r, 100.0, 35.0, ClickModifiers::default());
    let msgs = wait_for(&r, |m| {
        matches!(m, FromRenderer::LoginFieldFocused { field: Some(_), .. })
    });
    let Some(FromRenderer::LoginFieldFocused {
        field: Some(field), ..
    }) = msgs.last()
    else {
        unreachable!()
    };
    assert_eq!(field.kind, LoginFieldKind::Username);
    assert!((field.rect.0 - 20.0).abs() < 1.0 && (field.rect.1 - 20.0).abs() < 1.0);

    // The user edits the password and submits: credentials are reported
    // before the page goes away.
    click(&r, 100.0, 95.0, ClickModifiers::default());
    type_text(&r, "X");
    wait_for(
        &r,
        |m| matches!(m, FromRenderer::Title(t) if t == "p:saved-pwX"),
    );
    click(&r, 50.0, 155.0, ClickModifiers::default());
    let msgs = wait_for(&r, |m| matches!(m, FromRenderer::Navigate { .. }));
    let next = msgs.iter().find_map(|m| match m {
        FromRenderer::Navigate { url, .. } => Some(url.clone()),
        _ => None,
    });
    let next = next.expect("form navigation");
    assert!(next.contains("/welcome?user=saved-user"), "{next}");
    r.send(ToRenderer::Navigate {
        id: NavigationId(2),
        url: next,
    });
    let msgs = wait_for(&r, |m| {
        matches!(m, FromRenderer::CredentialsSubmitted { .. })
    });
    let Some(FromRenderer::CredentialsSubmitted {
        url: u,
        username,
        password,
        new_password,
    }) = msgs.last()
    else {
        unreachable!()
    };
    assert_eq!(u, &url);
    assert_eq!(username, "saved-user");
    assert_eq!(password, "saved-pwX");
    assert!(!new_password);
    r.shutdown();
}

#[test]
fn generated_passwords_fill_new_password_and_confirmation() {
    let (base, _) = server();
    let r = renderer(net(false));
    load(&r, 1, &format!("{base}/signup"));
    click(&r, 100.0, 95.0, ClickModifiers::default());
    let msgs = wait_for(&r, |m| {
        matches!(m, FromRenderer::LoginFieldFocused { field: Some(_), .. })
    });
    let Some(FromRenderer::LoginFieldFocused {
        field: Some(field), ..
    }) = msgs.last()
    else {
        unreachable!()
    };
    assert_eq!(field.kind, LoginFieldKind::NewPassword);
    r.send(ToRenderer::FillGeneratedPassword {
        origin: base.clone(),
        password: "Gen-3rated!pw".into(),
    });
    wait_for(
        &r,
        |m| matches!(m, FromRenderer::Title(t) if t == "c:Gen-3rated!pw:Gen-3rated!pw"),
    );
    r.shutdown();
}

#[test]
fn page_icons_from_links_and_favicon_ico() {
    let (base, hits) = server();
    let r = renderer(net(false));
    // The best icon link (scalable), rasterized at the tab icon size.
    assert_eq!(
        favicon_of(&r, 1, &format!("{base}/iconpage")),
        (32, 32, vec![0, 0, 255, 255])
    );
    // No icon link: /favicon.ico, an icon file.
    assert_eq!(
        favicon_of(&r, 2, &format!("{base}/noicon")),
        (16, 16, vec![255, 0, 0, 255])
    );
    // A script changing the icon link: the new icon follows (whether or
    // not the first one arrived before the change).
    r.send(ToRenderer::Navigate {
        id: NavigationId(3),
        url: format!("{base}/swap"),
    });
    let msgs = wait_for(
        &r,
        |m| matches!(m, FromRenderer::Favicon(i) if i.rgba[..4] == [255, 0, 0, 255]),
    );
    assert!(
        matches!(msgs.last(), Some(FromRenderer::Favicon(i)) if i.rgba[..4] == [255, 0, 0, 255])
    );
    let h = hits.lock().unwrap();
    assert!(!h.contains_key("/small.png") && !h.contains_key("/touch.png"));
}
