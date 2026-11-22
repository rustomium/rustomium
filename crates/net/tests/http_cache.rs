//! The HTTP cache (RFC 9111) in the network service, against a local HTTP
//! server that counts requests: freshness, validation (304), `Vary`,
//! `no-store`, the Fetch cache modes, partitioning by site, the browser's
//! persistent store behind the memory tier, invalidation and clearing.

use std::collections::HashMap;
use std::convert::Infallible;
use std::net::{SocketAddr, TcpListener};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use bytes::Bytes;
use http_body_util::Full;
use hyper::{Request, Response};
use hyper_util::rt::TokioIo;
use rustomium_ipc::{ThreadLauncher, Transport};
use rustomium_net::{
    CacheMode, CachedResponse, Destination, FetchRequest, HttpCacheStore, NetClient, NetConfig,
    RequestMode, SiteLock,
};

type Resp = Response<Full<Bytes>>;

/// Requests per path, and how many were answered `304`.
#[derive(Default)]
struct Counters {
    hits: Mutex<HashMap<String, usize>>,
    not_modified: AtomicUsize,
    serial: AtomicUsize,
}

impl Counters {
    fn hits(&self, path: &str) -> usize {
        self.hits.lock().unwrap().get(path).copied().unwrap_or(0)
    }
}

fn handle(req: &Request<hyper::body::Incoming>, c: &Counters) -> Resp {
    let path = req.uri().path().to_owned();
    *c.hits.lock().unwrap().entry(path.clone()).or_default() += 1;
    let n = c.serial.fetch_add(1, Ordering::SeqCst);
    let header = |name: &str| {
        req.headers()
            .get(name)
            .map(|v| v.to_str().unwrap_or("").to_owned())
    };
    let b = Response::builder().header("content-type", "text/plain");
    let body = |s: String| Full::new(Bytes::from(s));
    match path.as_str() {
        "/fresh" => b
            .header("cache-control", "max-age=3600")
            .body(body(format!("fresh {n}")))
            .unwrap(),
        "/etag" => {
            if header("if-none-match").as_deref() == Some("\"v1\"") {
                c.not_modified.fetch_add(1, Ordering::SeqCst);
                return Response::builder()
                    .status(304)
                    .header("etag", "\"v1\"")
                    .header("cache-control", "max-age=0")
                    .body(Full::new(Bytes::new()))
                    .unwrap();
            }
            b.header("etag", "\"v1\"")
                .header("cache-control", "max-age=0")
                .body(body(format!("etag body {n}")))
                .unwrap()
        }
        "/last-modified" => {
            let lm = "Sun, 06 Nov 1994 08:49:37 GMT";
            if header("if-modified-since").as_deref() == Some(lm) {
                c.not_modified.fetch_add(1, Ordering::SeqCst);
                return Response::builder()
                    .status(304)
                    .body(Full::new(Bytes::new()))
                    .unwrap();
            }
            // Heuristic freshness needs a recent Date; a no-cache response
            // is stored but always validated.
            b.header("last-modified", lm)
                .header("cache-control", "no-cache")
                .body(body(format!("lm body {n}")))
                .unwrap()
        }
        "/no-store" => b
            .header("cache-control", "no-store, max-age=3600")
            .body(body(format!("no-store {n}")))
            .unwrap(),
        "/stale" => b
            .header("cache-control", "max-age=0")
            .body(body(format!("stale {n}")))
            .unwrap(),
        "/vary" => {
            let lang = header("accept-language").unwrap_or_default();
            b.header("cache-control", "max-age=3600")
                .header("vary", "Accept-Language")
                .body(body(format!("vary {lang} {n}")))
                .unwrap()
        }
        "/post-target" => b
            .header("cache-control", "max-age=3600")
            .body(body(format!("{} {n}", req.method())))
            .unwrap(),
        _ => Response::builder()
            .status(404)
            .body(body("404".into()))
            .unwrap(),
    }
}

fn server() -> (SocketAddr, Arc<Counters>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let addr = listener.local_addr().unwrap();
    let counters = Arc::new(Counters::default());
    let c = counters.clone();
    std::thread::spawn(move || {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async move {
            let listener = tokio::net::TcpListener::from_std(listener).unwrap();
            loop {
                let Ok((stream, _)) = listener.accept().await else {
                    continue;
                };
                let c = c.clone();
                tokio::spawn(async move {
                    let svc = hyper::service::service_fn(move |req| {
                        let r = handle(&req, &c);
                        async move { Ok::<_, Infallible>(r) }
                    });
                    let _ = hyper::server::conn::http1::Builder::new()
                        .serve_connection(TokioIo::new(stream), svc)
                        .await;
                });
            }
        });
    });
    (addr, counters)
}

