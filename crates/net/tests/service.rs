//! End-to-end tests of the network service against local servers (plain
//! HTTP/1.1, and HTTPS with HTTP/2 via ALPN using a test CA generated with
//! rcgen). Nothing here touches the internet.

use std::convert::Infallible;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener};
use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use http_body_util::{BodyExt, Full};
use hyper::{Request, Response};
use hyper_util::rt::{TokioExecutor, TokioIo};
use rustomium_ipc::{ProcessKind, ProcessLauncher, ThreadLauncher, Transport};
use rustomium_net::{
    CredentialsMode, Destination, FetchEvent, FetchRequest, FromNetwork, NetClient, NetConfig,
    NetError, RedirectMode, RequestId, ToNetwork, network_service_main,
};

type Resp = Response<Full<Bytes>>;

fn text(status: u16, body: impl Into<Bytes>) -> Resp {
    Response::builder()
        .status(status)
        .header("content-type", "text/plain")
        .body(Full::new(body.into()))
        .unwrap()
}

fn redirect(status: u16, location: &str) -> Resp {
    Response::builder()
        .status(status)
        .header("location", location)
        .body(Full::new(Bytes::new()))
        .unwrap()
}

fn encoded(encoding: &str, body: Vec<u8>) -> Resp {
    Response::builder()
        .header("content-encoding", encoding)
        .body(Full::new(Bytes::from(body)))
        .unwrap()
}

fn gzip(data: &[u8]) -> Vec<u8> {
    let mut e = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
    e.write_all(data).unwrap();
    e.finish().unwrap()
}

async fn handle(req: Request<hyper::body::Incoming>) -> Result<Resp, Infallible> {
    let path = req.uri().path().to_owned();
    let method = req.method().to_string();
    let headers: String = req
        .headers()
        .iter()
        .map(|(n, v)| format!("{n}: {}\n", v.to_str().unwrap_or("?")))
        .collect();
    let cookie = req
        .headers()
        .get("cookie")
        .map(|c| c.to_str().unwrap_or("").to_owned())
        .unwrap_or_default();
    let body = req
        .into_body()
        .collect()
        .await
        .map(|b| b.to_bytes())
        .unwrap_or_default();
    let resp = match path.as_str() {
        "/hello" => text(200, "hello world"),
        "/headers" => text(200, headers),
        "/echo" => text(200, format!("{method} {}", String::from_utf8_lossy(&body))),
        "/loop" => redirect(302, "/loop"),
        "/to-hello" => redirect(301, "/hello"),
        "/post-302" => redirect(302, "/echo"),
        "/post-307" => redirect(307, "/echo"),
        "/to-data" => redirect(302, "data:,x"),
        "/gzip" => encoded("gzip", gzip(b"compressed hello")),
        "/bad-gzip" => encoded("gzip", b"\x1f\x8b\x08\x00garbage-garbage-garbage".to_vec()),
        "/large" => text(200, vec![b'x'; 1 << 20]),
        "/bomb" => encoded("gzip", gzip(&vec![0u8; 8 << 20])),
        "/set-cookie" => Response::builder()
            .header("set-cookie", "session=abc; Path=/; HttpOnly")
            .header("set-cookie", "theme=dark; Max-Age=3600")
            .body(Full::new(Bytes::from_static(b"ok")))
            .unwrap(),
        "/cookies" => text(200, cookie),
        "/slow" => {
            tokio::time::sleep(Duration::from_secs(10)).await;
            text(200, "late")
        }
        "/no-content" => text(204, ""),
        p if p.starts_with("/redirect/") => {
            let n: u32 = p["/redirect/".len()..].parse().unwrap_or(0);
            if n == 0 {
                text(200, "done")
            } else {
                redirect(302, &format!("/redirect/{}", n - 1))
            }
        }
        _ => text(404, "not found"),
    };
    Ok(resp)
}

