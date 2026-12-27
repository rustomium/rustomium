//! Renderer side of the page features that need the browser, against a
//! local HTTP server: the file chooser of `<input type=file>` (`files`,
//! `change`, multipart form submission and `FormData` uploads, dropped
//! files), permissions and notifications, the popup blocker, the
//! Fullscreen API, `window.print()`, the Async Clipboard API and pasted
//! images, HTTP authentication challenges, and
//! the OS state the browser supplies: the keyboard layout map
//! (`navigator.keyboard`) and the battery status (`navigator.getBattery()`).

use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use rustomium_ipc::{ThreadLauncher, Transport};
use rustomium_net::{NetClient, NetConfig};
use rustomium_renderer::protocol::{
    BatteryInfo, ChosenFile, ClipboardContents, EditCommand, PageReply, PageRequest,
    PermissionEntry,
};
use rustomium_renderer::{
    ClickModifiers, FromRenderer, LoadState, MouseButton, NavigationId, RendererHandle,
    RendererOptions, ToRenderer, Viewport, spawn_renderer,
};

const VIEWPORT: Viewport = Viewport {
    width: 800.0,
    height: 600.0,
    scale: 1.0,
    dark: false,
};

const CLIPBOARD: &str = "<!doctype html><title>clip</title>\
<style>body{margin:0} button{position:absolute;left:10px;top:10px;width:100px;height:40px}</style>\
<button id=b>go</button><div id=e contenteditable style=margin-top:80px>x</div>\
<script>\
const c = document.createElement('canvas'); c.width = 2; c.height = 3;\
c.getContext('2d').fillRect(0, 0, 2, 3);\
b.onclick = async () => {\
  try {\
    const png = await new Promise((r) => c.toBlob(r, 'image/png'));\
    await navigator.clipboard.write([new ClipboardItem({ 'text/plain': 'hi', 'image/png': png })]);\
    const [item] = await navigator.clipboard.read();\
    const img = await createImageBitmap(await item.getType('image/png'));\
    document.title = 'read:' + item.types.join(',') + ':' + (await navigator.clipboard.readText()) + ':' + img.width + 'x' + img.height;\
  } catch (err) { document.title = 'error:' + err.name + ':' + err.message; }\
};\
document.addEventListener('paste', (ev) => {\
  const d = ev.clipboardData;\
  document.title = 'paste:' + d.types.join(',') + ':' + d.files.length + ':' + d.files[0].name + ':' + d.items[1].kind + ':' + d.items[1].type;\
});\
</script>";

const UPLOAD: &str = "<!doctype html><title>upload</title>\
<style>body{margin:0} input,button{position:absolute;left:20px;width:200px;height:30px}</style>\
<form action=/submit method=post enctype=multipart/form-data>\
<input id=t name=note value=hello style=top:20px>\
<input id=f name=doc type=file multiple accept=.txt,text/plain style=top:80px>\
<button id=b style=top:140px>Send</button></form>\
<script>\
const f = document.getElementById('f');\
f.addEventListener('input', () => { window.sawInput = true; });\
f.addEventListener('change', async () => {\
  const file = f.files[0];\
  const text = await file.text();\
  document.title = 'chosen:' + f.files.length + ':' + file.name + ':' + file.size + ':' + text + ':' + (window.sawInput ? 'input' : '') + ':' + f.value + ':' + (f.files === f.files);\
});\
</script>";

const SCRIPTED: &str = "<!doctype html><title>scripted</title>\
<style>body{margin:0} #go{position:absolute;left:20px;top:20px;width:200px;height:30px}</style>\
<input id=f type=file style=display:none><button id=go>go</button>\
<script>\
const f = document.getElementById('f');\
f.click();\
document.getElementById('go').onclick = () => f.click();\
f.onchange = async () => {\
  const fd = new FormData();\
  fd.append('a', 'b');\
  fd.append('up', f.files[0]);\
  fd.append('blob', new Blob(['xyz'], {type: 'text/x-test'}), 'named.bin');\
  const r = await fetch('/echo', {method: 'POST', body: fd});\
  document.title = 'fetched:' + (await r.text()) + ':' + fd.get('up').name + ':' + fd.get('blob').name;\
};\
</script>";

const PERMS: &str = "<!doctype html><title>perms</title>\
<style>body{margin:0} button{position:absolute;left:20px;top:20px;width:200px;height:30px}</style>\
<button id=b>ask</button>\
<script>\
const report = async () => {\
  const g = await navigator.permissions.query({name: 'geolocation'});\
  const n = await navigator.permissions.query({name: 'notifications'});\
  let bad = 'ok';\
  try { await navigator.permissions.query({name: 'bogus'}); bad = 'resolved'; } catch (e) { bad = e.name; }\
  document.title = 'perm:' + Notification.permission + ':' + g.state + ':' + n.state + ':' + bad;\
};\
report();\
document.getElementById('b').onclick = () => {\
  Notification.requestPermission().then((p) => {\
    const n = new Notification('Hi', {body: 'there'});\
    n.onshow = () => { document.title = 'asked:' + p + ':shown'; };\
    n.onerror = () => { document.title = 'asked:' + p + ':error'; };\
  });\
};\
window.reportAgain = report;\
</script>";

