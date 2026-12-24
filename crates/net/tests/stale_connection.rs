//! Requests on pooled keep-alive connections that the server has closed
//! (or closes as the request arrives): a request that fails on a reused
//! connection before any response bytes arrive is sent again once on a
//! fresh connection when it is idempotent (as Chromium's
//! `HttpNetworkTransaction::ShouldResendRequest` and Firefox do); a POST is
//! not resent. A request lost on a fresh connection is sent again once
//! when its method is safe (as Firefox's `nsHttpTransaction` does).

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use rustomium_net::{FetchEvent, FetchRequest, NetClient, NetConfig};

/// What the server does with a request.
#[derive(Clone, Copy, PartialEq, Debug)]
enum Action {
    /// Answers 200 with `Connection: keep-alive`.
    Respond,
    /// Reads the request, then closes the connection without answering
    /// (the server's idle timeout fired as the request arrived).
    Close,
    /// Closes the connection as soon as the request starts arriving, with
    /// its bytes unread (a reset).
    Reset,
}

/// One request the server saw: (connection index, request index on the
/// connection, method, path).
type Seen = (usize, usize, String, String);

struct Server {
    addr: SocketAddr,
    seen: Arc<Mutex<Vec<Seen>>>,
}

impl Server {
    fn seen(&self) -> Vec<Seen> {
        self.seen.lock().unwrap().clone()
    }

    fn connections(&self) -> usize {
        self.seen().iter().map(|s| s.0 + 1).max().unwrap_or(0)
    }
}

/// A scripted HTTP/1.1 server: `plan(connection, request)` says what to do
/// with each request (both indices from 0, connections in accept order).
fn server(plan: fn(usize, usize) -> Action) -> Server {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let seen = Arc::new(Mutex::new(Vec::new()));
    let log = seen.clone();
    std::thread::spawn(move || {
        for (conn, stream) in listener.incoming().enumerate() {
            let Ok(stream) = stream else { continue };
            let log = log.clone();
            std::thread::spawn(move || serve(conn, stream, plan, &log));
        }
    });
    Server { addr, seen }
}

fn serve(conn: usize, stream: TcpStream, plan: fn(usize, usize) -> Action, log: &Mutex<Vec<Seen>>) {
    let mut reader = BufReader::new(stream.try_clone().unwrap());
    let mut writer = stream;
    for req in 0.. {
        if plan(conn, req) == Action::Reset {
            let mut byte = [0u8; 1];
            let _ = reader.get_mut().read(&mut byte);
            log.lock()
                .unwrap()
                .push((conn, req, "RESET".to_owned(), String::new()));
            // Unread bytes left in the socket: closing sends a reset.
            return;
        }
        let mut line = String::new();
        if reader.read_line(&mut line).unwrap_or(0) == 0 {
            return;
        }
        let mut parts = line.split_whitespace();
        let method = parts.next().unwrap_or_default().to_owned();
        let path = parts.next().unwrap_or_default().to_owned();
        let mut length = 0usize;
        loop {
            let mut h = String::new();
            if reader.read_line(&mut h).unwrap_or(0) == 0 {
                return;
            }
            let h = h.trim_end();
            if h.is_empty() {
                break;
            }
            if let Some((n, v)) = h.split_once(':')
                && n.eq_ignore_ascii_case("content-length")
            {
                length = v.trim().parse().unwrap_or(0);
            }
        }
        let mut body = vec![0u8; length];
        if reader.read_exact(&mut body).is_err() {
            return;
        }
        log.lock().unwrap().push((conn, req, method, path.clone()));
        match plan(conn, req) {
            Action::Close => {
                // Everything was read, so this is a clean FIN (no reset).
                let _ = writer.shutdown(std::net::Shutdown::Both);
                return;
            }
            Action::Reset => unreachable!(),
            Action::Respond => {
                let body = format!("conn {conn} req {req} {path}");
                let head = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: {}\r\n\
                     Connection: keep-alive\r\n\r\n{body}",
                    body.len()
                );
                if writer.write_all(head.as_bytes()).is_err() {
                    return;
                }
            }
        }
    }
}