/// A plain HTTP/1.1 server on a background thread.
fn http_server() -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let addr = listener.local_addr().unwrap();
    std::thread::spawn(move || {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async move {
            let listener = tokio::net::TcpListener::from_std(listener).unwrap();
            loop {
                let Ok((stream, _)) = listener.accept().await else {
                    continue;
                };
                tokio::spawn(async move {
                    let _ = hyper::server::conn::http1::Builder::new()
                        .serve_connection(TokioIo::new(stream), hyper::service::service_fn(handle))
                        .await;
                });
            }
        });
    });
    addr
}

/// Generates a test CA and a `localhost` certificate signed by it.
/// Returns (CA certificate DER, server config).
fn test_tls() -> (Vec<u8>, Arc<rustls::ServerConfig>) {
    use rcgen::{
        BasicConstraints, CertificateParams, DnType, IsCa, Issuer, KeyPair, KeyUsagePurpose,
    };
    let ca_key = KeyPair::generate().unwrap();
    let mut ca_params = CertificateParams::new(Vec::<String>::new()).unwrap();
    ca_params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    ca_params.key_usages = vec![KeyUsagePurpose::KeyCertSign, KeyUsagePurpose::CrlSign];
    ca_params
        .distinguished_name
        .push(DnType::CommonName, "rustOmium Test CA");
    let ca_cert = ca_params.self_signed(&ca_key).unwrap();
    let issuer = Issuer::new(ca_params, ca_key);
    let leaf_key = KeyPair::generate().unwrap();
    let mut leaf_params = CertificateParams::new(vec!["localhost".to_owned()]).unwrap();
    leaf_params
        .distinguished_name
        .push(DnType::CommonName, "localhost");
    let leaf = leaf_params.signed_by(&leaf_key, &issuer).unwrap();

    let key = rustls::pki_types::PrivateKeyDer::Pkcs8(leaf_key.serialize_der().into());
    // The ring provider is deprecated in rustls 0.23.48 (no post-quantum
    // key exchange); it is what the client uses (http::tls_config).
    #[allow(deprecated)]
    let mut config = rustls::ServerConfig::builder_with_provider(Arc::new(
        rustls::crypto::ring::default_provider(),
    ))
    .with_safe_default_protocol_versions()
    .unwrap()
    .with_no_client_auth()
    .with_single_cert(vec![leaf.der().clone()], key)
    .unwrap();
    config.alpn_protocols = vec![b"h2".to_vec(), b"http/1.1".to_vec()];
    (ca_cert.der().to_vec(), Arc::new(config))
}

/// An HTTPS server (HTTP/1.1 and HTTP/2) on a background thread.
fn https_server(config: Arc<rustls::ServerConfig>) -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let addr = listener.local_addr().unwrap();
    std::thread::spawn(move || {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async move {
            let listener = tokio::net::TcpListener::from_std(listener).unwrap();
            let acceptor = tokio_rustls::TlsAcceptor::from(config);
            loop {
                let Ok((stream, _)) = listener.accept().await else {
                    continue;
                };
                let acceptor = acceptor.clone();
                tokio::spawn(async move {
                    let Ok(tls) = acceptor.accept(stream).await else {
                        return;
                    };
                    let _ = hyper_util::server::conn::auto::Builder::new(TokioExecutor::new())
                        .serve_connection(TokioIo::new(tls), hyper::service::service_fn(handle))
                        .await;
                });
            }
        });
    });
    addr
}

/// A server that answers every connection with fixed raw bytes.
fn raw_server(response: &'static [u8]) -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { continue };
            let mut buf = [0u8; 4096];
            let _ = stream.read(&mut buf);
            let _ = stream.write_all(response);
        }
    });
    addr
}

fn test_config() -> NetConfig {
    NetConfig {
        use_platform_verifier: false,
        ..NetConfig::default()
    }
}

fn client() -> NetClient {
    NetClient::launch(
        &ThreadLauncher {
            transport: Transport::InProcessSerialized,
        },
        test_config(),
    )
    .unwrap()
}