const PIP: &str = "<!doctype html><title>video</title><video id=v></video>\
<script>\
setTimeout(async () => {\
  const why = await v.requestPictureInPicture().catch((e) => e.name);\
  document.title = `pip:${document.pictureInPictureEnabled}:${why}`;\
});\
</script>";

const DESKTOP: &str = "<!doctype html><title>desktop</title>\
<style>body{margin:0} button{position:absolute;left:20px;top:20px;width:200px;height:30px}</style><button id=b>pick</button>\
<script type=speculationrules>{\"prefetch\":[{\"urls\":[\"/never\"]}]}</script>\
<script>\
const fail = (e) => e.name;\
const early = 'EyeDropper' in window ? new EyeDropper().open().catch(fail) : 'none';\
Promise.all([early, document.hasStorageAccess(), document.requestStorageAccess().then(() => 'ok', fail),\
  navigator.permissions.query({ name: 'storage-access' }).then((s) => s.state)]).then((l) => { document.title = 'ready:' + l; });\
b.onclick = async () => {\
  const p = new EyeDropper().open();\
  const twice = await new EyeDropper().open().catch(fail);\
  const color = (await p).sRGBHex;\
  const d = new IdleDetector();\
  const denied = await d.start().catch(fail);\
  const short = await d.start({ threshold: 1000 }).catch(fail);\
  document.title = 'picked:' + [twice, color, denied, short, d.userState];\
};\
</script>";

const SPEECH: &str = "<!doctype html><title>speech</title>\
<style>body{margin:0} button{position:absolute;left:20px;top:20px;width:200px;height:30px}</style><button id=b>say</button>\
<script>\
const log = [];\
const say = (text) => {\
  const u = new SpeechSynthesisUtterance(text);\
  u.lang = 'en-GB'; u.rate = 20;\
  for (const t of ['start', 'boundary', 'pause', 'resume', 'end', 'error']) u['on' + t] = (e) => {\
    log.push(`${t} ${e.utterance.text} ${e.error || e.charIndex + '+' + e.charLength}`);\
    if (speechSynthesis.pending === false && !speechSynthesis.speaking) document.title = 'said:' + log.join();\
  };\
  speechSynthesis.speak(u);\
};\
if (!('speechSynthesis' in window)) document.title = 'none';\
else speechSynthesis.onvoiceschanged = () => { document.title = 'voices:' + speechSynthesis.getVoices().map((v) => v.name + v.lang + v.default); };\
b.onclick = () => { say('one two'); say('three'); };\
</script>";

const LOCATION: &str = "<!doctype html><title>location</title>\
<iframe id=own srcdoc='<p>'></iframe>\
<iframe id=off allow=\"geolocation 'none'\" srcdoc='<p>'></iframe>\
<script>\
const g = navigator.geolocation, log = [];\
const say = (s) => { log.push(s); document.title = 'geo:' + log.join(' '); };\
const text = (p) => p.coords.latitude + ',' + p.coords.longitude + ',' + p.coords.altitude + ',' + JSON.stringify(p.toJSON()).length;\
const code = (n) => (e) => say(n + '!' + e.code + (e instanceof GeolocationPositionError));\
try { g.getCurrentPosition(); } catch (e) { say(e.name); }\
g.getCurrentPosition((p) => {\
  say('once:' + text(p));\
  g.getCurrentPosition(() => say('cached'), null, {maximumAge: Infinity, timeout: 0});\
}, code('once'));\
let n = 0;\
const w = g.watchPosition((p) => { say('watch:' + text(p)); if (++n == 2) { g.clearWatch(w); next(); } }, code('watch'), {enableHighAccuracy: true});\
const next = () => {\
  g.getCurrentPosition(() => say('late'), code('late'), {timeout: 30});\
  document.getElementById('off').contentWindow.navigator.geolocation.getCurrentPosition(() => say('off'), code('off'));\
};\
</script>";

const POPUP: &str = "<!doctype html><title>popup</title>\
<style>body{margin:0} button{position:absolute;left:20px;top:20px;width:200px;height:30px}</style>\
<button id=b>open</button>\
<script>\
const w = window.open('/other');\
document.title = 'blocked:' + (w === null);\
document.getElementById('b').onclick = () => { window.open('/clicked'); };\
</script>";

const FULLSCREEN: &str = "<!doctype html><title>fs</title>\
<style>body{margin:0} #v{position:absolute;left:20px;top:20px;width:200px;height:30px} #v:fullscreen{outline:3px solid red}</style>\
<div id=v>video</div>\
<script>\
const v = document.getElementById('v');\
const log = [];\
document.addEventListener('fullscreenchange', () => {\
  log.push((document.fullscreenElement === v) + '/' + v.matches(':fullscreen'));\
  document.title = 'fs:' + log.join(',');\
});\
v.requestFullscreen().catch((e) => { log.push('denied:' + e.name); });\
v.onclick = () => { v.requestFullscreen().then(() => log.push('resolved')); };\
</script>";

const PRINT: &str = "<!doctype html><title>print</title>\
<script>\
const log = [];\
addEventListener('beforeprint', () => log.push('before'));\
addEventListener('afterprint', () => { log.push('after'); document.title = 'print:' + log.join(','); });\
print();\
log.push('returned');\
</script>";