fn client() -> NetClient {
    NetClient::launch_in_process(NetConfig {
        use_platform_verifier: false,
        ..NetConfig::default()
    })
    .unwrap()
}

/// The first connection answers its first request, then closes on the
/// second; later connections answer everything.
fn close_second_on_first(conn: usize, req: usize) -> Action {
    if conn == 0 && req == 1 {
        Action::Close
    } else {
        Action::Respond
    }
}

#[test]
fn get_on_a_closed_reused_connection_is_retried_once() {
    let s = server(close_second_on_first);
    let client = client();
    let r = client
        .fetch(FetchRequest::get(format!("http://{}/a", s.addr)))
        .unwrap();
    assert_eq!(r.text(), "conn 0 req 0 /a");
    let r = client
        .fetch(FetchRequest::get(format!("http://{}/b", s.addr)))
        .unwrap();
    assert_eq!(r.text(), "conn 1 req 0 /b");
    assert_eq!(s.connections(), 2, "{:?}", s.seen());
    // The retry's connection goes back to the pool for later requests.
    let r = client
        .fetch(FetchRequest::get(format!("http://{}/c", s.addr)))
        .unwrap();
    assert!(r.text().ends_with("/c"), "{}", r.text());
}

#[test]
fn get_on_a_reset_reused_connection_is_retried() {
    fn reset_second_on_first(conn: usize, req: usize) -> Action {
        if conn == 0 && req == 1 {
            Action::Reset
        } else {
            Action::Respond
        }
    }
    let s = server(reset_second_on_first);
    let client = client();
    client
        .fetch(FetchRequest::get(format!("http://{}/a", s.addr)))
        .unwrap();
    let r = client
        .fetch(FetchRequest::get(format!("http://{}/b", s.addr)))
        .unwrap();
    assert_eq!(r.text(), "conn 1 req 0 /b");
}

#[test]
fn streamed_long_lived_get_is_retried() {
    let s = server(close_second_on_first);
    let client = client();
    client
        .fetch(FetchRequest::get(format!("http://{}/a", s.addr)))
        .unwrap();
    let (tx, events) = std::sync::mpsc::channel();
    let tx = Mutex::new(tx);
    let _stream = client.start_streaming(
        FetchRequest::get(format!("http://{}/stream", s.addr))
            .with_long_lived()
            .with_credit(1 << 20),
        Arc::new(move |e| {
            let _ = tx.lock().unwrap().send(e);
        }),
    );
    let wait = Duration::from_secs(20);
    let mut body = Vec::new();
    while let Ok(e) = events.recv_timeout(wait) {
        match e {
            FetchEvent::Head(h) => assert_eq!(h.status, 200),
            FetchEvent::Body(b) => body.extend_from_slice(&b),
            FetchEvent::Timing(_) => {}
            FetchEvent::Done => break,
            e => panic!("{e:?}"),
        }
    }
    assert_eq!(body, b"conn 1 req 0 /stream");
}

#[test]
fn put_with_a_body_is_retried_with_the_same_body() {
    let s = server(close_second_on_first);
    let client = client();
    client
        .fetch(FetchRequest::get(format!("http://{}/a", s.addr)))
        .unwrap();
    let r = client
        .fetch(
            FetchRequest::get(format!("http://{}/put", s.addr))
                .with_method("PUT")
                .with_body(b"payload".to_vec()),
        )
        .unwrap();
    assert_eq!(r.text(), "conn 1 req 0 /put");
}

#[test]
fn post_on_a_closed_reused_connection_is_not_resent() {
    let s = server(close_second_on_first);
    let client = client();
    client
        .fetch(FetchRequest::get(format!("http://{}/a", s.addr)))
        .unwrap();
    let err = client
        .fetch(
            FetchRequest::get(format!("http://{}/post", s.addr))
                .with_method("POST")
                .with_body(b"x=1".to_vec()),
        )
        .unwrap_err();
    let posts = s.seen().iter().filter(|r| r.2 == "POST").count();
    assert_eq!(posts, 1, "{err:?} {:?}", s.seen());
}

