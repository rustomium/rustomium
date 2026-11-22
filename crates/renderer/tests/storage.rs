//! Storage through the storage service: a renderer's site-locked storage
//! connection, `localStorage` surviving a restart of the browser's storage
//! service with the same profile, private (in-memory) profiles writing
//! nothing, and IndexedDB across renderer and service.

use std::io::{BufRead, BufReader, Write};
use std::net::TcpListener;
use std::path::PathBuf;
use std::time::Duration;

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

/// Serves `page` for every request; returns the base URL.
fn serve(page: &'static str) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let addr = listener.local_addr().expect("addr");
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let mut reader = BufReader::new(stream.try_clone().expect("clone"));
            let mut line = String::new();
            loop {
                line.clear();
                if reader.read_line(&mut line).unwrap_or(0) == 0 || line == "\r\n" {
                    break;
                }
            }
            let mut s = stream;
            let _ = write!(
                s,
                "HTTP/1.1 200 OK\r\ncontent-type: text/html\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{page}",
                page.len()
            );
        }
    });
    format!("http://127.0.0.1:{}/", addr.port())
}

/// A renderer for `url`'s site (and the network service it uses, which
/// must stay alive as long as the renderer).
fn renderer(storage: &StorageHandle, url: &str, session: u64) -> (RendererHandle, NetClient) {
    let net = NetClient::launch_in_process(NetConfig::default()).expect("net");
    let launcher = ThreadLauncher {
        transport: Transport::InProcessSerialized,
    };
    spawn_site_renderer_with_storage(
        &launcher,
        &net,
        Some((storage, session)),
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
    let (r, _net) = renderer(storage, url, 1);
    let out = load_blocking(&r, NavigationId(1), url, VIEWPORT, Duration::from_secs(60));
    assert!(out.complete, "{url} did not load");
    r.shutdown();
    out.title
}

fn temp_profile(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "rustomium-renderer-storage-{name}-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    dir
}

const PAGE: &str = "<!doctype html><title>?</title><script>
const before = localStorage.getItem('visits');
localStorage.setItem('visits', String(Number(before || 0) + 1));
document.title = 'visits=' + localStorage.getItem('visits');
</script>";

#[test]
fn local_storage_persists_across_restarts() {
    let url = serve(PAGE);
    let dir = temp_profile("persist");
    for expected in ["visits=1", "visits=2"] {
        let storage = StorageHandle::launch_in_process(Config::new(Some(dir.join("Site Storage"))))
            .expect("storage");
        assert_eq!(title_of(&storage, &url), expected);
        storage.shutdown();
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn private_profiles_write_nothing() {
    let url = serve(PAGE);
    let dir = temp_profile("private");
    std::fs::create_dir_all(&dir).expect("dir");
    for _ in 0..2 {
        let storage = StorageHandle::launch_in_process(Config::new(None)).expect("storage");
        // In memory: every start is a fresh profile.
        assert_eq!(title_of(&storage, &url), "visits=1");
        storage.shutdown();
    }
    assert_eq!(std::fs::read_dir(&dir).expect("dir").count(), 0);
    let _ = std::fs::remove_dir_all(&dir);
}

const IDB_PAGE: &str = "<!doctype html><title>?</title><script>
const r = indexedDB.open('db', 1);
r.onupgradeneeded = () => r.result.createObjectStore('s').put({ n: 42 }, 'k');
r.onsuccess = () => {
  r.result.transaction('s').objectStore('s').get('k').onsuccess = (e) => {
    document.title = 'n=' + e.target.result.n;
  };
};
r.onerror = () => { document.title = 'error ' + r.error.name; };
</script>";

#[test]
fn indexeddb_through_the_service() {
    let url = serve(IDB_PAGE);
    let storage = StorageHandle::launch_in_process(Config::new(None)).expect("storage");
    let (r, _net) = renderer(&storage, &url, 1);
    let out = load_blocking(&r, NavigationId(1), &url, VIEWPORT, Duration::from_secs(60));
    let mut title = out.title;
    // The result arrives after the load (storage events wake the renderer).
    let deadline = std::time::Instant::now() + Duration::from_secs(30);
    while !title.starts_with("n=")
        && !title.starts_with("error")
        && std::time::Instant::now() < deadline
    {
        if let Ok(Some(FromRenderer::Title(t))) = r.recv_timeout(Duration::from_millis(200)) {
            title = t;
        }
    }
    assert_eq!(title, "n=42");
    r.shutdown();
    storage.shutdown();
}