#[test]
fn plain_http_get_with_default_headers() {
    let addr = http_server();
    let client = client();
    let r = client
        .fetch(FetchRequest::get(format!("http://{addr}/hello")))
        .unwrap();
    assert_eq!(r.status, 200);
    assert_eq!(r.status_text, "OK");
    assert_eq!(r.http_version, "HTTP/1.1");
    assert_eq!(r.text(), "hello world");
    assert_eq!(r.mime_type().unwrap().essence(), "text/plain");
    assert!(!r.redirected());

    let r = client
        .fetch(FetchRequest::navigate(format!("http://{addr}/headers")).with_header("X-Test", "1"))
        .unwrap();
    let h = r.text();
    assert!(
        h.contains(&format!(
            "user-agent: {}",
            rustomium_net::default_user_agent()
        )),
        "{h}"
    );
    assert!(h.contains("accept: text/html,application/xhtml+xml"), "{h}");
    assert!(h.contains("accept-language: en-US"), "{h}");
    assert!(
        h.contains("accept-encoding: gzip, deflate, br, zstd"),
        "{h}"
    );
    assert!(h.contains("x-test: 1"), "{h}");
    assert!(h.contains(&format!("host: {addr}")), "{h}");
    // The low-entropy client hints (a loopback host is potentially
    // trustworthy), consistent with the user agent.
    let brands =
        rustomium_base::client_hints::brands(&rustomium_net::default_user_agent(), false).unwrap();
    assert!(
        h.contains(&format!(
            "sec-ch-ua: {}",
            rustomium_base::client_hints::header_value(&brands)
        )),
        "{h}"
    );
    assert!(h.contains("sec-ch-ua-mobile: ?0"), "{h}");
    assert!(
        h.contains(&format!(
            "sec-ch-ua-platform: \"{}\"",
            rustomium_base::client_hints::platform()
        )),
        "{h}"
    );

    let r = client
        .fetch(FetchRequest::get(format!("http://{addr}/missing")))
        .unwrap();
    assert_eq!(r.status, 404);
    assert!(!r.ok());
    let r = client
        .fetch(FetchRequest::get(format!("http://{addr}/no-content")))
        .unwrap();
    assert_eq!((r.status, r.body.len()), (204, 0));
}

#[test]
fn https_with_http2_and_test_root() {
    let (ca, server_config) = test_tls();
    let addr = https_server(server_config);
    let url = format!("https://localhost:{}/hello", addr.port());

    let client = NetClient::launch_in_process(NetConfig {
        extra_root_certificates: vec![ca],
        ..test_config()
    })
    .unwrap();
    let r = client.fetch(FetchRequest::get(&url)).unwrap();
    assert_eq!(r.status, 200);
    assert_eq!(r.http_version, "HTTP/2");
    assert_eq!(r.text(), "hello world");
    let r = client
        .fetch(FetchRequest::get(format!(
            "https://localhost:{}/gzip",
            addr.port()
        )))
        .unwrap();
    assert_eq!(r.text(), "compressed hello");

    // Without the test root the certificate is rejected.
    let untrusting = NetClient::launch_in_process(test_config()).unwrap();
    let err = untrusting.fetch(FetchRequest::get(&url)).unwrap_err();
    assert!(matches!(err, NetError::Tls(_)), "{err:?}");
}

#[test]
fn redirects() {
    let addr = http_server();
    let client = client();
    let base = format!("http://{addr}");

    let r = client
        .fetch(FetchRequest::get(format!("{base}/to-hello#frag")))
        .unwrap();
    assert_eq!(r.text(), "hello world");
    assert!(r.redirected());
    // The fragment is carried over to the redirect target.
    assert_eq!(r.url, format!("{base}/hello#frag"));
    assert_eq!(r.url_list.len(), 2);

    let r = client
        .fetch(FetchRequest::get(format!("{base}/redirect/20")))
        .unwrap();
    assert_eq!((r.text().as_str(), r.url_list.len()), ("done", 21));
    let err = client
        .fetch(FetchRequest::get(format!("{base}/redirect/21")))
        .unwrap_err();
    assert_eq!(err, NetError::TooManyRedirects);
    assert_eq!(
        client
            .fetch(FetchRequest::get(format!("{base}/loop")))
            .unwrap_err(),
        NetError::TooManyRedirects
    );

    // 302 turns POST into GET without a body; 307 keeps both.
    let post = |path: &str| {
        FetchRequest::get(format!("{base}{path}"))
            .with_method("POST")
            .with_body(b"payload".to_vec())
            .with_header("Content-Type", "text/plain")
    };
    assert_eq!(client.fetch(post("/post-302")).unwrap().text(), "GET ");
    assert_eq!(
        client.fetch(post("/post-307")).unwrap().text(),
        "POST payload"
    );

    let err = client
        .fetch(FetchRequest::get(format!("{base}/to-hello")).with_redirect(RedirectMode::Error))
        .unwrap_err();
    assert_eq!(err, NetError::RedirectNotAllowed);
    let r = client
        .fetch(FetchRequest::get(format!("{base}/to-hello")).with_redirect(RedirectMode::Manual))
        .unwrap();
    assert_eq!(r.status, 301);
    assert!(r.headers.get("location").is_some());

    // Redirects to non-HTTP(S) schemes are network errors.
    assert!(
        client
            .fetch(FetchRequest::get(format!("{base}/to-data")))
            .is_err()
    );
}

