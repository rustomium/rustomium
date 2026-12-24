//! Streamed requests of the renderer's pages and workers
//! (`rustomium_bindings::netstream`: `fetch()` response bodies and
//! `EventSource`).
//!
//! The request passes the same policy as `fetch()` / XHR ([`crate::netapi`]:
//! schemes, mixed content, forbidden headers, mode, credentials and cache
//! mode) and goes to the network service on this renderer's site-locked
//! connection with [`NetClient::start_streaming`], which enforces CORS and
//! the site lock as for any request. The service's events (head, body
//! chunks, end or failure) are routed by the client's dispatcher thread
//! straight to the creating runtime's inbox (the bindings'
//! [`StreamSink`]); opaque responses get no body. Flow control: the
//! request carries a credit ([`rustomium_net::FetchRequest::credit`]) that
//! the script renews as it consumes the body, so the service stops
//! reading the socket while the page does not read.
//!
//! Cancellation: dropping the [`StreamHandle`] (`N.netStreamAbort`, the
//! window discarded, the runtime gone) drops the [`FetchStream`], which
//! sends `ToNetwork::Cancel`: the service aborts the fetch task, and the
//! connection it was reading is closed.
//!
//! Requests with `keepalive` go on when their page goes away ([`KEPT`]).
//!
//! A page's requests go through its controlling service worker first (as
//! for `fetch()`); a worker's response arrives whole (head, one chunk,
//! end), and an unhandled request falls back to the network stream.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use rustomium_bindings::netstream::{StreamEvent, StreamHandle, StreamOptions, StreamSink};
use rustomium_net::{FetchEvent, FetchStream, NetClient};
use rustomium_script::NetRequest;
use rustomium_url::Url;

use crate::netapi::Prepared;

/// The running stream (set later when a service worker did not answer).
#[derive(Debug, Default)]
struct Slot {
    stream: Option<FetchStream>,
    /// The script aborted (a late network fallback must not start).
    aborted: bool,
    /// Outlives the page ([`KEPT`]).
    keepalive: bool,
    /// The server answered (or never will).
    answered: Arc<AtomicBool>,
}

#[derive(Debug)]
struct Handle(Arc<Mutex<Slot>>);

/// Unanswered requests with `keepalive` whose page is gone: dropped once
/// answered (nobody reads the response), too old, or too many.
static KEPT: Mutex<Vec<Kept>> = Mutex::new(Vec::new());
const MAX_KEPT: usize = 64;
const KEPT_FOR: Duration = Duration::from_secs(30);

#[derive(Debug)]
struct Kept {
    _stream: FetchStream,
    answered: Arc<AtomicBool>,
    since: Instant,
}

fn keep(stream: FetchStream, answered: Arc<AtomicBool>) {
    let mut kept = KEPT.lock().unwrap_or_else(PoisonError::into_inner);
    let gone: Vec<Kept> = kept
        .extract_if(.., |k| {
            k.answered.load(Ordering::Acquire) || k.since.elapsed() > KEPT_FOR
        })
        .collect();
    if kept.len() < MAX_KEPT {
        kept.push(Kept {
            _stream: stream,
            answered,
            since: Instant::now(),
        });
    }
    drop(kept);
    // Cancels them (outside the lock).
    drop(gone);
}

/// The renderer exits: waits, `limit` at most, for the answers to the
/// requests that outlive their page (it would cancel them).
pub(crate) fn finish_kept(limit: Duration) {
    let deadline = Instant::now() + limit;
    loop {
        let waiting = KEPT
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .iter()
            .any(|k| !k.answered.load(Ordering::Acquire));
        if !waiting || Instant::now() >= deadline {
            return;
        }
        std::thread::sleep(Duration::from_millis(2));
    }
}

