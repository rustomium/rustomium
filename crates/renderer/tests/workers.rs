//! Workers and service workers in a real renderer: worker scripts and
//! `fetch()` through the renderer's network connection, IndexedDB in a
//! worker through the storage service, and a PWA whose service worker
//! caches its shell so that a reload works offline (a new renderer with the
//! same profile, the server down).

use std::collections::HashMap;
use std::io::{BufRead, BufReader, Write};
use std::net::TcpListener;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use rustomium_ipc::{ThreadLauncher, Transport};
use rustomium_net::{NetClient, NetConfig, SiteLock};
use rustomium_renderer::{
    FromRenderer, NavigationId, RendererHandle, RendererOptions, Viewport, load_blocking,
    spawn_site_renderer_with_storage,
};
use rustomium_storage::{Config, StorageHandle};

const VIEWPORT: Viewport = Viewport {
    width: 400.0,
    height: 300.0,
    scale: 1.0,
    dark: false,
};

/// Serves `files` (path → (content type, body)) while `online`; returns
/// the base URL.
fn serve(
    files: HashMap<&'static str, (&'static str, &'static str)>,
    online: Arc<AtomicBool>,
) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let addr = listener.local_addr().expect("addr");
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let mut reader = BufReader::new(stream.try_clone().expect("clone"));
            let mut first = String::new();
            let _ = reader.read_line(&mut first);
            let mut line = String::new();
            loop {
                line.clear();
                if reader.read_line(&mut line).unwrap_or(0) == 0 || line == "\r\n" {
                    break;
                }
            }
            let path = first.split_whitespace().nth(1).unwrap_or("/").to_owned();
            let path = path.split('?').next().unwrap_or("/").to_owned();
            let mut s = stream;
            if !online.load(Ordering::Acquire) {
                // The server is "down": the connection closes at once.
                continue;
            }
            match files.get(path.as_str()) {
                Some((ct, body)) => {
                    let _ = write!(
                        s,
                        "HTTP/1.1 200 OK\r\ncontent-type: {ct}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                        body.len()
                    );
                }
                None => {
                    let _ = write!(
                        s,
                        "HTTP/1.1 404 Not Found\r\ncontent-length: 0\r\nconnection: close\r\n\r\n"
                    );
                }
            }
        }
    });
    format!("http://127.0.0.1:{}/", addr.port())
}

fn renderer(storage: &StorageHandle, url: &str) -> (RendererHandle, NetClient) {
    let net = NetClient::launch_in_process(NetConfig::default()).expect("net");
    let launcher = ThreadLauncher {
        transport: Transport::InProcessSerialized,
    };
    spawn_site_renderer_with_storage(
        &launcher,
        &net,
        Some((storage, 1)),
        SiteLock::for_url_str(url),
        RendererOptions {
            system_fonts: false,
            javascript: true,
            logging: false,
        },
        None,
    )
    .map(|r| (r, net))
    .expect("renderer")
}

/// The title of `url` once it is `want` (or what it is after a minute):
/// the workers may answer after the load is reported complete (a second
/// after the load event, see `Document::is_complete`).
fn title_of(storage: &StorageHandle, url: &str, want: &str) -> String {
    let (r, _net) = renderer(storage, url);
    let out = load_blocking(&r, NavigationId(1), url, VIEWPORT, Duration::from_secs(60));
    let deadline = Instant::now() + Duration::from_secs(60);
    let mut title = out.title;
    while title != want {
        let left = deadline.saturating_duration_since(Instant::now());
        match r.recv_timeout(left) {
            Ok(Some(FromRenderer::Title(t))) => title = t,
            Ok(Some(_)) if !left.is_zero() => {}
            _ => break,
        }
    }
    r.shutdown();
    title
}

fn temp_profile(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "rustomium-renderer-workers-{name}-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    dir
}

const WORKER_PAGE: &str = "<!doctype html><title>waiting</title><script>
const t = setInterval(() => {}, 10);
const w = new Worker('w.js');
w.onmessage = (e) => { document.title = e.data; clearInterval(t); };
w.onerror = (e) => { document.title = 'error ' + e.message; clearInterval(t); };
w.postMessage(20);
</script>";

const WORKER_JS: &str = "onmessage = async (e) => {
  const text = await (await fetch('data.txt')).text();
  const db = await new Promise((res, rej) => { const r = indexedDB.open('w', 1); r.onupgradeneeded = () => r.result.createObjectStore('s'); r.onsuccess = () => res(r.result); r.onerror = () => rej(r.error); });
  await new Promise((res) => { const tx = db.transaction('s', 'readwrite'); tx.objectStore('s').put(e.data + 22, 'k'); tx.oncomplete = res; });
  const v = await new Promise((res) => { db.transaction('s').objectStore('s').get('k').onsuccess = (ev) => res(ev.target.result); });
  postMessage('worker ' + text + ' ' + v);
};";