// The top-level document, a same-origin frame and two frames of
// another origin (`localhost`), one with `allow="keyboard-map"`: each
// reports its layout map, `lock()` and battery to the top.
const KEYBOARD: &str = "<!doctype html><title>kb</title><script>\
const got = {};const report = () => {\
  if (['top', 'same', 'cross', 'allowed'].every((k) => k in got)) document.title = 'kb:' + ['top', 'same', 'cross', 'allowed'].map((k) => k + '=' + got[k]).join(' ');};addEventListener('message', (e) => {\
  got[e.data[0]] = e.data[1]; report();});const probe = async () => {\
  const out = [];\
  try { const m = await navigator.keyboard.getLayoutMap(); out.push(m.size + ':' + m.get('KeyQ') + ':' + [...m.keys()].join(',')); } catch (e) { out.push(e.name); }\
  try { await navigator.keyboard.lock(['KeyW']); out.push('locked'); } catch (e) { out.push(e.name); }\
  const b = await navigator.getBattery();\
  out.push([b.charging, b.chargingTime, b.dischargingTime, b.level].join('/'));\
  return out.join(';');};probe().then((r) => { got.top = r; report(); });\
</script>\
<iframe name=same src=/kbframe></iframe><iframe name=cross src=http://localhost:PORT/kbframe></iframe><iframe name=allowed allow=keyboard-map src=http://localhost:PORT/kbframe></iframe>";

// The frames run the same probe (and say which frame they are).
const KEYBOARD_FRAME: &str = "<!doctype html><script>\
(async () => {\
  const out = [];\
  try { const m = await navigator.keyboard.getLayoutMap(); out.push(m.size + ':' + m.get('KeyQ') + ':' + [...m.keys()].join(',')); } catch (e) { out.push(e.name); }\
  try { await navigator.keyboard.lock(['KeyW']); out.push('locked'); } catch (e) { out.push(e.name); }\
  const b = await navigator.getBattery();\
  out.push([b.charging, b.chargingTime, b.dischargingTime, b.level].join('/'));\
  parent.postMessage([name, out.join(';')], '*');})();</script>";

/// Requests per path (with bodies).
type Hits = Arc<Mutex<HashMap<String, Vec<Vec<u8>>>>>;

fn read_request(s: &mut std::net::TcpStream) -> Vec<u8> {
    let mut buf = Vec::new();
    let mut chunk = [0u8; 8192];
    loop {
        let n = s.read(&mut chunk).unwrap_or(0);
        if n == 0 {
            return buf;
        }
        buf.extend_from_slice(&chunk[..n]);
        if let Some(end) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            let head = String::from_utf8_lossy(&buf[..end]).to_ascii_lowercase();
            let len = head
                .lines()
                .find_map(|l| l.strip_prefix("content-length:"))
                .and_then(|v| v.trim().parse::<usize>().ok())
                .unwrap_or(0);
            while buf.len() < end + 4 + len {
                let n = s.read(&mut chunk).unwrap_or(0);
                if n == 0 {
                    break;
                }
                buf.extend_from_slice(&chunk[..n]);
            }
            return buf;
        }
    }
}