thread_local! {
    /// The page of this thread is being unloaded: its service worker cannot
    /// answer any more.
    static UNLOADING: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Sets whether this thread's page is being unloaded.
pub(crate) fn set_unloading(on: bool) {
    UNLOADING.set(on);
}

impl StreamHandle for Handle {
    fn consumed(&self, bytes: u64) {
        if let Some(s) = &self.0.lock().unwrap_or_else(PoisonError::into_inner).stream {
            s.grant_credit(bytes);
        }
    }

    fn abort(&self) {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .keepalive = false;
    }
}

impl Drop for Handle {
    fn drop(&mut self) {
        let (stream, answered, keepalive) = {
            let mut slot = self.0.lock().unwrap_or_else(PoisonError::into_inner);
            slot.aborted = true;
            (slot.stream.take(), slot.answered.clone(), slot.keepalive)
        };
        if keepalive
            && !answered.load(Ordering::Acquire)
            && let Some(stream) = stream
        {
            keep(stream, answered);
            return;
        }
        // Cancels the fetch (outside the lock).
        drop(stream);
    }
}

use rustomium_bindings::netstream::send_whole;

/// A failed fetch as a stream error: fatal when trying again cannot help.
fn failure(e: &rustomium_net::NetError) -> StreamEvent {
    use rustomium_net::NetError as E;
    match e {
        E::InvalidUrl(_)
        | E::UnsupportedScheme(_)
        | E::InvalidRequest(_)
        | E::TooManyRedirects
        | E::RedirectNotAllowed
        | E::DataUrl
        | E::File(_)
        | E::Cors(_)
        | E::Blocked(_) => StreamEvent::fatal(e.to_string()),
        _ => StreamEvent::error(e.to_string()),
    }
}

/// Starts the network stream of `prepared`.
fn network(
    net: &NetClient,
    prepared: Prepared,
    options: &StreamOptions,
    sink: StreamSink,
    answered: Arc<AtomicBool>,
) -> FetchStream {
    let mut request = prepared.request.clone().with_credit(options.credit.max(1));
    if options.long_lived {
        request = request.with_long_lived();
    }
    let opaque = std::sync::atomic::AtomicBool::new(false);
    net.start_streaming(
        request,
        Arc::new(move |event| match event {
            FetchEvent::Head(head) => {
                answered.store(true, Ordering::Release);
                let r = crate::netapi::finish_head(&prepared, &head);
                opaque.store(
                    crate::netapi::is_opaque(&r),
                    std::sync::atomic::Ordering::Relaxed,
                );
                sink(StreamEvent::Head(r));
            }
            FetchEvent::Body(chunk) => {
                if !opaque.load(std::sync::atomic::Ordering::Relaxed) {
                    sink(StreamEvent::Chunk(chunk));
                }
            }
            FetchEvent::Timing(t) => sink(StreamEvent::Timing(t)),
            FetchEvent::Done => sink(StreamEvent::End),
            FetchEvent::Failed(e) => {
                answered.store(true, Ordering::Release);
                sink(failure(&e));
            }
        }),
    )
}

/// Starts a streamed request of a client (document or worker) at `client`;
/// with `intercept`, the page's controlling service worker sees it first.
pub(crate) fn start(
    net: &NetClient,
    client: &Url,
    request: &NetRequest,
    options: StreamOptions,
    sink: StreamSink,
    intercept: bool,
) -> Result<Box<dyn StreamHandle>, String> {
    let prepared = crate::netapi::prepare(client, request)?;
    let slot = Arc::new(Mutex::new(Slot {
        keepalive: prepared.keepalive,
        ..Slot::default()
    }));
    let answered = Arc::new(AtomicBool::new(false));
    slot.lock().unwrap_or_else(PoisonError::into_inner).answered = answered.clone();
    if let Some(r) = crate::netapi::data_response(&prepared) {
        match r {
            Ok(r) => send_whole(&sink, r),
            Err(e) => sink(StreamEvent::fatal(e)),
        }
        return Ok(Box::new(Handle(slot)));
    }
    if intercept && !prepared.skip_service_worker && !UNLOADING.get() {
        let asked = rustomium_base::load_timing::unix_us();
        let fallback = {
            let slot = slot.clone();
            let net = net.clone();
            let prepared = prepared.clone();
            let sink = sink.clone();
            let options = options.clone();
            let answered = answered.clone();
            move |answer: Option<Result<rustomium_script::NetResponse, String>>| match answer {
                Some(Ok(mut r)) => {
                    let of_type = r
                        .headers
                        .iter()
                        .find(|(k, _)| k.eq_ignore_ascii_case("content-type"));
                    r.timing = Some(Box::new(
                        rustomium_bindings::loadtiming::answered_by_worker(
                            &prepared.request.url,
                            asked,
                            r.status,
                            of_type.map(|(_, v)| v.clone()).unwrap_or_default(),
                            r.body.len() as u64,
                            crate::netapi::is_opaque(&r),
                        ),
                    ));
                    let checked = crate::workers::verify_worker_response(&prepared.request, &r);
                    if !slot.lock().unwrap_or_else(PoisonError::into_inner).aborted {
                        // A service worker's response is a basic one
                        // whatever its origin: filter it as the network's.
                        match checked {
                            Ok(()) => send_whole(&sink, r),
                            Err(e) => sink(StreamEvent::fatal(e)),
                        }
                    }
                }
                Some(Err(e)) => sink(StreamEvent::fatal(e)),
                None => {
                    let mut s = slot.lock().unwrap_or_else(PoisonError::into_inner);
                    if !s.aborted {
                        s.stream = Some(network(&net, prepared, &options, sink, answered));
                    }
                }
            }
        };
        if crate::workers::dispatch_to_controller(&prepared.request, Box::new(fallback)) {
            return Ok(Box::new(Handle(slot)));
        }
    }
    let stream = network(net, prepared, &options, sink, answered);
    slot.lock().unwrap_or_else(PoisonError::into_inner).stream = Some(stream);
    Ok(Box::new(Handle(slot)))
}
