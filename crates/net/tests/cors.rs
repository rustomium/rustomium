//! The CORS protocol enforced by the network service, against a local HTTP
//! server. `127.0.0.1` and `localhost` are different origins of the same
//! server; requests claim the origin `http://app.test`.

use std::convert::Infallible;
use std::net::{SocketAddr, TcpListener};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use bytes::Bytes;
use http_body_util::Full;
use hyper::{Request, Response};
use hyper_util::rt::TokioIo;
use rustomium_ipc::{ThreadLauncher, Transport};
use rustomium_net::{
    CredentialsMode, Destination, FetchRequest, NetClient, NetConfig, NetError, RequestMode,
    ResponseType,
};

type Resp = Response<Full<Bytes>>;

const ORIGIN: &str = "http://app.test";

#[derive(Default)]
struct Counters {
    preflights: AtomicUsize,
}

fn handle(req: &Request<hyper::body::Incoming>, port: u16, counters: &Counters) -> Resp {
    let origin = req
        .headers()
        .get("origin")
        .map(|o| o.to_str().unwrap_or("?").to_owned())
        .unwrap_or_else(|| "(none)".into());
    let cookie = req
        .headers()
        .get("cookie")
        .map(|c| c.to_str().unwrap_or("").to_owned())
        .unwrap_or_default();
    let options = req.method() == hyper::Method::OPTIONS;
    let b = Response::builder().header("content-type", "text/plain");
    let body = |s: String| Full::new(Bytes::from(s));
    match req.uri().path() {
        "/plain" => b.body(body(format!("plain origin={origin}"))).unwrap(),
        "/metadata" => b
            .header("access-control-allow-origin", "*")
            .header("access-control-allow-headers", "X-Token")
            .body(body(metadata(req)))
            .unwrap(),
        "/to-metadata" => Response::builder()
            .status(302)
            .header("access-control-allow-origin", "*")
            .header("location", format!("http://localhost:{port}/metadata"))
            .body(Full::new(Bytes::new()))
            .unwrap(),
        "/star" => b
            .header("access-control-allow-origin", "*")
            .header("access-control-expose-headers", "X-Exposed")
            .header("x-exposed", "yes")
            .header("x-secret", "no")
            .body(body(format!("star origin={origin}")))
            .unwrap(),
        "/cred" => b
            .header("access-control-allow-origin", origin.clone())
            .header("access-control-allow-credentials", "true")
            .header("set-cookie", "sid=1; Path=/")
            .body(body(format!("cred cookie={cookie}")))
            .unwrap(),
        "/api" if options => {
            counters.preflights.fetch_add(1, Ordering::SeqCst);
            let r = req.headers();
            let ok = r
                .get("access-control-request-method")
                .is_some_and(|m| m == "PUT")
                && r.get("access-control-request-headers")
                    .is_some_and(|h| h == "x-token")
                && r.get("cookie").is_none();
            let b = Response::builder().status(if ok { 204 } else { 400 });
            b.header("access-control-allow-origin", origin)
                .header("access-control-allow-methods", "PUT, DELETE")
                .header("access-control-allow-headers", "X-Token")
                .header("access-control-max-age", "600")
                .body(Full::new(Bytes::new()))
                .unwrap()
        }
        "/api" => b
            .header("access-control-allow-origin", origin.clone())
            .body(body(format!("{} ok origin={origin}", req.method())))
            .unwrap(),
        "/deny" if options => Response::builder()
            .status(204)
            .header("access-control-allow-origin", "*")
            .body(Full::new(Bytes::new()))
            .unwrap(),
        "/deny" => b.body(body("should not be reached".into())).unwrap(),
        "/to-plain" => Response::builder()
            .status(302)
            .header("access-control-allow-origin", "*")
            .header("location", format!("http://localhost:{port}/plain"))
            .body(Full::new(Bytes::new()))
            .unwrap(),
        "/to-star" => Response::builder()
            .status(302)
            .header("access-control-allow-origin", "*")
            .header("location", format!("http://localhost:{port}/star"))
            .body(Full::new(Bytes::new()))
            .unwrap(),
        "/to-star-no-acao" => Response::builder()
            .status(302)
            .header("location", format!("http://localhost:{port}/star"))
            .body(Full::new(Bytes::new()))
            .unwrap(),
        "/gzip-star" => {
            use std::io::Write;
            let mut e = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
            let _ = e.write_all(b"compressed cors body");
            Response::builder()
                .header("access-control-allow-origin", "*")
                .header("content-encoding", "gzip")
                .body(Full::new(Bytes::from(e.finish().unwrap_or_default())))
                .unwrap()
        }
        // The error page scripts.kataweb.it answers for a script URL.
        "/error-page.js" => Response::builder()
            .header("content-type", "text/html; charset=utf-8")
            .body(body(
                "

<?xml version=\"1.0\" encoding=\"utf-8\"?>
<!DOCTYPE html>
<html><body><h1>Error 200 OK</h1></body></html>"
                    .into(),
            ))
            .unwrap(),
        "/mislabelled.js" => Response::builder()
            .header("content-type", "text/html")
            .body(body(format!("window.loaded = '{}';", "x".repeat(2000))))
            .unwrap(),
        "/nosniff.js" => Response::builder()
            .header("content-type", "text/plain")
            .header("x-content-type-options", "nosniff")
            .body(body("window.loaded = 1;".into()))
            .unwrap(),
        "/nosniff-ok.js" => Response::builder()
            .header("content-type", "application/javascript")
            .header("x-content-type-options", "nosniff")
            .body(body("window.loaded = 1;".into()))
            .unwrap(),
        "/html" => Response::builder()
            .header("content-type", "text/html")
            .body(body("<p>secret</p>".into()))
            .unwrap(),
        _ => Response::builder()
            .status(404)
            .body(body("404".into()))
            .unwrap(),
    }
}

