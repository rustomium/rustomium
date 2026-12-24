//! Measuring a fetch for Resource Timing and Navigation Timing
//! (<https://fetch.spec.whatwg.org/#fetch-timing-info>).
//!
//! The service decides what the page that asked may see
//! (`Timing-Allow-Origin`) and sends no more: a renderer cannot be trusted
//! to keep the rest from the page. A navigation's timing is whole, as the
//! new document may see it; the renderer hides it from the page around a
//! frame ([`LoadTiming::allowed`]).

use std::cell::Cell;
use std::future::Future;
use std::task::{Context, Poll};

use hyper_util::client::legacy::connect::dns::{GaiResolver, Name};
use rustomium_base::load_timing::{
    ConnectionTiming, LoadTiming, allows_origin, redirects_allowed, unix_us,
};
use rustomium_url::Url;

use crate::cors::Tainting;
use crate::headers::Headers;
use crate::protocol::{FetchRequest, RequestMode};

tokio::task_local! {
    /// The connection that is being made.
    static CONNECTING: Cell<ConnectionTiming>;
}

/// Measures the making of a connection by `connecting`.
pub(crate) async fn connection<T, E>(
    secure: bool,
    connecting: impl Future<Output = Result<T, E>>,
) -> Result<(T, ConnectionTiming), E> {
    let start = Cell::new(ConnectionTiming {
        connect_start: unix_us(),
        ..ConnectionTiming::default()
    });
    CONNECTING
        .scope(start, async {
            let connection = connecting.await?;
            let mut t = CONNECTING.with(Cell::get);
            t.connect_end = unix_us();
            if !secure {
                t.secure_start = 0;
            }
            Ok((connection, t))
        })
        .await
}

fn note(f: impl FnOnce(&mut ConnectionTiming)) {
    let _ = CONNECTING.try_with(|c| {
        let mut t = c.get();
        f(&mut t);
        c.set(t);
    });
}

/// The transport is there; a TLS handshake may follow.
pub(crate) fn transport_connected() {
    note(|t| t.secure_start = unix_us());
}

/// The system's resolver, measured.
#[derive(Clone, Debug)]
pub(crate) struct Resolver(GaiResolver);

impl Resolver {
    pub(crate) fn new() -> Resolver {
        Resolver(GaiResolver::new())
    }
}

type Lookup = std::pin::Pin<
    Box<
        dyn Future<
                Output = Result<
                    <GaiResolver as tower_service::Service<Name>>::Response,
                    <GaiResolver as tower_service::Service<Name>>::Error,
                >,
            > + Send,
    >,
>;

impl tower_service::Service<Name> for Resolver {
    type Response = <GaiResolver as tower_service::Service<Name>>::Response;
    type Error = <GaiResolver as tower_service::Service<Name>>::Error;
    type Future = Lookup;

    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        self.0.poll_ready(cx)
    }

    fn call(&mut self, name: Name) -> Lookup {
        let lookup = self.0.call(name);
        Box::pin(async move {
            let start = unix_us();
            let result = lookup.await;
            let end = unix_us();
            note(|t| {
                if t.lookup_start == 0 {
                    t.lookup_start = start;
                }
                t.lookup_end = end;
                t.connect_start = end;
            });
            result
        })
    }
}

/// The timing of a running HTTP fetch.
#[derive(Debug)]
pub(crate) struct Timer {
    pub(crate) timing: LoadTiming,
    /// The origin whose page is told, if one asked.
    origin: Option<String>,
    navigation: bool,
    /// The origins of the redirects, and their `Timing-Allow-Origin`.
    redirects: Vec<(String, Option<String>)>,
}

impl Timer {
    pub(crate) fn new(request: &FetchRequest) -> Timer {
        let navigation = request.mode == RequestMode::Navigate;
        let origin = if navigation {
            request.initiator.origin.clone()
        } else {
            request.origin.clone()
        };
        let mut timing = LoadTiming::begin(&request.url);
        timing.allowed = true;
        timing.same_origin = true;
        timing.redirects_allowed = true;
        Timer {
            timing,
            origin,
            navigation,
            redirects: Vec::new(),
        }
    }

    /// A request for `url` starts (from the cache or the network).
    pub(crate) fn hop(&mut self) {
        self.timing.fetch_start = match self.redirects.is_empty() {
            true => self.timing.start,
            false => unix_us(),
        };
    }

    /// The response of `url` starts to arrive, on `connection` (`None`: it
    /// is from the cache). The request was handed over at `sent`.
    pub(crate) fn response(
        &mut self,
        url: &Url,
        connection: Option<ConnectionTiming>,
        sent: u64,
        tainting: Tainting,
        headers: &Headers,
    ) {
        let t = &mut self.timing;
        t.connection = connection
            .unwrap_or(ConnectionTiming {
                secure_start: u64::from(url.scheme() == "https"),
                ..ConnectionTiming::default()
            })
            .clamped(t.fetch_start);
        t.request_start = sent.max(t.connection.connect_end);
        t.response_start = unix_us().max(t.request_start);
        let origin = url.origin().ascii_serialization();
        let allow = headers.get_combined("timing-allow-origin");
        // https://fetch.spec.whatwg.org/#concept-tao-check
        if let Some(asked) = &self.origin {
            let same = if self.navigation {
                *asked == origin
            } else {
                tainting == Tainting::Basic
            };
            // (After a redirect from another origin the request's is "null".)
            let elsewhere = self.redirects.iter().any(|(o, _)| o != asked) && origin != *asked;
            let asked = if elsewhere { "null" } else { asked.as_str() };
            if !same && !allows_origin(allow.as_deref(), asked) {
                t.allowed = false;
            }
            if if self.navigation {
                !same
            } else {
                tainting == Tainting::Opaque
            } {
                t.same_origin = false;
            }
        }
    }

    /// The response was a redirect.
    pub(crate) fn redirected(&mut self, url: &Url, headers: &Headers) {
        let now = unix_us();
        let t = &mut self.timing;
        t.redirects += 1;
        if t.redirect_start == 0 {
            t.redirect_start = t.start;
        }
        t.redirect_end = now;
        self.redirects.push((
            url.origin().ascii_serialization(),
            headers.get_combined("timing-allow-origin"),
        ));
    }

    /// The final response, of `url`, has these headers.
    pub(crate) fn head(
        &mut self,
        url: &Url,
        status: u16,
        protocol: &str,
        headers: &Headers,
        nothing_shown: bool,
    ) {
        let t = &mut self.timing;
        t.status = status;
        t.protocol = match protocol {
            "HTTP/2" => "h2",
            "HTTP/3" => "h3",
            "HTTP/1.0" => "http/1.0",
            _ => "http/1.1",
        }
        .into();
        // (Bounded: they go to the page with every entry.)
        let short = |name: &str| {
            let mut v = headers.get_combined(name).unwrap_or_default();
            if v.len() > 8192 {
                v.clear();
            }
            v
        };
        t.content_type = short("content-type");
        t.content_encoding = short("content-encoding");
        t.server_timing = short("server-timing");
        // The document of a navigation sees the redirects if its origin
        // could have seen each of them.
        t.redirects_allowed =
            redirects_allowed(&self.redirects, &url.origin().ascii_serialization());
        if nothing_shown {
            t.same_origin = false;
        }
    }

    /// What goes to the renderer.
    pub(crate) fn shown(&self) -> LoadTiming {
        let mut t = self.timing.clone();
        if !self.navigation {
            if !t.same_origin {
                t.hide_response();
            }
            if !t.allowed {
                t.hide_steps();
            }
        }
        t
    }
}