fn client() -> NetClient {
    NetClient::launch(
        &ThreadLauncher {
            transport: Transport::InProcessSerialized,
        },
        NetConfig {
            use_platform_verifier: false,
            ..NetConfig::default()
        },
    )
    .unwrap()
}

fn cached_client() -> NetClient {
    let c = client();
    c.enable_http_cache(None, 16 * 1024 * 1024);
    c
}

/// A same-origin page request (the browser's own connection keys by the
/// request's origin).
fn get(addr: SocketAddr, path: &str) -> FetchRequest {
    FetchRequest::get(format!("http://{addr}{path}")).with_origin(format!("http://{addr}"))
}

fn body(c: &NetClient, r: FetchRequest) -> String {
    let resp = c.fetch(r).expect("fetch");
    assert_eq!(resp.status, 200, "{}", resp.text());
    resp.text()
}

#[test]
fn fresh_responses_are_reused() {
    let (addr, counters) = server();
    let c = cached_client();
    let a = body(&c, get(addr, "/fresh"));
    let b = body(&c, get(addr, "/fresh"));
    assert_eq!(a, b);
    assert_eq!(counters.hits("/fresh"), 1);
    // Without the cache turned on, nothing is reused.
    let plain = client();
    body(&plain, get(addr, "/fresh"));
    body(&plain, get(addr, "/fresh"));
    assert_eq!(counters.hits("/fresh"), 3);
}

#[test]
fn stale_responses_are_validated_with_etag_and_last_modified() {
    let (addr, counters) = server();
    let c = cached_client();
    let first = body(&c, get(addr, "/etag"));
    let second = body(&c, get(addr, "/etag"));
    // The 304 kept the stored body.
    assert_eq!(first, second);
    assert_eq!(counters.hits("/etag"), 2);
    assert_eq!(counters.not_modified.load(Ordering::SeqCst), 1);

    let first = body(&c, get(addr, "/last-modified"));
    let second = body(&c, get(addr, "/last-modified"));
    assert_eq!(first, second);
    assert_eq!(counters.not_modified.load(Ordering::SeqCst), 2);
}

#[test]
fn no_store_and_vary() {
    let (addr, counters) = server();
    let c = cached_client();
    let a = body(&c, get(addr, "/no-store"));
    let b = body(&c, get(addr, "/no-store"));
    assert_ne!(a, b);
    assert_eq!(counters.hits("/no-store"), 2);

    let en = || get(addr, "/vary").with_header("Accept-Language", "en");
    let de = || get(addr, "/vary").with_header("Accept-Language", "de");
    let e1 = body(&c, en());
    let d1 = body(&c, de());
    assert!(e1.starts_with("vary en") && d1.starts_with("vary de"));
    // The entry now varies on "de": "de" hits, "en" goes to the network.
    assert_eq!(body(&c, de()), d1);
    assert_eq!(counters.hits("/vary"), 2);
    body(&c, en());
    assert_eq!(counters.hits("/vary"), 3);
}

#[test]
fn fetch_cache_modes() {
    let (addr, counters) = server();
    let c = cached_client();
    // no-store: neither reads nor writes.
    body(&c, get(addr, "/fresh").with_cache(CacheMode::NoStore));
    body(&c, get(addr, "/fresh").with_cache(CacheMode::NoStore));
    assert_eq!(counters.hits("/fresh"), 2);
    // reload: always the network, but the result is stored.
    let r = body(&c, get(addr, "/fresh").with_cache(CacheMode::Reload));
    assert_eq!(counters.hits("/fresh"), 3);
    assert_eq!(body(&c, get(addr, "/fresh")), r);
    assert_eq!(counters.hits("/fresh"), 3);
    // no-cache: validates even a fresh response (no validator here: refetch).
    body(&c, get(addr, "/fresh").with_cache(CacheMode::NoCache));
    assert_eq!(counters.hits("/fresh"), 4);
    // force-cache: a stale response is used as is.
    let s = body(&c, get(addr, "/stale"));
    assert_eq!(
        body(&c, get(addr, "/stale").with_cache(CacheMode::ForceCache)),
        s
    );
    assert_eq!(counters.hits("/stale"), 1);
    // only-if-cached (same-origin mode): stored or a network error.
    let only = |path: &str| {
        get(addr, path)
            .with_mode(RequestMode::SameOrigin)
            .with_cache(CacheMode::OnlyIfCached)
    };
    assert_eq!(body(&c, only("/stale")), s);
    assert!(c.fetch(only("/etag")).is_err());
    assert_eq!(counters.hits("/etag"), 0);
    // A request Cache-Control: no-cache revalidates like the no-cache mode.
    body(
        &c,
        get(addr, "/fresh").with_header("Cache-Control", "no-cache"),
    );
    assert_eq!(counters.hits("/fresh"), 5);
}