fn reset_first(conn: usize, _req: usize) -> Action {
    if conn == 0 {
        Action::Reset
    } else {
        Action::Respond
    }
}

fn close_first(conn: usize, _req: usize) -> Action {
    if conn == 0 {
        Action::Close
    } else {
        Action::Respond
    }
}

#[test]
fn get_reset_on_a_fresh_connection_is_retried() {
    // Speedometer's Perf-Dashboard hung when one of the fetches its page
    // load waits for was reset (os error 10054) on a new connection.
    let s = server(reset_first);
    let client = client();
    let r = client
        .fetch(FetchRequest::get(format!("http://{}/a", s.addr)))
        .unwrap();
    assert_eq!(r.text(), "conn 1 req 0 /a");
    let s = server(close_first);
    let r = client
        .fetch(FetchRequest::get(format!("http://{}/b", s.addr)))
        .unwrap();
    assert_eq!(r.text(), "conn 1 req 0 /b");
}

#[test]
fn unsafe_methods_lost_on_a_fresh_connection_are_not_resent() {
    for method in ["POST", "PUT", "DELETE"] {
        let s = server(close_first);
        let client = client();
        let err = client
            .fetch(
                FetchRequest::get(format!("http://{}/x", s.addr))
                    .with_method(method)
                    .with_body(b"x=1".to_vec()),
            )
            .unwrap_err();
        assert_eq!(s.seen().len(), 1, "{method} {err:?} {:?}", s.seen());
    }
}

#[test]
fn retry_happens_at_most_once() {
    fn close_twice(conn: usize, req: usize) -> Action {
        match (conn, req) {
            (0, 1) | (1, 0) => Action::Close,
            _ => Action::Respond,
        }
    }
    let s = server(close_twice);
    let client = client();
    client
        .fetch(FetchRequest::get(format!("http://{}/a", s.addr)))
        .unwrap();
    let err = client
        .fetch(FetchRequest::get(format!("http://{}/b", s.addr)))
        .unwrap_err();
    let tries = s.seen().iter().filter(|r| r.3 == "/b").count();
    assert_eq!(tries, 2, "{err:?} {:?}", s.seen());
}

#[test]
fn idle_connection_closed_by_the_server_is_not_reused() {
    // The server closes idle connections after a short time; the client
    // notices the FIN and opens a new connection (no retry needed).
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            std::thread::spawn(move || {
                stream
                    .set_read_timeout(Some(Duration::from_millis(200)))
                    .unwrap();
                let seen = Mutex::new(Vec::new());
                serve(0, stream, |_, _| Action::Respond, &seen);
            });
        }
    });
    let client = client();
    for path in ["/a", "/b"] {
        let r = client
            .fetch(FetchRequest::get(format!("http://{addr}{path}")))
            .unwrap();
        assert!(r.text().ends_with(path));
        std::thread::sleep(Duration::from_millis(500));
    }
}

// HTTP/2 (over TLS, negotiated with ALPN).

/// What the HTTP/2 server does with a stream.
#[derive(Clone, Copy, PartialEq, Debug)]
enum H2Action {
    Respond,
    /// `RST_STREAM` with `REFUSED_STREAM`: not processed.
    Refuse,
    /// Drops the connection without answering.
    Close,
}

/// Generates a test CA and a `localhost` certificate signed by it.
/// Returns (CA certificate DER, server config offering only h2).
fn test_tls() -> (Vec<u8>, Arc<rustls::ServerConfig>) {
    use rcgen::{BasicConstraints, CertificateParams, IsCa, Issuer, KeyPair, KeyUsagePurpose};
    let ca_key = KeyPair::generate().unwrap();
    let mut ca_params = CertificateParams::new(Vec::<String>::new()).unwrap();
    ca_params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    ca_params.key_usages = vec![KeyUsagePurpose::KeyCertSign, KeyUsagePurpose::CrlSign];
    let ca_cert = ca_params.self_signed(&ca_key).unwrap();
    let issuer = Issuer::new(ca_params, ca_key);
    let leaf_key = KeyPair::generate().unwrap();
    let leaf_params = CertificateParams::new(vec!["localhost".to_owned()]).unwrap();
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
    config.alpn_protocols = vec![b"h2".to_vec()];
    (ca_cert.der().to_vec(), Arc::new(config))
}