#[test]
fn content_decoding_and_limits() {
    let addr = http_server();
    let client = NetClient::launch_in_process(NetConfig {
        max_body_size: 2 << 20,
        ..test_config()
    })
    .unwrap();
    let base = format!("http://{addr}");
    assert_eq!(
        client
            .fetch(FetchRequest::get(format!("{base}/gzip")))
            .unwrap()
            .text(),
        "compressed hello"
    );
    assert!(matches!(
        client.fetch(FetchRequest::get(format!("{base}/bad-gzip"))),
        Err(NetError::Decoding(_))
    ));
    assert_eq!(
        client
            .fetch(FetchRequest::get(format!("{base}/bomb")))
            .unwrap_err(),
        NetError::BodyTooLarge
    );

    let small = NetClient::launch_in_process(NetConfig {
        max_body_size: 64 * 1024,
        ..test_config()
    })
    .unwrap();
    assert_eq!(
        small
            .fetch(FetchRequest::get(format!("{base}/large")))
            .unwrap_err(),
        NetError::BodyTooLarge
    );
}

#[test]
fn streaming_events() {
    let addr = http_server();
    let client = client();
    let mut handle = client.start(FetchRequest::get(format!("http://{addr}/large")));
    let mut total = 0;
    let mut saw_head = false;
    loop {
        match handle.blocking_next_event().unwrap() {
            FetchEvent::Head(head) => {
                assert_eq!(head.status, 200);
                saw_head = true;
            }
            FetchEvent::Body(chunk) => {
                assert!(saw_head);
                total += chunk.len();
            }
            FetchEvent::Timing(t) => {
                assert_eq!(t.decoded_size, 1 << 20);
                assert!(t.start <= t.request_start && t.request_start <= t.response_start);
                assert!(t.response_start <= t.response_end);
            }
            FetchEvent::Done => break,
            FetchEvent::Failed(e) => panic!("{e}"),
        }
    }
    assert_eq!(total, 1 << 20);
    assert!(handle.blocking_next_event().is_none());
}

#[test]
fn async_client() {
    let addr = http_server();
    let client = client();
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let r = rt
        .block_on(client.fetch_async(FetchRequest::get(format!("http://{addr}/hello"))))
        .unwrap();
    assert_eq!(r.text(), "hello world");
}

#[test]
fn cookies_round_trip() {
    let addr = http_server();
    let client = client();
    let base = format!("http://{addr}");
    client
        .fetch(FetchRequest::get(format!("{base}/set-cookie")))
        .unwrap();
    let r = client
        .fetch(FetchRequest::get(format!("{base}/cookies")))
        .unwrap();
    assert_eq!(r.text(), "session=abc; theme=dark");
    let r = client
        .fetch(FetchRequest::get(format!("{base}/cookies")).with_credentials(CredentialsMode::Omit))
        .unwrap();
    assert_eq!(r.text(), "");
}

