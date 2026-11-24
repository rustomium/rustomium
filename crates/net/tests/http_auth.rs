//! HTTP authentication: credentials the browser stored for an origin and
//! realm answer `401` challenges (Basic and Digest), are sent before the
//! next challenge, stay with their origin, and cannot be set from a
//! renderer connection.

use std::convert::Infallible;
use std::net::{SocketAddr, TcpListener};
use std::sync::{Arc, Mutex};

use bytes::Bytes;
use http_body_util::Full;
use hyper::{Request, Response};
use hyper_util::rt::TokioIo;
use rustomium_net::{FetchRequest, NetClient, NetConfig, SiteLock};

/// The `Authorization` headers the server saw.
type Seen = Arc<Mutex<Vec<String>>>;

fn handle(req: &Request<hyper::body::Incoming>, seen: &Seen) -> Response<Full<Bytes>> {
    let auth = req
        .headers()
        .get("authorization")
        .map(|v| v.to_str().unwrap_or("?").to_owned())
        .unwrap_or_default();
    seen.lock()
        .unwrap()
        .push(format!("{} {auth}", req.uri().path()));
    let ok = match req.uri().path() {
        // user:pw
        "/basic" => auth == "Basic dXNlcjpwdw==",
        "/digest" => auth.starts_with("Digest username=\"user\"") && auth.contains("nonce=\"abc\""),
        _ => true,
    };
    let challenge = if req.uri().path() == "/digest" {
        "Digest realm=\"D\", nonce=\"abc\", qop=\"auth\""
    } else {
        "Basic realm=\"R\""
    };
    if ok {
        Response::new(Full::new(Bytes::from("welcome")))
    } else {
        Response::builder()
            .status(401)
            .header("www-authenticate", challenge)
            .body(Full::new(Bytes::from("denied")))
            .unwrap()
    }
}

fn server(seen: Seen) -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let addr = listener.local_addr().unwrap();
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
                let seen = seen.clone();
                tokio::spawn(async move {
                    let svc = hyper::service::service_fn(move |req| {
                        let seen = seen.clone();
                        async move { Ok::<_, Infallible>(handle(&req, &seen)) }
                    });
                    let _ = hyper::server::conn::http1::Builder::new()
                        .serve_connection(TokioIo::new(stream), svc)
                        .await;
                });
            }
        });
    });
    addr
}

#[test]
fn stored_credentials_answer_challenges() {
    let seen: Seen = Arc::default();
    let addr = server(seen.clone());
    let origin = format!("http://{addr}");
    let net = NetClient::launch_in_process(NetConfig::default()).unwrap();
    // Without credentials the 401 comes through.
    let r = net
        .fetch(FetchRequest::navigate(format!("{origin}/basic")))
        .unwrap();
    assert_eq!(r.status, 401);
    // The browser stores what the user typed: the request is answered.
    net.set_http_auth(&origin, "R", "user", "pw");
    let r = net
        .fetch(FetchRequest::navigate(format!("{origin}/basic")))
        .unwrap();
    assert_eq!((r.status, r.text().as_str()), (200, "welcome"));
    // Now sent right away (one request, no 401 first).
    seen.lock().unwrap().clear();
    let r = net
        .fetch(FetchRequest::get(format!("{origin}/basic")))
        .unwrap();
    assert_eq!(r.status, 200);
    assert_eq!(seen.lock().unwrap().len(), 1, "{:?}", seen.lock().unwrap());

    // A renderer connection of that site uses them for its requests ...
    let lock = SiteLock::for_url_str(&origin);
    let (_, renderer) = net.connect(lock).unwrap();
    let r = renderer
        .fetch(FetchRequest::navigate(format!("{origin}/basic")))
        .unwrap();
    assert_eq!(r.status, 200);

    // ... but other origins never get them.
    let other = format!("http://localhost:{}", addr.port());
    seen.lock().unwrap().clear();
    let r = net
        .fetch(FetchRequest::get(format!("{other}/basic")))
        .unwrap();
    assert_eq!(r.status, 401);
    assert!(
        seen.lock().unwrap().iter().all(|s| s.ends_with(' ')),
        "credentials leaked: {:?}",
        seen.lock().unwrap()
    );

    // Digest.
    net.set_http_auth(&origin, "D", "user", "pw");
    let r = net
        .fetch(FetchRequest::get(format!("{origin}/digest")))
        .unwrap();
    assert_eq!(r.status, 200);

    // Cleared (clearing browsing data): challenged again.
    net.clear_http_auth();
    let r = net
        .fetch(FetchRequest::get(format!("{origin}/basic")))
        .unwrap();
    assert_eq!(r.status, 401);
}