/// A scripted HTTP/2 server: `plan(connection, stream)` (indices from 0)
/// says what to do with each stream. Returns the client to use with it.
fn h2_server(plan: fn(usize, usize) -> H2Action) -> (Server, NetClient) {
    let (ca, config) = test_tls();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let addr = listener.local_addr().unwrap();
    let seen = Arc::new(Mutex::new(Vec::new()));
    let log = seen.clone();
    std::thread::spawn(move || {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async move {
            let listener = tokio::net::TcpListener::from_std(listener).unwrap();
            let acceptor = tokio_rustls::TlsAcceptor::from(config);
            let mut conn = 0;
            loop {
                let Ok((stream, _)) = listener.accept().await else {
                    continue;
                };
                conn += 1;
                let conn = conn - 1;
                let acceptor = acceptor.clone();
                let log = log.clone();
                tokio::spawn(async move {
                    let Ok(tls) = acceptor.accept(stream).await else {
                        return;
                    };
                    let Ok(mut h2) = h2::server::handshake(tls).await else {
                        return;
                    };
                    let mut index = 0;
                    while let Some(Ok((req, mut respond))) = h2.accept().await {
                        let path = req.uri().path().to_owned();
                        log.lock().unwrap().push((
                            conn,
                            index,
                            req.method().to_string(),
                            path.clone(),
                        ));
                        match plan(conn, index) {
                            H2Action::Refuse => respond.send_reset(h2::Reason::REFUSED_STREAM),
                            H2Action::Close => return,
                            H2Action::Respond => {
                                let head = hyper::Response::builder().status(200).body(()).unwrap();
                                let body = format!("conn {conn} req {index} {path}");
                                if let Ok(mut send) = respond.send_response(head, false) {
                                    let _ = send.send_data(body.into(), true);
                                }
                            }
                        }
                        index += 1;
                    }
                });
            }
        });
    });
    let client = NetClient::launch_in_process(NetConfig {
        use_platform_verifier: false,
        extra_root_certificates: vec![ca],
        ..NetConfig::default()
    })
    .unwrap();
    (Server { addr, seen }, client)
}

#[test]
fn http2_refused_stream_is_retried_even_for_post() {
    fn refuse_first(conn: usize, req: usize) -> H2Action {
        if (conn, req) == (0, 0) {
            H2Action::Refuse
        } else {
            H2Action::Respond
        }
    }
    let (s, client) = h2_server(refuse_first);
    let r = client
        .fetch(
            FetchRequest::get(format!("https://localhost:{}/post", s.addr.port()))
                .with_method("POST")
                .with_body(b"x=1".to_vec()),
        )
        .unwrap();
    assert_eq!(r.http_version, "HTTP/2");
    assert_eq!(r.text(), "conn 1 req 0 /post");
}

#[test]
fn http2_closed_reused_connection_retries_get_not_post() {
    fn close_second(_conn: usize, req: usize) -> H2Action {
        if req == 1 {
            H2Action::Close
        } else {
            H2Action::Respond
        }
    }
    let (s, client) = h2_server(close_second);
    let url = |path: &str| format!("https://localhost:{}{path}", s.addr.port());
    client.fetch(FetchRequest::get(url("/a"))).unwrap();
    let r = client.fetch(FetchRequest::get(url("/b"))).unwrap();
    assert_eq!(r.text(), "conn 1 req 0 /b");
    // The retry's connection was not pooled: the pool opens connection 2.
    client.fetch(FetchRequest::get(url("/c"))).unwrap();
    let err = client
        .fetch(
            FetchRequest::get(url("/post"))
                .with_method("POST")
                .with_body(b"x=1".to_vec()),
        )
        .unwrap_err();
    let posts = s.seen().iter().filter(|r| r.2 == "POST").count();
    assert_eq!(posts, 1, "{err:?} {:?}", s.seen());
}