#[test]
fn workers_use_the_renderer_network_and_storage() {
    let online = Arc::new(AtomicBool::new(true));
    let files = HashMap::from([
        ("/", ("text/html", WORKER_PAGE)),
        ("/w.js", ("text/javascript", WORKER_JS)),
        ("/data.txt", ("text/plain", "fetched")),
    ]);
    let url = serve(files, online);
    let dir = temp_profile("worker");
    let storage = StorageHandle::launch_in_process(Config::new(Some(dir.join("Site Storage"))))
        .expect("storage");
    assert_eq!(
        title_of(&storage, &url, "worker fetched 42"),
        "worker fetched 42"
    );
    storage.shutdown();
    let _ = std::fs::remove_dir_all(&dir);
}

const PWA_INDEX: &str = "<!doctype html><title>PWA shell</title><script src=app.js></script>";
const PWA_APP: &str = "
const controlled = !!navigator.serviceWorker.controller;
if (controlled) {
  document.title = 'offline shell from the service worker';
} else {
  const t = setInterval(() => {}, 10);
  navigator.serviceWorker.register('sw.js').then(() => navigator.serviceWorker.ready)
    .then(() => caches.open('shell-v1')).then((c) => c.keys())
    .then((keys) => { document.title = 'installed ' + keys.length; clearInterval(t); })
    .catch((e) => { document.title = 'failed ' + e; clearInterval(t); });
}";
const PWA_SW: &str = "
const SHELL = ['/', '/app.js'];
self.addEventListener('install', (e) => {
  e.waitUntil(caches.open('shell-v1').then((c) => Promise.all(SHELL.map((u) => fetch(u).then((r) => c.put(u, r))))));
});
self.addEventListener('activate', (e) => e.waitUntil(self.clients.claim()));
self.addEventListener('fetch', (e) => {
  e.respondWith(caches.match(e.request).then((r) => r || fetch(e.request)));
});";

#[test]
fn pwa_reload_works_offline_after_the_service_worker_cached_the_shell() {
    let online = Arc::new(AtomicBool::new(true));
    let files = HashMap::from([
        ("/", ("text/html", PWA_INDEX)),
        ("/app.js", ("text/javascript", PWA_APP)),
        ("/sw.js", ("text/javascript", PWA_SW)),
    ]);
    let url = serve(files, online.clone());
    let dir = temp_profile("pwa");
    let storage = StorageHandle::launch_in_process(Config::new(Some(dir.join("Site Storage"))))
        .expect("storage");
    assert_eq!(title_of(&storage, &url, "installed 2"), "installed 2");
    // The server goes down; a new renderer (as after a browser restart)
    // loads the page from the service worker's cache.
    online.store(false, Ordering::Release);
    let offline = "offline shell from the service worker";
    assert_eq!(title_of(&storage, &url, offline), offline);
    storage.shutdown();
    let _ = std::fs::remove_dir_all(&dir);
}

/// A cross-origin server that, like a CDN with `Vary: Origin`, allows only
/// the origin in `allowed` (`Access-Control-Allow-Origin: <that origin>`)
/// and answers every other `Origin` (`null` among them) without the header.
/// Returns its base URL and the `Origin` headers it received.
fn serve_cors(allowed: Arc<Mutex<String>>) -> (String, Arc<Mutex<Vec<String>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let addr = listener.local_addr().expect("addr");
    let seen = Arc::new(Mutex::new(Vec::new()));
    let log = seen.clone();
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let mut reader = BufReader::new(stream.try_clone().expect("clone"));
            let mut line = String::new();
            let _ = reader.read_line(&mut line);
            let mut origin = String::from("(none)");
            loop {
                line.clear();
                if reader.read_line(&mut line).unwrap_or(0) == 0 || line == "\r\n" {
                    break;
                }
                if let Some((k, v)) = line.split_once(':')
                    && k.eq_ignore_ascii_case("origin")
                {
                    origin = v.trim().to_owned();
                }
            }
            log.lock().expect("log").push(origin.clone());
            let acao = if origin == *allowed.lock().expect("allowed") {
                format!("access-control-allow-origin: {origin}\r\n")
            } else {
                String::new()
            };
            let body = "cdn";
            let mut s = stream;
            let _ = write!(
                s,
                "HTTP/1.1 200 OK\r\ncontent-type: text/plain\r\nvary: Origin\r\n{acao}content-length: {}\r\nconnection: close\r\n\r\n{body}",
                body.len()
            );
        }
    });
    (format!("http://127.0.0.1:{}/", addr.port()), seen)
}