#[test]
fn timeouts_and_cancellation() {
    let addr = http_server();
    let client = client();
    let err = client
        .fetch(FetchRequest::get(format!("http://{addr}/slow")).with_timeout_ms(300))
        .unwrap_err();
    assert_eq!(err, NetError::Timeout);

    // Dropping a handle cancels the fetch; the service keeps working.
    let handle = client.start(FetchRequest::get(format!("http://{addr}/slow")));
    handle.cancel();
    assert_eq!(
        client
            .fetch(FetchRequest::get(format!("http://{addr}/hello")))
            .unwrap()
            .status,
        200
    );
}

#[test]
fn malformed_responses_are_errors() {
    let client = client();
    for raw in [
        &b"HTTP/1.1 200 OK\r\nContent-Length: abc\r\n\r\nhello"[..],
        b"garbage\r\n\r\n",
        b"HTTP/1.1 200 OK\r\nBad Header\r\n\r\n",
        b"HTTP/1.1 200 OK\r\nContent-Length: 100\r\n\r\ntruncated",
        // A valid gzip header followed by a reserved deflate block type.
        b"HTTP/1.1 200 OK\r\nContent-Encoding: gzip\r\nContent-Length: 14\r\n\r\n\x1f\x8b\x08\x00\x00\x00\x00\x00\x00\x03\xff\xff\xff\xff",
        b"",
    ] {
        let addr = raw_server(raw);
        let result = client.fetch(FetchRequest::get(format!("http://{addr}/")));
        assert!(result.is_err(), "{:?} -> {result:?}", String::from_utf8_lossy(raw));
    }
    // Nothing listening.
    let port = TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let err = client
        .fetch(FetchRequest::get(format!("http://127.0.0.1:{port}/")))
        .unwrap_err();
    assert!(matches!(err, NetError::Connect(_)), "{err:?}");
}

#[test]
fn data_file_and_about_urls() {
    let client = client();
    let r = client
        .fetch(FetchRequest::get("data:text/html;base64,PGI+aGk8L2I+"))
        .unwrap();
    assert_eq!((r.status, r.text().as_str()), (200, "<b>hi</b>"));
    assert_eq!(r.headers.get("content-type").as_deref(), Some("text/html"));
    assert_eq!(
        client
            .fetch(FetchRequest::get("data:text/plain"))
            .unwrap_err(),
        NetError::DataUrl
    );
    let r = client.fetch(FetchRequest::get("about:blank")).unwrap();
    assert_eq!((r.status, r.body.len()), (200, 0));

    let dir = std::env::temp_dir().join(format!("rustomium-net-test-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let file = dir.join("page.html");
    std::fs::write(&file, "<p>local</p>").unwrap();
    let file_url = file_url(&file);
    let r = client.fetch(FetchRequest::navigate(&file_url)).unwrap();
    assert_eq!(r.text(), "<p>local</p>");
    assert_eq!(r.headers.get("content-type").as_deref(), Some("text/html"));
    let listing = client
        .fetch(FetchRequest::navigate(
            file_url.trim_end_matches("page.html"),
        ))
        .unwrap();
    assert!(listing.text().contains("page.html"));
    // Subresource loads of file: URLs are rejected by validation.
    let err = client
        .fetch(FetchRequest::get(&file_url).with_destination(Destination::Image))
        .unwrap_err();
    assert!(matches!(err, NetError::InvalidRequest(_)), "{err:?}");
    std::fs::remove_dir_all(&dir).unwrap();
}

fn file_url(path: &std::path::Path) -> String {
    let s = path.to_string_lossy().replace('\\', "/");
    if s.starts_with('/') {
        format!("file://{s}")
    } else {
        format!("file:///{s}")
    }
}

/// Talks the raw protocol to a service launched like the browser does,
/// with messages serialized on every hop.
#[test]
fn raw_protocol_validation_and_cancel() {
    let addr = http_server();
    let launcher = ThreadLauncher {
        transport: Transport::InProcessSerialized,
    };
    let child = launcher
        .launch::<ToNetwork, FromNetwork>(ProcessKind::Network, network_service_main)
        .unwrap();
    let ep = &child.endpoint;
    ep.sender
        .send(ToNetwork::Configure(Box::new(test_config())))
        .unwrap();

    // A forbidden header is rejected with InvalidRequest.
    ep.sender
        .send(ToNetwork::Fetch {
            id: RequestId(1),
            request: Box::new(
                FetchRequest::get(format!("http://{addr}/hello")).with_header("Host", "evil"),
            ),
        })
        .unwrap();
    match ep.receiver.recv().unwrap() {
        FromNetwork::Failed {
            id,
            error: NetError::InvalidRequest(_),
        } => assert_eq!(id, RequestId(1)),
        other => panic!("{other:?}"),
    }

    // A slow fetch is cancelled.
    ep.sender
        .send(ToNetwork::Fetch {
            id: RequestId(2),
            request: Box::new(FetchRequest::get(format!("http://{addr}/slow"))),
        })
        .unwrap();
    std::thread::sleep(Duration::from_millis(100));
    ep.sender
        .send(ToNetwork::Cancel { id: RequestId(2) })
        .unwrap();
    assert_eq!(
        ep.receiver.recv().unwrap(),
        FromNetwork::Failed {
            id: RequestId(2),
            error: NetError::Cancelled
        }
    );

    // A normal fetch: head, body, timing, done.
    ep.sender
        .send(ToNetwork::Fetch {
            id: RequestId(3),
            request: Box::new(FetchRequest::get(format!("http://{addr}/hello"))),
        })
        .unwrap();
    assert!(matches!(
        ep.receiver.recv().unwrap(),
        FromNetwork::Head {
            id: RequestId(3),
            ..
        }
    ));
    assert_eq!(
        ep.receiver.recv().unwrap(),
        FromNetwork::Body {
            id: RequestId(3),
            chunk: b"hello world".to_vec()
        }
    );
    assert!(matches!(
        ep.receiver.recv().unwrap(),
        FromNetwork::Timing {
            id: RequestId(3),
            ..
        }
    ));
    assert_eq!(
        ep.receiver.recv().unwrap(),
        FromNetwork::Done { id: RequestId(3) }
    );

    ep.sender.send(ToNetwork::Shutdown).unwrap();
    assert_eq!(child.join(), rustomium_ipc::ChildExit::Normal);
}

#[test]
fn shutdown_fails_pending_fetches() {
    let addr = http_server();
    let client = client();
    let handle = client.start(FetchRequest::get(format!("http://{addr}/slow")));
    let other = client.clone();
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(100));
        other.shutdown();
    });
    assert_eq!(
        handle.blocking_response().unwrap_err(),
        NetError::ServiceUnavailable
    );
}

