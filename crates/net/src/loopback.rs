//! Connecting to this machine: `localhost` and loopback addresses.
//!
//! Windows does not take a refused connection for an answer: it sends the
//! SYN twice more, half a second apart, so finding that nothing listens on
//! a loopback port takes two seconds (and holds the load event of a page
//! that asks for something there). Connecting to a port that is listened
//! on takes the kernel no time, so an attempt that has not succeeded within
//! [`REFUSED_AFTER`] was refused.
//!
//! `localhost` is this machine whatever the resolver says (RFC 6761 §6.3):
//! `::1`, and `127.0.0.1` right after it where that does not answer at
//! once. Development servers often listen on one of the two only.

use std::future::Future;
use std::net::IpAddr;
use std::pin::Pin;
use std::task::{Context, Poll};
use std::time::Duration;

use hyper_util::client::legacy::connect::HttpConnector;
use hyper_util::rt::TokioIo;
use tokio::net::TcpStream;
use tower_service::Service as _;

use crate::timing::Resolver;

/// See the module documentation (only on Windows: elsewhere the refusal
/// arrives at once).
const REFUSED_AFTER: Duration = Duration::from_millis(400);
/// How long `::1` is tried alone.
const HEAD_START: Duration = Duration::from_millis(20);

type BoxError = Box<dyn std::error::Error + Send + Sync>;
type Connecting = Pin<Box<dyn Future<Output = Result<TokioIo<TcpStream>, BoxError>> + Send>>;

/// An [`HttpConnector`] that connects to this machine as the module
/// documentation says.
#[derive(Clone)]
pub(crate) struct Connector(pub(crate) HttpConnector<Resolver>);

impl tower_service::Service<http::Uri> for Connector {
    type Response = TokioIo<TcpStream>;
    type Error = BoxError;
    type Future = Connecting;

    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), BoxError>> {
        self.0.poll_ready(cx).map_err(Into::into)
    }

    fn call(&mut self, uri: http::Uri) -> Connecting {
        match uri.host().map(target) {
            Some(Target::Localhost) => {
                let (Some(v6), Some(v4)) = (with_host(&uri, "[::1]"), with_host(&uri, "127.0.0.1"))
                else {
                    return self.plain(uri);
                };
                let mut first = self.limited(v6);
                let mut second = self.limited(v4);
                Box::pin(async move {
                    match tokio::time::timeout(HEAD_START, &mut first).await {
                        Ok(Ok(c)) => return Ok(c),
                        Ok(Err(_)) => return second.await,
                        Err(_) => {}
                    }
                    tokio::select! {
                        Ok(c) = &mut first => Ok(c),
                        Ok(c) = &mut second => Ok(c),
                        else => Err(refused()),
                    }
                })
            }
            Some(Target::Loopback) => self.limited(uri),
            _ => self.plain(uri),
        }
    }
}

impl Connector {
    fn plain(&mut self, uri: http::Uri) -> Connecting {
        let connecting = self.0.call(uri);
        Box::pin(async move {
            let connected = connecting.await?;
            crate::timing::transport_connected();
            Ok(connected)
        })
    }

    /// Connects to a loopback address.
    fn limited(&mut self, uri: http::Uri) -> Connecting {
        let connecting = self.plain(uri);
        if !cfg!(windows) {
            return connecting;
        }
        Box::pin(async move {
            tokio::time::timeout(REFUSED_AFTER, connecting)
                .await
                .unwrap_or_else(|_| Err(refused()))
        })
    }
}

fn refused() -> BoxError {
    std::io::Error::new(
        std::io::ErrorKind::ConnectionRefused,
        "nothing listens on this port of this machine",
    )
    .into()
}

#[derive(Debug, PartialEq, Eq)]
enum Target {
    /// `localhost` or a name under it.
    Localhost,
    /// A loopback address.
    Loopback,
    /// Another host.
    Other,
}

fn target(host: &str) -> Target {
    let bare = host.trim_start_matches('[').trim_end_matches(']');
    if let Ok(ip) = bare.parse::<IpAddr>() {
        return if ip.is_loopback() {
            Target::Loopback
        } else {
            Target::Other
        };
    }
    let name = host.strip_suffix('.').unwrap_or(host).to_ascii_lowercase();
    if name == "localhost" || name.ends_with(".localhost") {
        Target::Localhost
    } else {
        Target::Other
    }
}

/// `uri` with host `host` (the port kept).
fn with_host(uri: &http::Uri, host: &str) -> Option<http::Uri> {
    let mut parts = uri.clone().into_parts();
    let authority = match uri.port_u16() {
        Some(p) => format!("{host}:{p}"),
        None => host.to_owned(),
    };
    parts.authority = Some(authority.parse().ok()?);
    http::Uri::from_parts(parts).ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;

    fn connector() -> Connector {
        let mut http = HttpConnector::new_with_resolver(Resolver::new());
        http.enforce_http(false);
        Connector(http)
    }

    fn connect(uri: &str) -> (Result<(), String>, Duration) {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime");
        runtime.block_on(async {
            let start = Instant::now();
            let r = connector().call(uri.parse().expect("uri")).await;
            (r.map(|_| ()).map_err(|e| e.to_string()), start.elapsed())
        })
    }

    #[test]
    fn hosts_of_this_machine() {
        assert_eq!(target("localhost"), Target::Localhost);
        assert_eq!(target("App.LocalHost."), Target::Localhost);
        assert_eq!(target("127.0.0.1"), Target::Loopback);
        assert_eq!(target("127.1.2.3"), Target::Loopback);
        assert_eq!(target("[::1]"), Target::Loopback);
        assert_eq!(target("192.168.1.1"), Target::Other);
        assert_eq!(target("localhost.example.com"), Target::Other);
        assert_eq!(target("notlocalhost"), Target::Other);
        let u: http::Uri = "https://localhost:8443/a?b".parse().expect("uri");
        let v = with_host(&u, "[::1]").expect("uri");
        assert_eq!(v.to_string(), "https://[::1]:8443/a?b");
    }

    /// A port nothing listens on is refused at once, not after the two
    /// seconds Windows takes.
    #[test]
    fn a_closed_port_is_refused_at_once() {
        let port = {
            let l = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
            l.local_addr().expect("address").port()
        };
        for host in ["127.0.0.1", "localhost"] {
            let (r, took) = connect(&format!("http://{host}:{port}/"));
            assert!(r.is_err(), "{host}");
            assert!(took < Duration::from_millis(1500), "{host}: {took:?}");
        }
    }

    /// `localhost` reaches a server that listens on one address only.
    #[test]
    fn localhost_is_either_address() {
        for bind in ["127.0.0.1:0", "[::1]:0"] {
            // (A machine without IPv6 has no `::1`.)
            let Ok(l) = std::net::TcpListener::bind(bind) else {
                continue;
            };
            let port = l.local_addr().expect("address").port();
            let (r, _) = connect(&format!("http://localhost:{port}/"));
            assert_eq!(r, Ok(()), "{bind}");
        }
    }
}
