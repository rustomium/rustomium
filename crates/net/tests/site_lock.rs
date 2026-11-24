//! Site-locked renderer connections (SEC-001/004, NET-004): the service
//! derives request origins from the lock a connection was opened with and
//! rejects foreign claims, blocks third-party cookies, and refuses `file:`
//! URLs outside `file:` renderers. Runs once with the service on a thread
//! and once with the service in a child process (this test binary,
//! re-executed as the network process).

use std::convert::Infallible;
use std::net::{SocketAddr, TcpListener};
use std::sync::{Arc, mpsc};
use std::time::Duration;

use bytes::Bytes;
use http_body_util::Full;
use hyper::{Request, Response};
use hyper_util::rt::TokioIo;
use rustomium_ipc::{
    ChildMain, ChildProcess, LaunchError, Message, ProcessKind, ProcessLauncher, ThreadLauncher,
    Transport, os,
};
use rustomium_net::{
    CredentialsMode, Destination, FetchRequest, NetClient, NetConfig, NetError, RequestMode,
    SiteLock, network_service_main,
};

fn handle(req: &Request<hyper::body::Incoming>) -> Response<Full<Bytes>> {
    let header = |name: &str| {
        req.headers()
            .get(name)
            .map(|v| v.to_str().unwrap_or("?").to_owned())
            .unwrap_or_else(|| "-".into())
    };
    let origin = header("origin");
    let b = Response::builder()
        .header("content-type", "text/plain")
        .header(
            "access-control-allow-origin",
            if origin == "-" { "*" } else { origin.as_str() },
        )
        .header("access-control-allow-credentials", "true");
    match req.uri().path() {
        "/set" => b
            .header("set-cookie", "sid=1; Path=/")
            .body(Full::new(Bytes::from("set")))
            .unwrap(),
        _ => b
            .body(Full::new(Bytes::from(format!(
                "cookie={} origin={} referer={}",
                header("cookie"),
                header("origin"),
                header("referer")
            ))))
            .unwrap(),
    }
}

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
            loop {
                let Ok((stream, _)) = listener.accept().await else {
                    continue;
                };
                tokio::spawn(async move {
                    let svc = hyper::service::service_fn(|req| async move {
                        Ok::<_, Infallible>(handle(&req))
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

fn config() -> NetConfig {
    NetConfig {
        use_platform_verifier: false,
        ..NetConfig::default()
    }
}

/// Starts the network service as a child process: this test binary,
/// filtered to [`network_child`].
struct ChildLauncher;

const ROLE_ENV: &str = "RUSTOMIUM_NET_TEST_ROLE";

impl ProcessLauncher for ChildLauncher {
    fn launch<ToChild: Message, FromChild: Message>(
        &self,
        kind: ProcessKind,
        _main: ChildMain<ToChild, FromChild>,
    ) -> Result<ChildProcess<ToChild, FromChild>, LaunchError> {
        let e = |e: std::io::Error| LaunchError::new(e.to_string());
        let (parent, child) = os::os_link().map_err(e)?;
        let mut cmd = os::Command::new(std::env::current_exe().map_err(e)?);
        cmd.arg("network_child")
            .arg("--exact")
            .arg("--nocapture")
            .arg("--test-threads=1")
            .env(ROLE_ENV, "network");
        let (process, transferer) = os::spawn(cmd, child).map_err(e)?;
        Ok(ChildProcess::from_os(
            kind,
            parent.into_endpoint().map_err(e)?,
            Arc::new(process),
            transferer,
        ))
    }
}

/// The network process (a no-op unless started by [`ChildLauncher`]).
#[test]
fn network_child() {
    if std::env::var(ROLE_ENV).as_deref() != Ok("network") {
        return;
    }
    let link = os::child_link().expect("bootstrap link");
    network_service_main(link.into_endpoint().expect("endpoint"));
}

fn check_locks(browser: &NetClient) {
    let addr = server();
    let ip = format!("http://127.0.0.1:{}", addr.port());
    let localhost = format!("http://localhost:{}", addr.port());

    // The browser (unlocked control connection) gets a cookie for each host.
    browser
        .fetch(FetchRequest::get(format!("{ip}/set")))
        .unwrap();
    browser
        .fetch(FetchRequest::get(format!("{localhost}/set")))
        .unwrap();

    let ip_lock = SiteLock::for_url_str(&ip);
    let (conn, renderer) = browser.connect(ip_lock.clone()).unwrap();
    let (tx, violations) = mpsc::channel();
    browser.watch_connection(conn, Box::new(move |v| tx.send(v).unwrap()));

    // First-party request: cookie sent, origin as claimed.
    let r = renderer
        .fetch(
            FetchRequest::get(format!("{ip}/echo"))
                .with_origin(&ip)
                .with_credentials(CredentialsMode::Include),
        )
        .unwrap();
    assert_eq!(r.text(), "cookie=sid=1 origin=- referer=-", "first party");

    // Third-party request (localhost is another site): no cookie, even
    // with credentials "include" and although the jar has one.
    let r = renderer
        .fetch(
            FetchRequest::get(format!("{localhost}/echo"))
                .with_origin(&ip)
                .with_mode(RequestMode::Cors)
                .with_credentials(CredentialsMode::Include),
        )
        .unwrap();
    assert!(r.text().starts_with("cookie=- "), "{}", r.text());
    assert!(r.text().contains(&format!("origin={ip}")), "{}", r.text());

    // A subresource without an origin is not "browser-initiated": it gets
    // the opaque origin (so cross-origin no-cors bodies of "other" requests
    // are withheld) and a foreign referrer is dropped.
    let mut req = FetchRequest::get(format!("{localhost}/echo"));
    req.referrer = Some("https://victim.test/secret".into());
    let r = renderer.fetch(req).unwrap();
    assert_eq!(r.status, 0, "opaque response");
    assert!(r.body.is_empty());

    // file: URLs are refused for a web renderer (but it keeps running).
    let file = renderer
        .fetch(FetchRequest::navigate("file:///etc/hosts").with_destination(Destination::Document));
    assert!(matches!(file, Err(NetError::InvalidRequest(_))), "{file:?}");
    let first = violations.recv_timeout(Duration::from_secs(10)).unwrap();
    assert!(first.unwrap().contains("file:"));

    // That violation closed the connection: nothing works on it any more.
    let after = renderer.fetch(FetchRequest::get(format!("{ip}/echo")));
    assert_eq!(after, Err(NetError::ServiceUnavailable));

    // A renderer claiming a foreign origin (CORS spoofing) is rejected and
    // reported; the browser then terminates it.
    let (conn, renderer) = browser.connect(ip_lock).unwrap();
    let (tx, violations) = mpsc::channel();
    browser.watch_connection(conn, Box::new(move |v| tx.send(v).unwrap()));
    let spoofed = renderer.fetch(
        FetchRequest::get(format!("{localhost}/echo"))
            .with_origin(&localhost)
            .with_mode(RequestMode::Cors)
            .with_credentials(CredentialsMode::Include),
    );
    assert!(
        matches!(spoofed, Err(NetError::InvalidRequest(_))),
        "{spoofed:?}"
    );
    let violation = violations
        .recv_timeout(Duration::from_secs(10))
        .unwrap()
        .expect("a violation");
    assert!(
        violation.contains("outside the renderer's site lock"),
        "{violation}"
    );

    // A renderer client that knows its lock (`set_site_lock`, as renderers
    // do) runs cross-site iframes in its own process: their requests claim
    // the frame's origin, and go out with the opaque origin instead of
    // getting the renderer terminated.
    let (conn, renderer) = browser.connect(SiteLock::for_url_str(&ip)).unwrap();
    renderer.set_site_lock(SiteLock::for_url_str(&ip));
    let (tx, violations) = mpsc::channel();
    browser.watch_connection(conn, Box::new(move |v| tx.send(v).unwrap()));
    let framed = renderer
        .fetch(
            FetchRequest::get(format!("{localhost}/echo"))
                .with_origin(&localhost)
                .with_mode(RequestMode::Cors),
        )
        .unwrap();
    assert!(framed.text().contains("origin=null"), "{}", framed.text());
    // Its own origin is still sent as is, and the connection stays open.
    let own = renderer
        .fetch(FetchRequest::get(format!("{ip}/echo")).with_origin(&ip))
        .unwrap();
    assert!(own.text().contains("origin=-"), "{}", own.text());
    assert!(violations.try_recv().is_err(), "no violation");
    drop(renderer);

    // A renderer locked to localhost does get its own cookies.
    let (_, other) = browser.connect(SiteLock::for_url_str(&localhost)).unwrap();
    let r = other
        .fetch(
            FetchRequest::get(format!("{localhost}/echo"))
                .with_origin(&localhost)
                .with_credentials(CredentialsMode::Include),
        )
        .unwrap();
    assert!(r.text().starts_with("cookie=sid=1"), "{}", r.text());

    // Script cookie access (`document.cookie`): a renderer reads and writes
    // only its own site's cookies; HttpOnly ones stay invisible.
    browser
        .fetch(FetchRequest::get(format!("{localhost}/set")))
        .unwrap();
    let names = |c: &NetClient, url: &str| -> Vec<String> {
        c.script_cookies(url)
            .into_iter()
            .map(|c| format!("{}={}", c.name, c.value))
            .collect()
    };
    assert_eq!(names(&other, &format!("{localhost}/")), ["sid=1"]);
    other.set_script_cookie(&format!("{localhost}/"), "js=2; Path=/");
    other.set_script_cookie(&format!("{localhost}/"), "h=3; HttpOnly");
    assert_eq!(names(&other, &format!("{localhost}/")), ["sid=1", "js=2"]);
    // The script's cookie goes out with the renderer's next request.
    let r = other
        .fetch(
            FetchRequest::get(format!("{localhost}/echo"))
                .with_origin(&localhost)
                .with_credentials(CredentialsMode::Include),
        )
        .unwrap();
    assert!(r.text().starts_with("cookie=sid=1; js=2 "), "{}", r.text());
    // Another site's cookies: neither readable nor writable.
    assert!(names(&other, &format!("{ip}/")).is_empty());
    other.set_script_cookie(&format!("{ip}/"), "evil=1; Path=/");
    assert_eq!(
        browser
            .script_cookies(&format!("{ip}/"))
            .iter()
            .map(|c| c.name.as_str())
            .collect::<Vec<_>>(),
        ["sid"]
    );
    // Opaque-origin documents have no cookies.
    let (_, opaque_cookies) = browser.connect(SiteLock::Opaque).unwrap();
    assert!(names(&opaque_cookies, &format!("{ip}/")).is_empty());

    // Opaque-origin documents never send cookies and cannot claim origins.
    let (_, opaque) = browser.connect(SiteLock::Opaque).unwrap();
    let r = opaque
        .fetch(FetchRequest::get(format!("{ip}/echo")).with_credentials(CredentialsMode::Include))
        .unwrap();
    assert_eq!(
        r.status, 0,
        "opaque no-cors response for an opaque document"
    );

    // A clean close is reported without a violation.
    let (conn, renderer) = browser.connect(SiteLock::for_url_str(&ip)).unwrap();
    let (tx, closed) = mpsc::channel();
    browser.watch_connection(conn, Box::new(move |v| tx.send(v).unwrap()));
    drop(renderer);
    assert_eq!(closed.recv_timeout(Duration::from_secs(10)).unwrap(), None);
}

#[test]
fn site_locks_with_in_process_service() {
    let browser = NetClient::launch(
        &ThreadLauncher {
            transport: Transport::InProcessSerialized,
        },
        config(),
    )
    .unwrap();
    assert!(!browser.is_out_of_process());
    check_locks(&browser);
}

#[test]
fn site_locks_with_service_process() {
    let browser = NetClient::launch(&ChildLauncher, config()).unwrap();
    assert!(browser.is_out_of_process());
    // A renderer-side client over an OS link transferred into the service.
    let (_, end) = browser
        .connect_link(SiteLock::for_url_str("http://127.0.0.1/"))
        .unwrap();
    let client = NetClient::from_endpoint(end.into_endpoint().unwrap()).unwrap();
    let r = client.fetch(FetchRequest::get("data:,hello")).unwrap();
    assert_eq!(r.text(), "hello");
    check_locks(&browser);
    assert_eq!(browser.shutdown(), rustomium_ipc::ChildExit::Normal);
}
