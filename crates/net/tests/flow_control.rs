//! Consumer-driven flow control for media fetches (`FetchRequest::credit`,
//! `ToNetwork::Credit`): a flow-controlled fetch delivers about as much
//! body as it has credit for and then stops reading the socket until the
//! client grants more; other fetches stream as before.

use std::convert::Infallible;
use std::net::{SocketAddr, TcpListener};
use std::time::Duration;

use bytes::Bytes;
use http_body_util::Full;
use hyper::Response;
use hyper_util::rt::TokioIo;
use rustomium_ipc::{ThreadLauncher, Transport};
use rustomium_net::{Destination, FetchEvent, FetchHandle, FetchRequest, NetClient, NetConfig};

const TOTAL: usize = 16 * 1024 * 1024;
/// What one read may deliver beyond the credit (a body chunk).
const SLACK: usize = 1024 * 1024;

fn server() -> SocketAddr {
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
            let body = Bytes::from(vec![7u8; TOTAL]);
            loop {
                let Ok((stream, _)) = listener.accept().await else {
                    continue;
                };
                let body = body.clone();
                tokio::spawn(async move {
                    let svc = hyper::service::service_fn(move |_req| {
                        let r = Response::builder()
                            .header("content-type", "video/webm")
                            .body(Full::new(body.clone()))
                            .unwrap();
                        async move { Ok::<_, Infallible>(r) }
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

/// Reads events until none arrives for `quiet` (or the fetch ends);
/// returns the body bytes received and whether it finished.
async fn drain(h: &mut FetchHandle, quiet: Duration) -> (usize, bool) {
    let mut bytes = 0;
    loop {
        match tokio::time::timeout(quiet, h.next_event()).await {
            Ok(Some(FetchEvent::Body(chunk))) => bytes += chunk.len(),
            Ok(Some(FetchEvent::Head(head))) => assert_eq!(head.status, 200),
            Ok(Some(FetchEvent::Timing(_))) => {}
            Ok(Some(FetchEvent::Done)) => return (bytes, true),
            Ok(Some(FetchEvent::Failed(e))) => panic!("fetch failed: {e}"),
            Ok(None) => return (bytes, true),
            Err(_) => return (bytes, false),
        }
    }
}

#[test]
fn media_fetches_pause_without_credit() {
    let addr = server();
    let net = client();
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let credit = 512 * 1024;
    let mut h = net.start(
        FetchRequest::get(format!("http://{addr}/video.webm"))
            .with_destination(Destination::Video)
            .with_credit(credit as u64),
    );
    rt.block_on(async {
        let quiet = Duration::from_millis(700);
        let (first, done) = drain(&mut h, quiet).await;
        assert!(!done, "the fetch must pause, not finish");
        assert!(
            first > 0 && first <= credit + SLACK,
            "{first} bytes for a credit of {credit}"
        );
        h.grant_credit(2 * 1024 * 1024);
        let (second, done) = drain(&mut h, quiet).await;
        assert!(!done);
        assert!(
            second > 0 && first + second <= credit + 2 * 1024 * 1024 + 2 * SLACK,
            "{second} more bytes after granting 2 MiB"
        );
        h.grant_credit(u64::MAX);
        let (rest, done) = drain(&mut h, Duration::from_secs(20)).await;
        assert!(done);
        assert_eq!(first + second + rest, TOTAL);
    });
    // Without credit (every other destination today) nothing waits.
    let response = net
        .fetch(
            FetchRequest::get(format!("http://{addr}/video.webm"))
                .with_destination(Destination::Video),
        )
        .unwrap();
    assert_eq!(response.body.len(), TOTAL);
}