/// The task manager's traffic report (UI-051): response body bytes per
/// connection, the control connection as connection 0, totals kept after
/// a connection closes; renderer connections cannot ask.
#[test]
fn traffic_is_counted_per_connection() {
    use rustomium_net::{ConnectionId, SiteLock};
    let net = client();
    assert_eq!(net.pid(), None, "a thread has no process id of its own");
    let (id, renderer) = net.connect(SiteLock::Opaque).unwrap();
    let r = renderer
        .fetch(FetchRequest::get("data:text/plain,hello"))
        .unwrap();
    assert_eq!(r.body, b"hello");
    net.fetch(FetchRequest::get("data:,abc")).unwrap();
    let report = net.traffic(Duration::from_secs(10)).expect("a report");
    assert_eq!(report.received, 8);
    let of = |c: ConnectionId| {
        report
            .connections
            .iter()
            .find(|t| t.connection == c)
            .map(|t| t.received)
    };
    assert_eq!(of(id), Some(5));
    assert_eq!(of(ConnectionId(0)), Some(3));
    assert_eq!(net.last_traffic(), Some(report));
    // A renderer's client has no control connection: nothing to ask.
    assert_eq!(renderer.traffic(Duration::from_millis(100)), None);
    // A closed connection leaves the list; its bytes stay in the totals.
    drop(renderer);
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    loop {
        let report = net.traffic(Duration::from_secs(10)).expect("a report");
        if report.connections.iter().all(|t| t.connection != id) {
            assert_eq!(report.received, 8);
            break;
        }
        assert!(std::time::Instant::now() < deadline, "{report:?}");
        std::thread::sleep(Duration::from_millis(50));
    }
}