/// A worker started from an object URL (a `blob:` URL elsewhere, a
/// `data:` URL in this engine) fetches cross-origin with its creator's
/// origin, so a CDN that allows that origin answers it (the Amazon IVS
/// player of twitch.tv fetches its wasm like this); a worker from a plain
/// `data:` URL has an opaque origin and sends `Origin: null`.
#[test]
fn object_url_workers_fetch_cross_origin_with_the_creator_origin() {
    let allowed = Arc::new(Mutex::new(String::new()));
    let (cdn, seen) = serve_cors(allowed.clone());
    let worker = format!(
        "fetch('{cdn}wasm').then((r) => r.text()).then((t) => postMessage(self.origin + ' ' + t), (e) => postMessage(self.origin + ' ' + e.name))"
    );
    let page = format!(
        "<!doctype html><title>waiting</title><script>
const t = setInterval(() => {{}}, 10);
const out = [];
const done = (what) => (e) => {{ out.push(what + ': ' + e.data); if (out.length === 2) {{ document.title = out.sort().join(' | '); clearInterval(t); }} }};
const src = {worker:?};
new Worker(URL.createObjectURL(new Blob([src], {{ type: 'text/javascript' }}))).onmessage = done('blob');
new Worker('data:text/javascript,' + encodeURIComponent(src)).onmessage = done('data');
</script>"
    );
    let page: &'static str = Box::leak(page.into_boxed_str());
    let url = serve(
        HashMap::from([("/", ("text/html", page))]),
        Arc::new(AtomicBool::new(true)),
    );
    let origin = url.trim_end_matches('/').to_owned();
    *allowed.lock().expect("allowed") = origin.clone();
    let dir = temp_profile("object-url");
    let storage = StorageHandle::launch_in_process(Config::new(Some(dir.join("Site Storage"))))
        .expect("storage");
    let want = format!("blob: {origin} cdn | data: null TypeError");
    assert_eq!(title_of(&storage, &url, &want), want);
    let mut origins = seen.lock().expect("log").clone();
    origins.sort();
    assert_eq!(origins, vec![origin, "null".to_owned()]);
    storage.shutdown();
    let _ = std::fs::remove_dir_all(&dir);
}

/// A service worker that passes requests on (`respondWith(fetch(request))`)
/// does not break the scripts of other sites, whose responses it only sees
/// opaquely; and the scripts of a frame go through the worker too.
#[test]
fn scripts_of_other_sites_work_through_a_service_worker() {
    let online = Arc::new(AtomicBool::new(true));
    let js = "text/javascript";
    let other = serve(
        HashMap::from([("/lib.js", (js, "window.lib = 'lib';"))]),
        online.clone(),
    );
    let page = "<!doctype html><title>waiting</title><script>
const busy = setInterval(() => {}, 10);
onmessage = (e) => { document.title = window.lib + ' ' + e.data; clearInterval(busy); };
const append = (name, o) => document.documentElement.append(Object.assign(document.createElement(name), o));
navigator.serviceWorker.oncontrollerchange = () => append('script', {
  src: 'OTHERlib.js',
  onload: () => append('iframe', { src: 'frame.html' }),
  onerror: () => { document.title = 'the script failed'; },
});
navigator.serviceWorker.register('sw.js');
</script>"
        .replace("OTHER", &other);
    let frame = "<!doctype html><script src='OTHERlib.js'></script><script src='made.js'></script>
<script crossorigin src='OTHERlib.js?cors' onerror='window.refused = true'></script>
<script>parent.postMessage([window.lib, window.made, window.refused].join(' '), '*');</script>"
        .replace("OTHER", &other);
    let url = serve(
        HashMap::from([
            ("/page.html", ("text/html", &*page.leak())),
            ("/frame.html", ("text/html", &*frame.leak())),
            (
                "/sw.js",
                (
                    js,
                    "oninstall = () => skipWaiting();
onactivate = (e) => e.waitUntil(clients.claim());
onfetch = (e) => e.respondWith(e.request.url.endsWith('/made.js')
  ? new Response('window.made = \"made\";', { headers: { 'content-type': 'text/javascript' } })
  : fetch(e.request));",
                ),
            ),
        ]),
        online,
    ) + "page.html";
    let dir = temp_profile("opaque");
    let storage = StorageHandle::launch_in_process(Config::new(Some(dir.join("Site Storage"))))
        .expect("storage");
    let want = "lib lib made true";
    let title = title_of(&storage, &url, want);
    storage.shutdown();
    let _ = std::fs::remove_dir_all(&dir);
    assert_eq!(title, want);
}
