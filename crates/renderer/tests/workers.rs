//! Workers and service workers in a real renderer: worker scripts and
//! `fetch()` through the renderer's network connection, IndexedDB in a
//! worker through the storage service, and a PWA whose service worker
//! caches its shell so that a reload works offline (a new renderer with the
//! same profile, the server down).

use std::collections::HashMap;
use std::io::{BufRead, BufReader, Write};
use std::net::TcpListener;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use rustomium_ipc::{ThreadLauncher, Transport};
use rustomium_net::{NetClient, NetConfig, SiteLock};
use rustomium_renderer::{
    NavigationId, RendererHandle, RendererOptions, Viewport, load_blocking,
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

fn title_of(storage: &StorageHandle, url: &str) -> String {
    let (r, _net) = renderer(storage, url);
    let out = load_blocking(&r, NavigationId(1), url, VIEWPORT, Duration::from_secs(60));
    r.shutdown();
    out.title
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
    assert_eq!(title_of(&storage, &url), "worker fetched 42");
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
    assert_eq!(title_of(&storage, &url), "installed 2");
    // The server goes down; a new renderer (as after a browser restart)
    // loads the page from the service worker's cache.
    online.store(false, Ordering::Release);
    assert_eq!(
        title_of(&storage, &url),
        "offline shell from the service worker"
    );
    storage.shutdown();
    let _ = std::fs::remove_dir_all(&dir);
}