fn server() -> (String, Hits) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let port = addr.port();
    let hits: Hits = Arc::default();
    let h = hits.clone();
    std::thread::spawn(move || {
        for s in listener.incoming() {
            let Ok(mut s) = s else { continue };
            let h = h.clone();
            std::thread::spawn(move || {
                let req = read_request(&mut s);
                let text = String::from_utf8_lossy(&req).to_string();
                let path = text.split_whitespace().nth(1).unwrap_or("/").to_owned();
                h.lock()
                    .unwrap()
                    .entry(path.clone())
                    .or_default()
                    .push(req.clone());
                let body_of = |r: &[u8]| {
                    let at = r
                        .windows(4)
                        .position(|w| w == b"\r\n\r\n")
                        .map_or(r.len(), |p| p + 4);
                    r[at..].to_vec()
                };
                let (status, ctype, extra, body): (&str, &str, &str, Vec<u8>) = match path.as_str()
                {
                    "/upload" => ("200 OK", "text/html", "", UPLOAD.as_bytes().to_vec()),
                    "/scripted" => ("200 OK", "text/html", "", SCRIPTED.as_bytes().to_vec()),
                    "/perms" => ("200 OK", "text/html", "", PERMS.as_bytes().to_vec()),
                    "/location" => ("200 OK", "text/html", "", LOCATION.as_bytes().to_vec()),
                    "/desktop" => ("200 OK", "text/html", "", DESKTOP.as_bytes().to_vec()),
                    "/speech" => ("200 OK", "text/html", "", SPEECH.as_bytes().to_vec()),
                    "/pip" => ("200 OK", "text/html", "", PIP.as_bytes().to_vec()),
                    "/clipboard" => ("200 OK", "text/html", "", CLIPBOARD.as_bytes().to_vec()),
                    "/popup" => ("200 OK", "text/html", "", POPUP.as_bytes().to_vec()),
                    "/fullscreen" => ("200 OK", "text/html", "", FULLSCREEN.as_bytes().to_vec()),
                    "/print" => ("200 OK", "text/html", "", PRINT.as_bytes().to_vec()),
                    "/keyboard" => (
                        "200 OK",
                        "text/html",
                        "",
                        KEYBOARD.replace("PORT", &port.to_string()).into_bytes(),
                    ),
                    "/kbframe" => (
                        "200 OK",
                        "text/html",
                        "",
                        KEYBOARD_FRAME.as_bytes().to_vec(),
                    ),
                    "/submit" => (
                        "200 OK",
                        "text/html",
                        "",
                        b"<!doctype html><title>submitted</title>".to_vec(),
                    ),
                    "/echo" => {
                        // The number of parts and whether the file arrived.
                        let b = body_of(&req);
                        let s = String::from_utf8_lossy(&b);
                        let parts = s.matches("Content-Disposition: form-data").count();
                        let file = s.contains(
                            "filename=\"a.txt\"\r\nContent-Type: text/plain\r\n\r\nfile body",
                        );
                        let blob = s.contains(
                            "filename=\"named.bin\"\r\nContent-Type: text/x-test\r\n\r\nxyz",
                        );
                        (
                            "200 OK",
                            "text/plain",
                            "",
                            format!("{parts}/{file}/{blob}").into_bytes(),
                        )
                    }
                    "/secret" => (
                        "401 Unauthorized",
                        "text/html",
                        "WWW-Authenticate: Basic realm=\"Members\"\r\n",
                        b"<!doctype html><title>denied</title>".to_vec(),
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

fn net() -> NetClient {
    NetClient::launch_in_process(NetConfig::default()).expect("net")
}

/// Collects messages until `stop` holds (or a timeout).
fn wait_for(r: &RendererHandle, mut stop: impl FnMut(&FromRenderer) -> bool) -> Vec<FromRenderer> {
    let deadline = Instant::now() + Duration::from_secs(15);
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

fn title_starting(r: &RendererHandle, prefix: &str) -> String {
    let msgs = wait_for(
        r,
        |m| matches!(m, FromRenderer::Title(t) if t.starts_with(prefix)),
    );
    match msgs.last() {
        Some(FromRenderer::Title(t)) => t.clone(),
        _ => unreachable!(),
    }
}

/// A title starting with `prefix` among `seen` (the last), or the next one.
fn title_after(r: &RendererHandle, seen: &[FromRenderer], prefix: &str) -> String {
    let found = seen.iter().rev().find_map(|m| match m {
        FromRenderer::Title(t) if t.starts_with(prefix) => Some(t.clone()),
        _ => None,
    });
    found.unwrap_or_else(|| title_starting(r, prefix))
}

fn click(r: &RendererHandle, x: f32, y: f32) {
    let modifiers = ClickModifiers::default();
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

/// Loads `url`; returns the messages until the load completed.
fn load(r: &RendererHandle, id: u64, url: &str) -> Vec<FromRenderer> {
    r.send(ToRenderer::Resize(VIEWPORT));
    r.send(ToRenderer::Navigate {
        id: NavigationId(id),
        url: url.to_owned(),
    });
    wait_for(
        r,
        |m| matches!(m, FromRenderer::LoadState { id: n, state: LoadState::Complete } if *n == NavigationId(id)),
    )
}

fn file(name: &str, mime: &str, data: &[u8]) -> ChosenFile {
    ChosenFile {
        name: name.into(),
        mime: mime.into(),
        last_modified_ms: 1_700_000_000_000,
        relative_path: String::new(),
        data: data.to_vec(),
    }
}

/// The next file chooser request.
fn chooser(r: &RendererHandle) -> (u64, PageRequest) {
    let msgs = wait_for(r, |m| matches!(m, FromRenderer::PageRequest { .. }));
    match msgs.last() {
        Some(FromRenderer::PageRequest { id, request, .. }) => (*id, request.clone()),
        _ => unreachable!(),
    }
}

#[test]
fn file_inputs_choose_files_and_submit_them_as_multipart() {
    let (base, hits) = server();
    let r = renderer(net());
    load(&r, 1, &format!("{base}/upload"));
    // A click on the input asks the browser for a chooser.
    click(&r, 60.0, 95.0);
    let (id, request) = chooser(&r);
    assert_eq!(
        request,
        PageRequest::ChooseFiles {
            accept: ".txt,text/plain".into(),
            multiple: true,
            directory: false,
        }
    );
    r.send(ToRenderer::PageReply {
        id,
        reply: PageReply::Files(vec![
            file("a.txt", "text/plain", b"file body"),
            file("b.bin", "", &[0, 1, 2, 255]),
        ]),
    });
    assert_eq!(
        title_starting(&r, "chosen:"),
        "chosen:2:a.txt:9:file body:input:C:\\fakepath\\a.txt:true"
    );
    // Submitting posts both files.
    click(&r, 60.0, 155.0);
    let msgs = wait_for(&r, |m| matches!(m, FromRenderer::Submit { .. }));
    let Some(FromRenderer::Submit {
        url, submission, ..
    }) = msgs.last()
    else {
        unreachable!()
    };
    let post = submission.post.as_ref().expect("a POST");
    let (body, content_type) = (&post.body, &post.content_type);
    assert!(url.ends_with("/submit"), "{url}");
    let boundary = content_type
        .strip_prefix("multipart/form-data; boundary=")
        .expect("multipart");
    let mut want = format!(
        "--{boundary}\r\nContent-Disposition: form-data; name=\"note\"\r\n\r\nhello\r\n\
         --{boundary}\r\nContent-Disposition: form-data; name=\"doc\"; filename=\"a.txt\"\r\n\
         Content-Type: text/plain\r\n\r\nfile body\r\n\
         --{boundary}\r\nContent-Disposition: form-data; name=\"doc\"; filename=\"b.bin\"\r\n\
         Content-Type: application/octet-stream\r\n\r\n"
    )
    .into_bytes();
    want.extend_from_slice(&[0, 1, 2, 255]);
    want.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());
    assert_eq!(body, &want);
    drop(hits);
    r.shutdown();
}

#[test]
fn file_choosers_need_user_activation_and_formdata_uploads_files() {
    let (base, _hits) = server();
    let r = renderer(net());
    let msgs = load(&r, 1, &format!("{base}/scripted"));
    // `f.click()` while loading has no user activation: no chooser.
    assert!(
        !msgs
            .iter()
            .any(|m| matches!(m, FromRenderer::PageRequest { .. })),
        "{msgs:?}"
    );
    click(&r, 60.0, 35.0);
    let (id, request) = chooser(&r);
    assert!(matches!(
        request,
        PageRequest::ChooseFiles {
            multiple: false,
            ..
        }
    ));
    r.send(ToRenderer::PageReply {
        id,
        reply: PageReply::Files(vec![file("a.txt", "text/plain", b"file body")]),
    });
    assert_eq!(
        title_starting(&r, "fetched:"),
        "fetched:3/true/true:a.txt:named.bin"
    );
    r.shutdown();
}

#[test]
fn files_dropped_on_a_file_input_select_them() {
    let (base, _hits) = server();
    let r = renderer(net());
    load(&r, 1, &format!("{base}/upload"));
    r.send(ToRenderer::DropFiles {
        x: 60.0,
        y: 95.0,
        files: vec![file("a.txt", "text/plain", b"file body")],
    });
    assert_eq!(
        title_starting(&r, "chosen:"),
        "chosen:1:a.txt:9:file body:input:C:\\fakepath\\a.txt:true"
    );
    r.shutdown();
}

#[test]
fn permissions_follow_the_browser_store_and_prompt_on_activation() {
    let (base, _hits) = server();
    let r = renderer(net());
    let msgs = load(&r, 1, &format!("{base}/perms"));
    assert_eq!(
        title_after(&r, &msgs, "perm:"),
        "perm:default:prompt:prompt:TypeError"
    );
    // Asking needs a click; the browser answers.
    click(&r, 60.0, 35.0);
    let (id, request) = chooser(&r);
    let origin = base.clone();
    assert_eq!(
        request,
        PageRequest::Permission {
            name: "notifications".into(),
            origin: origin.clone(),
        }
    );
    r.send(ToRenderer::Permissions(vec![PermissionEntry {
        origin: origin.clone(),
        name: "notifications".into(),
        state: "granted".into(),
    }]));
    r.send(ToRenderer::PageReply {
        id,
        reply: PageReply::Permission("granted".into()),
    });
    let msgs = wait_for(
        &r,
        |m| matches!(m, FromRenderer::Title(t) if t.starts_with("asked:")),
    );
    assert!(
        msgs.iter().any(|m| matches!(m,
            FromRenderer::PageRequest { id: 0, request: PageRequest::Notification { title, body, .. }, .. }
                if title == "Hi" && body == "there")),
        "{msgs:?}"
    );
    assert!(
        matches!(msgs.last(), Some(FromRenderer::Title(t)) if t == "asked:granted:shown"),
        "{msgs:?}"
    );
    r.shutdown();
}

#[test]
fn positions_come_from_the_browser_after_one_prompt() {
    use rustomium_bindings::geolocation::GeoPosition;
    let (base, _hits) = server();
    let r = renderer(net());
    // (Asking may come before the page finished loading.)
    let mut loaded = load(&r, 1, &format!("{base}/location"));
    let asks = |m: &FromRenderer| {
        matches!(
            m,
            FromRenderer::PageRequest {
                request: PageRequest::Permission { .. },
                ..
            }
        )
    };
    if !loaded.iter().any(asks) {
        loaded = wait_for(&r, asks);
    }
    let next = |what: &str| {
        let msgs = wait_for(&r, |m| {
            matches!(
                m,
                FromRenderer::PageRequest {
                    request: PageRequest::Permission { .. } | PageRequest::Geolocation { .. },
                    ..
                }
            )
        });
        match msgs.last() {
            Some(FromRenderer::PageRequest { id, request, .. }) => (*id, request.clone()),
            other => panic!("{what}: {other:?}"),
        }
    };
    let state = |active: bool, high_accuracy: bool| PageRequest::Geolocation {
        active,
        high_accuracy,
    };
    // One prompt for both requests, without a click.
    let prompts: Vec<_> = loaded.iter().filter(|m| asks(m)).collect();
    let [FromRenderer::PageRequest { id, request, .. }] = prompts[..] else {
        panic!("{prompts:?}");
    };
    let id = *id;
    assert_eq!(
        *request,
        PageRequest::Permission {
            name: "geolocation".into(),
            origin: base.clone(),
        }
    );
    r.send(ToRenderer::Permissions(vec![PermissionEntry {
        origin: base.clone(),
        name: "geolocation".into(),
        state: "granted".into(),
    }]));
    r.send(ToRenderer::PageReply {
        id,
        reply: PageReply::Permission("granted".into()),
    });
    assert_eq!(next("first").1, state(true, false));
    assert_eq!(next("watch").1, state(true, true));
    let now = std::time::SystemTime::now()
        .duration_since(std::time::SystemTime::UNIX_EPOCH)
        .unwrap()
        .as_millis() as f64;
    let send = |latitude: f64| {
        r.send(ToRenderer::PageReply {
            id: 0,
            reply: PageReply::Geolocation(Ok(GeoPosition {
                latitude,
                longitude: 9.0,
                accuracy: 5.0,
                timestamp: now,
                ..GeoPosition::default()
            })),
        });
    };
    let title = |end: &str| {
        let end = end.to_owned();
        let msgs = wait_for(
            &r,
            move |m| matches!(m, FromRenderer::Title(t) if t.ends_with(&end)),
        );
        match msgs.last() {
            Some(FromRenderer::Title(t)) => t.clone(),
            other => panic!("{other:?}"),
        }
    };
    send(45.0);
    let t = title("cached");
    assert!(t.starts_with("geo:TypeError "), "{t}");
    assert!(t.contains("once:45,9,null,"), "{t}");
    assert!(t.contains("watch:45,9,null,"), "{t}");
    // The same again is no news to a watch; another is.
    send(45.0);
    send(46.0);
    // The watch is cleared; a request without an answer times out; a frame
    // whose `allow` attribute leaves the feature out is refused (with an error
    // of its own realm).
    let t = title("late!3true");
    assert_eq!(t.matches("watch:").count(), 2, "{t}");
    assert!(t.contains("off!1false"), "{t}");
    r.shutdown();
}

#[test]
fn async_clipboard_writes_reads_with_permission_and_pastes_images() {
    let (base, _hits) = server();
    let r = renderer(net());
    load(&r, 1, &format!("{base}/clipboard"));
    click(&r, 40.0, 30.0);
    // The write: text, and the image decoded (the browser never sees the
    // page's PNG bytes).
    let msgs = wait_for(&r, |m| matches!(m, FromRenderer::WriteClipboard(_)));
    let Some(FromRenderer::WriteClipboard(w)) = msgs.last() else {
        unreachable!()
    };
    assert_eq!(w.text.as_deref(), Some("hi"));
    let image = w.image.as_ref().expect("image");
    assert_eq!((image.width, image.height, image.rgba.len()), (2, 3, 24));
    assert_eq!(&image.rgba[..4], &[0, 0, 0, 255]);
    // Reading asks for `clipboard-read` (with the click's activation).
    let (id, request) = chooser(&r);
    assert_eq!(
        request,
        PageRequest::Permission {
            name: "clipboard-read".into(),
            origin: base.clone(),
        }
    );
    r.send(ToRenderer::Permissions(vec![PermissionEntry {
        origin: base.clone(),
        name: "clipboard-read".into(),
        state: "granted".into(),
    }]));
    r.send(ToRenderer::PageReply {
        id,
        reply: PageReply::Permission("granted".into()),
    });
    let png = rustomium_gfx::RgbaImage {
        width: 4,
        height: 5,
        data: vec![255; 4 * 5 * 4],
    }
    .to_png()
    .unwrap();
    let contents = ClipboardContents {
        text: Some("pasted".into()),
        html: None,
        png: Some(png.clone()),
        custom: Vec::new(),
    };
    for _ in 0..2 {
        let msgs = wait_for(&r, |m| matches!(m, FromRenderer::ReadClipboard { .. }));
        let Some(FromRenderer::ReadClipboard { id }) = msgs.last() else {
            unreachable!()
        };
        r.send(ToRenderer::ClipboardData {
            id: *id,
            data: Some(contents.clone()),
        });
    }
    assert_eq!(
        title_starting(&r, "read:"),
        "read:text/plain,image/png:pasted:4x5"
    );
    // Pasting an image: a file of the `paste` event's DataTransfer.
    click(&r, 20.0, 90.0);
    r.send(ToRenderer::Edit(EditCommand::Paste {
        text: "t".into(),
        html: None,
        png: Some(png),
    }));
    assert_eq!(
        title_starting(&r, "paste:"),
        "paste:text/plain,Files:1:image.png:file:image/png"
    );
    r.shutdown();
}

#[test]
fn popups_without_user_activation_are_blocked_and_reported() {
    let (base, _hits) = server();
    let r = renderer(net());
    let mut msgs = load(&r, 1, &format!("{base}/popup"));
    if !msgs
        .iter()
        .any(|m| matches!(m, FromRenderer::Title(t) if t.starts_with("blocked:")))
    {
        msgs.extend(wait_for(
            &r,
            |m| matches!(m, FromRenderer::Title(t) if t.starts_with("blocked:")),
        ));
    }
    assert!(
        msgs.iter()
            .any(|m| matches!(m, FromRenderer::PopupBlocked { url } if url.ends_with("/other"))),
        "{msgs:?}"
    );
    assert!(
        msgs.iter()
            .any(|m| matches!(m, FromRenderer::Title(t) if t == "blocked:true"))
    );
    // A click opens it.
    click(&r, 60.0, 35.0);
    wait_for(
        &r,
        |m| matches!(m, FromRenderer::OpenUrl { url, .. } if url.ends_with("/clicked")),
    );
    // A site allowed to open popups opens them without a click.
    r.send(ToRenderer::Permissions(vec![PermissionEntry {
        origin: base.clone(),
        name: "popups".into(),
        state: "granted".into(),
    }]));
    let opened = |m: &FromRenderer| matches!(m, FromRenderer::OpenUrl { url, .. } if url.ends_with("/other"));
    let msgs = load(&r, 2, &format!("{base}/popup"));
    if !msgs.iter().any(opened) {
        wait_for(&r, opened);
    }
    r.shutdown();
}

#[test]
fn fullscreen_requests_need_activation_and_follow_the_browser() {
    let (base, _hits) = server();
    let r = renderer(net());
    let msgs = load(&r, 1, &format!("{base}/fullscreen"));
    assert!(
        !msgs
            .iter()
            .any(|m| matches!(m, FromRenderer::PageRequest { .. })),
        "a request without a gesture reached the browser: {msgs:?}"
    );
    click(&r, 60.0, 35.0);
    let (id, request) = chooser(&r);
    assert_eq!(request, PageRequest::Fullscreen { enter: true });
    r.send(ToRenderer::PageReply {
        id,
        reply: PageReply::Fullscreen(true),
    });
    assert_eq!(title_starting(&r, "fs:"), "fs:denied:TypeError,true/true");
    // The browser left fullscreen (Esc).
    r.send(ToRenderer::PageReply {
        id: 0,
        reply: PageReply::Fullscreen(false),
    });
    assert_eq!(
        title_starting(&r, "fs:denied:TypeError,true/true,resolved,"),
        "fs:denied:TypeError,true/true,resolved,false/false"
    );
    r.shutdown();
}

#[test]
fn print_asks_the_browser_and_fires_print_events() {
    let (base, _hits) = server();
    let r = renderer(net());
    let msgs = load(&r, 1, &format!("{base}/print"));
    let (id, request) = msgs
        .iter()
        .find_map(|m| match m {
            FromRenderer::PageRequest { id, request, .. } => Some((*id, request.clone())),
            _ => None,
        })
        .unwrap_or_else(|| chooser(&r));
    assert_eq!(request, PageRequest::Print);
    r.send(ToRenderer::PageReply {
        id,
        reply: PageReply::Done,
    });
    assert_eq!(title_starting(&r, "print:"), "print:before,returned,after");
    r.shutdown();
}

#[test]
fn http_auth_challenges_of_navigations_are_reported() {
    let (base, _hits) = server();
    let r = renderer(net());
    let msgs = load(&r, 1, &format!("{base}/secret"));
    assert!(
        msgs.iter().any(|m| matches!(m,
            FromRenderer::AuthRequired { id: NavigationId(1), url, challenge }
                if url.ends_with("/secret") && challenge == "Basic realm=\"Members\"")),
        "{msgs:?}"
    );
    r.shutdown();
}

/// `navigator.keyboard.getLayoutMap()` and `navigator.getBattery()` get the
/// OS state from the browser (mocked here: an AZERTY-like layout and a
/// discharging laptop). Cross-origin frames get a SecurityError for the
/// layout map unless their frame allows `keyboard-map`, and `lock()` only
/// works in the top-level document; the battery is not policy-controlled
/// (as in Chrome).
#[test]
fn keyboard_layout_and_battery_come_from_the_browser() {
    let (base, _hits) = server();
    let r = renderer(net());
    r.send(ToRenderer::Resize(VIEWPORT));
    r.send(ToRenderer::Navigate {
        id: NavigationId(1),
        url: format!("{base}/keyboard"),
    });
    let layout = vec![
        ("KeyQ".to_owned(), "a".to_owned()),
        ("KeyW".to_owned(), "z".to_owned()),
        ("Semicolon".to_owned(), "m".to_owned()),
    ];
    let battery = BatteryInfo {
        charging: false,
        charging_time: None,
        discharging_time: Some(5400),
        level_percent: 42,
    };
    let (mut layouts, mut batteries) = (0, 0);
    let msgs = wait_for(&r, |m| match m {
        FromRenderer::PageRequest { id, request, .. } => {
            let reply = match request {
                PageRequest::KeyboardLayout => {
                    layouts += 1;
                    PageReply::KeyboardLayout(layout.clone())
                }
                PageRequest::Battery => {
                    batteries += 1;
                    PageReply::Battery(battery)
                }
                other => panic!("unexpected request {other:?}"),
            };
            r.send(ToRenderer::PageReply { id: *id, reply });
            false
        }
        FromRenderer::Title(t) => t.starts_with("kb:"),
        _ => false,
    });
    let FromRenderer::Title(title) = msgs.last().unwrap() else {
        unreachable!()
    };
    let map = "3:a:KeyQ,KeyW,Semicolon";
    let bat = "false/Infinity/5400/0.42";
    assert_eq!(
        title,
        &format!(
            "kb:top={map};locked;{bat} same={map};InvalidStateError;{bat} \
             cross=SecurityError;InvalidStateError;{bat} allowed={map};InvalidStateError;{bat}"
        )
    );
    // The top-level document, the same-origin frame and the allowed one
    // asked for the layout; each document for the battery.
    assert_eq!(layouts, 3);
    assert_eq!(batteries, 4);
    r.shutdown();
}

#[test]
fn videos_have_windows_only_where_the_browser_shows_them() {
    use rustomium_renderer::protocol::EmbedderSettings;
    for (windows, want) in [
        (false, "pip:false:NotSupportedError"),
        (true, "pip:true:InvalidStateError"),
    ] {
        let (base, _) = server();
        let r = renderer(net());
        r.send(ToRenderer::Embedder(EmbedderSettings {
            video_windows: windows,
            ..EmbedderSettings::default()
        }));
        let seen = load(&r, 1, &format!("{base}/pip"));
        assert_eq!(title_after(&r, &seen, "pip:"), want);
        let _ = r.shutdown();
    }
}

#[test]
fn pages_speak_where_the_browser_does() {
    use rustomium_renderer::protocol::{
        EmbedderSettings, SpeechEvent, SpeechRequest, Spoken, Voice,
    };
    let (base, _) = server();
    let r = renderer(net());
    let seen = load(&r, 1, &format!("{base}/speech"));
    assert_eq!(title_after(&r, &seen, "none"), "none");
    r.send(ToRenderer::Embedder(EmbedderSettings {
        speech: true,
        ..EmbedderSettings::default()
    }));
    let next = |r: &RendererHandle| {
        let msgs = wait_for(
            r,
            |m| matches!(m, FromRenderer::PageRequest { request, .. } if matches!(request, PageRequest::Speech(_))),
        );
        match msgs.last() {
            Some(FromRenderer::PageRequest {
                request: PageRequest::Speech(s),
                ..
            }) => s.clone(),
            _ => unreachable!(),
        }
    };
    let tell = |r: &RendererHandle, e: SpeechEvent| {
        r.send(ToRenderer::PageReply {
            id: 0,
            reply: PageReply::Speech(e),
        });
    };
    let seen = load(&r, 2, &format!("{base}/speech"));
    assert!(seen.iter().any(|m| matches!(
        m,
        FromRenderer::PageRequest {
            request: PageRequest::Speech(SpeechRequest::Voices),
            ..
        }
    )));
    let voice = Voice {
        uri: "v".into(),
        name: "Voice".into(),
        lang: "en-GB".into(),
        default: true,
    };
    tell(&r, SpeechEvent::Voices(vec![voice]));
    assert_eq!(title_starting(&r, "voices:"), "voices:Voiceen-GBtrue");
    click(&r, 100.0, 35.0);
    let SpeechRequest::Speak(id, u) = next(&r) else {
        panic!("nothing said")
    };
    assert_eq!(
        (u.text.as_str(), u.lang.as_str(), u.rate),
        ("one two", "en-GB", 10.0)
    );
    let at = |id, index| Spoken {
        id,
        elapsed: 0.5,
        index,
    };
    tell(&r, SpeechEvent::Started(at(id, 0)));
    tell(&r, SpeechEvent::Boundary(at(id, 4), 3));
    tell(&r, SpeechEvent::Ended(at(id, 4)));
    // One at a time.
    let SpeechRequest::Speak(id, u) = next(&r) else {
        panic!("nothing said")
    };
    assert_eq!(u.text, "three");
    tell(&r, SpeechEvent::Started(at(id, 0)));
    tell(&r, SpeechEvent::Ended(at(id, 0)));
    assert_eq!(
        title_starting(&r, "said:"),
        "said:start one two 0+0,boundary one two 4+3,end one two 7+0,start three 0+0,end three 5+0"
    );
    let _ = r.shutdown();
}

/// The picker's answer reaches the page; the user's idleness needs the
/// permission. A top-level page has its cookies.
#[test]
fn colours_are_picked_by_the_browser() {
    use rustomium_renderer::protocol::EmbedderSettings;
    let (base, _) = server();
    let r = renderer(net());
    let seen = load(&r, 1, &format!("{base}/desktop"));
    let ready = "ready:none,true,ok,granted";
    assert_eq!(title_after(&r, &seen, ready), ready);
    r.send(ToRenderer::Embedder(EmbedderSettings {
        desktop: true,
        ..EmbedderSettings::default()
    }));
    let seen = load(&r, 2, &format!("{base}/desktop"));
    let ready = "ready:NotAllowedError,true,ok,granted";
    assert_eq!(title_after(&r, &seen, ready), ready);
    click(&r, 100.0, 35.0);
    let msgs = wait_for(&r, |m| {
        matches!(
            m,
            FromRenderer::PageRequest {
                request: PageRequest::EyeDropper,
                ..
            }
        )
    });
    let Some(FromRenderer::PageRequest { id, .. }) = msgs.last() else {
        unreachable!()
    };
    r.send(ToRenderer::PageReply {
        id: *id,
        reply: PageReply::EyeDropper(Some("#0330ff".into())),
    });
    assert_eq!(
        title_starting(&r, "picked:"),
        "picked:InvalidStateError,#0330ff,NotAllowedError,TypeError,"
    );
    let _ = r.shutdown();
}
