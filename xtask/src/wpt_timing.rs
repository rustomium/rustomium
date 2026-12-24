//! When the steps of the in-process server's responses happened, for
//! Resource Timing and Navigation Timing. The server answers at once: the
//! steps are a tenth of a millisecond apart, in the order of a network's,
//! and the engine puts them on the page's clock.

use std::cell::{Cell, RefCell};

use rustomium_base::load_timing::{
    CacheState, ConnectionTiming, LoadTiming, allows_origin, redirects_allowed,
};

use crate::wpt_serve::{Served, origin_of};

thread_local! {
    /// The last request that was answered, until somebody asks.
    static LAST: RefCell<Option<Box<LoadTiming>>> = const { RefCell::new(None) };
    /// The redirects of the request that is being answered: their origins,
    /// and what they said of who may see their timing.
    static HOPS: RefCell<Vec<(String, Option<String>)>> = const { RefCell::new(Vec::new()) };
    /// `Timing-Allow-Origin` of the redirect that comes next.
    static ALLOW: RefCell<Option<String>> = const { RefCell::new(None) };
    /// Where the last redirect went.
    static TARGET: RefCell<Option<String>> = const { RefCell::new(None) };
    static DEPTH: Cell<u32> = const { Cell::new(0) };
}

/// A step, in µs.
const STEP: u64 = 100;

/// The redirect that comes next has this `Timing-Allow-Origin`.
pub(crate) fn allow_next(value: Option<String>) {
    ALLOW.set(value);
}

/// The server redirects the request for `url` to `target`.
pub(crate) fn redirected(url: &str, target: &str) {
    TARGET.set(Some(target.to_owned()));
    let allow = ALLOW.take();
    HOPS.with_borrow_mut(|h| h.push((origin_of(url).unwrap_or_default(), allow)));
}

/// Answers the request for `url` of a document (or worker) at `client`
/// with `answer` (which may ask again: a redirect).
pub(crate) fn answered(
    client: &str,
    url: &str,
    answer: impl FnOnce() -> Option<Served>,
) -> Option<Served> {
    let depth = DEPTH.get();
    if depth == 0 {
        HOPS.with_borrow_mut(Vec::clear);
        ALLOW.set(None);
        TARGET.set(None);
        LAST.set(None);
    }
    DEPTH.set(depth + 1);
    let served = answer();
    DEPTH.set(depth);
    if depth == 0 && url.starts_with("http") && crate::wpt_serve::listens(url) {
        let redirects = HOPS.take();
        LAST.set(Some(Box::new(timing(
            client,
            url,
            served.as_ref(),
            &redirects,
        ))));
    }
    served
}

fn timing(
    client: &str,
    url: &str,
    served: Option<&Served>,
    redirects: &[(String, Option<String>)],
) -> LoadTiming {
    let target = target(url);
    let last = served.map_or(target.as_str(), |s| &s.url);
    let destination = origin_of(last).unwrap_or_default();
    let header = |name: &str| served.and_then(|s| s.combined(name));
    let mut t = LoadTiming::begin(url);
    let n = redirects.len() as u64;
    t.start = STEP;
    t.fetch_start = STEP * (1 + 2 * n);
    if n > 0 {
        t.redirects = n as u32;
        t.redirect_start = t.start;
        t.redirect_end = t.fetch_start;
    }
    // (One connection, made for the page.)
    t.connection = ConnectionTiming {
        secure_start: u64::from(last.starts_with("https:")),
        ..ConnectionTiming::default()
    }
    .clamped(t.fetch_start);
    t.request_start = t.fetch_start + STEP;
    t.response_start = t.request_start + STEP;
    t.response_end = t.response_start + STEP;
    t.protocol = "http/1.1".into();
    t.cache = CacheState::Network;
    t.status = served.map_or(404, |s| s.status);
    t.encoded_size = served.map_or(0, |s| s.body.len() as u64);
    t.decoded_size = t.encoded_size;
    t.content_type = header("content-type").unwrap_or_default();
    t.content_encoding = header("content-encoding").unwrap_or_default();
    t.server_timing = header("server-timing").unwrap_or_default();
    // https://fetch.spec.whatwg.org/#concept-tao-check
    let allow = header("timing-allow-origin");
    let hops = redirects
        .iter()
        .map(|(o, a)| (o, a.as_deref()))
        .chain([(&destination, allow.as_deref())]);
    (t.allowed, t.same_origin) = (true, true);
    let mut asked = client;
    let mut before: Option<&String> = None;
    for (origin, allow) in hops {
        // (After a redirect from another origin the request's is "null".)
        if before.is_some_and(|b| b != client && b != origin) {
            asked = "null";
        }
        let same = origin == client && asked == client;
        t.same_origin &= same;
        t.allowed &= same || allows_origin(allow, asked);
        before = Some(origin);
    }
    t.redirects_allowed = redirects_allowed(redirects, &destination);
    t
}

/// Where the redirects of the last request, for `url`, led.
pub(crate) fn target(url: &str) -> String {
    TARGET
        .with_borrow(Clone::clone)
        .unwrap_or_else(|| url.to_owned())
}

/// The timing of the last request, if there was one.
pub(crate) fn take() -> Option<Box<LoadTiming>> {
    LAST.take()
}

/// [`take`] for a request that passed the CORS check: the page may know
/// what the response was.
pub(crate) fn take_shared(shared: bool) -> Option<Box<LoadTiming>> {
    let mut t = take()?;
    t.same_origin |= shared;
    Some(t)
}

/// The last request passed the CORS check.
pub(crate) fn shared() {
    let timing = take_shared(true);
    LAST.set(timing);
}

/// The runner answers for the server with `size` bytes.
pub(crate) fn replaced(url: &str, size: usize) {
    let mut t = timing(&origin_of(url).unwrap_or_default(), url, None, &[]);
    t.status = 200;
    t.encoded_size = size as u64;
    t.decoded_size = t.encoded_size;
    t.content_type = "text/javascript".into();
    LAST.set(Some(Box::new(t)));
}