/// The request's `Sec-Fetch-*` headers.
fn metadata(req: &Request<hyper::body::Incoming>) -> String {
    ["site", "mode", "user", "dest"]
        .map(|k| {
            let v = req.headers().get(format!("sec-fetch-{k}"));
            v.map_or("-", |v| v.to_str().unwrap_or("?")).to_owned()
        })
        .join(" ")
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
                        let r = handle(&req, addr.port(), &c);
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

fn cors(url: String) -> FetchRequest {
    FetchRequest::get(url)
        .with_mode(RequestMode::Cors)
        .with_origin(ORIGIN)
        .with_credentials(CredentialsMode::SameOrigin)
}

fn is_cors_error(r: &Result<rustomium_net::Response, NetError>) -> bool {
    matches!(r, Err(NetError::Cors(_)))
}

#[test]
fn simple_requests_are_checked_and_filtered() {
    let (addr, _) = server();
    let c = client();
    let r = c.fetch(cors(format!("http://{addr}/plain")));
    assert!(is_cors_error(&r), "{r:?}");

    let r = c
        .fetch(cors(format!("http://{addr}/star")))
        .expect("allowed");
    assert_eq!(r.response_type, ResponseType::Cors);
    assert_eq!(r.text(), format!("star origin={ORIGIN}"));
    assert_eq!(r.headers.get("x-exposed").as_deref(), Some("yes"));
    assert_eq!(r.headers.get("x-secret"), None);
    assert_eq!(r.headers.get("content-type").as_deref(), Some("text/plain"));
    assert_eq!(r.headers.get("access-control-allow-origin"), None);
    // Content decoding still applies although Content-Encoding is hidden.
    let r = c
        .fetch(cors(format!("http://{addr}/gzip-star")))
        .expect("allowed");
    assert_eq!(r.text(), "compressed cors body");
    assert_eq!(r.headers.get("content-encoding"), None);
}

/// `Sec-Fetch-*` on the way through redirects; a page's own are refused.
#[test]
fn requests_say_where_they_come_from() {
    let (addr, _) = server();
    let c = client();
    let (here, hop) = (
        format!("http://{addr}/metadata"),
        format!("http://{addr}/to-metadata"),
    );
    let text = |r: FetchRequest| c.fetch(r).expect("allowed").text();
    assert_eq!(
        text(FetchRequest::navigate(&*hop)),
        "none navigate ?1 document"
    );
    assert_eq!(text(cors(here.clone())), "cross-site cors - empty");
    let own = |url: &str| cors(url.to_owned()).with_origin(format!("http://{addr}"));
    assert_eq!(text(own(&here)), "same-origin cors - empty");
    assert_eq!(text(own(&hop)), "cross-site cors - empty");
    let script = own(&here)
        .with_mode(RequestMode::NoCors)
        .with_destination(Destination::Script);
    assert_eq!(text(script), "same-origin no-cors - script");
    let forged = own(&here).with_header("Sec-Fetch-Site", "none");
    assert!(c.fetch(forged).is_err());
}

#[test]
fn preflights_are_sent_checked_and_cached() {
    let (addr, counters) = server();
    let c = client();
    let put = || {
        cors(format!("http://{addr}/api"))
            .with_method("PUT")
            .with_header("X-Token", "1")
            .with_body(b"x".to_vec())
    };
    let r = c.fetch(put()).expect("preflight passes");
    assert_eq!(r.text(), format!("PUT ok origin={ORIGIN}"));
    assert_eq!(counters.preflights.load(Ordering::SeqCst), 1);
    // Answered from the preflight cache.
    c.fetch(put()).expect("cached");
    assert_eq!(counters.preflights.load(Ordering::SeqCst), 1);
    // A header the preflight did not allow needs a new preflight, which fails.
    let r = c.fetch(put().with_header("X-Other", "1"));
    assert!(is_cors_error(&r), "{r:?}");
    assert_eq!(counters.preflights.load(Ordering::SeqCst), 2);
    // Methods not listed are refused before the request is sent.
    let r = c.fetch(cors(format!("http://{addr}/deny")).with_method("PATCH"));
    assert!(is_cors_error(&r), "{r:?}");
}

#[test]
fn credentials_need_explicit_permission() {
    let (addr, _) = server();
    let c = client();
    let star = cors(format!("http://{addr}/star")).with_credentials(CredentialsMode::Include);
    assert!(is_cors_error(&c.fetch(star)));
    let cred = || cors(format!("http://{addr}/cred")).with_credentials(CredentialsMode::Include);
    c.fetch(cred()).expect("allowed");
    let r = c.fetch(cred()).expect("allowed");
    assert_eq!(r.text(), "cred cookie=sid=1");
    assert_eq!(r.headers.get("set-cookie"), None);
    // Credentials mode same-origin sends no cookies cross-origin.
    let r = c
        .fetch(cors(format!("http://{addr}/cred")))
        .expect("allowed");
    assert_eq!(r.text(), "cred cookie=");
}

#[test]
fn redirects_are_checked_on_every_hop() {
    let (addr, _) = server();
    let c = client();
    // Allowed redirect to a target without CORS headers.
    let r = c.fetch(cors(format!("http://{addr}/to-plain")));
    assert!(is_cors_error(&r), "{r:?}");
    // The redirect itself must pass the CORS check.
    let r = c.fetch(cors(format!("http://{addr}/to-star-no-acao")));
    assert!(is_cors_error(&r), "{r:?}");
    // A cross-origin redirect taints the origin: `Origin: null`.
    let r = c
        .fetch(cors(format!("http://{addr}/to-star")))
        .expect("allowed");
    assert_eq!(r.text(), "star origin=null");
    assert!(r.redirected());
}

#[test]
fn request_modes() {
    let (addr, _) = server();
    let c = client();
    // same-origin mode rejects cross-origin URLs.
    let r = c.fetch(
        FetchRequest::get(format!("http://{addr}/star"))
            .with_mode(RequestMode::SameOrigin)
            .with_origin(ORIGIN),
    );
    assert!(is_cors_error(&r), "{r:?}");
    // ... but allows same-origin ones (no Origin header for GET).
    let r = c
        .fetch(
            FetchRequest::get(format!("http://{addr}/plain"))
                .with_mode(RequestMode::SameOrigin)
                .with_origin(format!("http://{addr}")),
        )
        .expect("same-origin");
    assert_eq!(r.response_type, ResponseType::Basic);
    assert_eq!(r.text(), "plain origin=(none)");

    // no-cors fetch(): an opaque response without status, headers or body.
    let r = c
        .fetch(
            FetchRequest::get(format!("http://{addr}/plain"))
                .with_mode(RequestMode::NoCors)
                .with_origin(ORIGIN),
        )
        .expect("opaque");
    assert_eq!(r.response_type, ResponseType::Opaque);
    assert_eq!((r.status, r.body.len(), r.headers.len()), (0, 0, 0));
    // An image keeps its body (the renderer decodes it) unless it is HTML.
    let img = |path: &str| {
        FetchRequest::get(format!("http://{addr}{path}"))
            .with_destination(Destination::Image)
            .with_origin(ORIGIN)
    };
    let r = c.fetch(img("/plain")).expect("opaque image");
    assert_eq!((r.response_type, r.status), (ResponseType::Opaque, 200));
    assert!(!r.body.is_empty());
    let r = c.fetch(img("/html")).expect("blocked image");
    assert_eq!((r.status, r.body.len()), (0, 0));
    // no-cors only allows safelisted methods (rejected by validation).
    let r = c.fetch(
        FetchRequest::get(format!("http://{addr}/plain"))
            .with_method("PUT")
            .with_origin(ORIGIN),
    );
    assert!(matches!(r, Err(NetError::InvalidRequest(_))), "{r:?}");
    // CORS requests must state an origin.
    let r = c.fetch(FetchRequest::get(format!("http://{addr}/star")).with_mode(RequestMode::Cors));
    assert!(matches!(r, Err(NetError::InvalidRequest(_))), "{r:?}");
    // data: URLs are fine in every mode.
    let r = c.fetch(cors("data:,hi".into())).expect("data");
    assert_eq!(r.text(), "hi");
}

#[test]
fn opaque_response_blocking_of_scripts() {
    let (addr, _) = server();
    let c = client();
    let script = |path: &str| {
        FetchRequest::get(format!("http://{addr}{path}"))
            .with_destination(Destination::Script)
            .with_origin(ORIGIN)
    };
    let blocked =
        |r: &Result<rustomium_net::Response, NetError>| matches!(r, Err(NetError::Blocked(_)));
    // A cross-origin HTML document as a script is a network error (Chrome:
    // ERR_BLOCKED_BY_ORB and an `error` event), not a SyntaxError.
    let r = c.fetch(script("/error-page.js"));
    assert!(blocked(&r), "{r:?}");
    let r = c.fetch(script("/html"));
    assert!(blocked(&r), "{r:?}");
    // JavaScript served as HTML runs (sniffing finds no document), past
    // the sniffing window too.
    let r = c.fetch(script("/mislabelled.js")).expect("allowed");
    assert_eq!((r.response_type, r.status), (ResponseType::Opaque, 200));
    assert_eq!(r.body.len(), "window.loaded = '';".len() + 2000);
    // Plain text that is not a document is allowed.
    let r = c.fetch(script("/plain")).expect("allowed");
    assert_eq!(r.text(), "plain origin=(none)");
    // nosniff needs a JavaScript MIME type, same-origin too.
    let r = c.fetch(script("/nosniff.js"));
    assert!(blocked(&r), "{r:?}");
    let same = FetchRequest::get(format!("http://{addr}/nosniff.js"))
        .with_destination(Destination::Script)
        .with_origin(format!("http://{addr}"));
    let r = c.fetch(same);
    assert!(blocked(&r), "{r:?}");
    c.fetch(script("/nosniff-ok.js")).expect("allowed");
    // Same-origin documents are not opaque: no ORB.
    let same = FetchRequest::get(format!("http://{addr}/error-page.js"))
        .with_destination(Destination::Script)
        .with_origin(format!("http://{addr}"));
    c.fetch(same).expect("same-origin");
}