#[test]
fn cache_is_partitioned_by_top_level_site() {
    let (addr, counters) = server();
    let net = cached_client();
    let url = format!("http://{addr}/fresh");
    let (_, a) = net.connect(SiteLock::Site("http://a.test".into())).unwrap();
    let (_, b) = net.connect(SiteLock::Site("http://b.test".into())).unwrap();
    // Cross-site scripts: opaque responses whose body the page keeps.
    let from = |site: &str| {
        FetchRequest::get(url.clone())
            .with_origin(site)
            .with_destination(Destination::Script)
    };
    let text = |c: &NetClient, r: FetchRequest| c.fetch(r).expect("fetch").text();
    let a1 = text(&a, from("http://a.test"));
    assert!(a1.starts_with("fresh"), "{a1}");
    assert_eq!(text(&a, from("http://a.test")), a1);
    assert_eq!(counters.hits("/fresh"), 1);
    // Another site does not see a.test's entry.
    let b1 = text(&b, from("http://b.test"));
    assert_ne!(a1, b1);
    assert_eq!(counters.hits("/fresh"), 2);
    // Documents with opaque origins do not use the cache.
    let (_, o) = net.connect(SiteLock::Opaque).unwrap();
    text(&o, FetchRequest::get(url.clone()));
    text(&o, FetchRequest::get(url.clone()));
    assert_eq!(counters.hits("/fresh"), 4);
}

#[test]
fn unsafe_methods_invalidate_and_clearing_empties() {
    let (addr, counters) = server();
    let c = cached_client();
    let first = body(&c, get(addr, "/post-target"));
    assert_eq!(body(&c, get(addr, "/post-target")), first);
    body(
        &c,
        get(addr, "/post-target")
            .with_method("POST")
            .with_body(b"x".to_vec()),
    );
    let after = body(&c, get(addr, "/post-target"));
    assert_ne!(after, first);
    assert_eq!(counters.hits("/post-target"), 3);
    c.clear_http_cache(None);
    body(&c, get(addr, "/post-target"));
    assert_eq!(counters.hits("/post-target"), 4);
}

/// The browser's persistent store, in memory for the test.
#[derive(Default)]
struct TestStore {
    map: Mutex<HashMap<String, CachedResponse>>,
}

impl HttpCacheStore for TestStore {
    fn get(&self, key: &str) -> Option<CachedResponse> {
        self.map.lock().unwrap().get(key).cloned()
    }
    fn put(&self, key: &str, entry: CachedResponse) {
        self.map.lock().unwrap().insert(key.to_owned(), entry);
    }
    fn remove(&self, key: &str) {
        self.map.lock().unwrap().remove(key);
    }
}

#[test]
fn persistent_store_survives_a_service_restart() {
    let (addr, counters) = server();
    let store = Arc::new(TestStore::default());
    let first = {
        let c = client();
        c.enable_http_cache(Some(store.clone()), 16 * 1024 * 1024);
        let text = body(&c, get(addr, "/fresh"));
        let deadline = Instant::now() + Duration::from_secs(10);
        while store.map.lock().unwrap().is_empty() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        c.shutdown();
        text
    };
    assert_eq!(store.map.lock().unwrap().len(), 1);
    // A new service (empty memory tier) gets the entry from the store.
    let c = client();
    c.enable_http_cache(Some(store.clone()), 16 * 1024 * 1024);
    assert_eq!(body(&c, get(addr, "/fresh")), first);
    assert_eq!(counters.hits("/fresh"), 1);
    c.shutdown();
}
