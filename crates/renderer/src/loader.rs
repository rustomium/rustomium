//! Fetching the document and its subresources off the renderer's main
//! thread.
//!
//! Fetches run as tasks on a small Tokio runtime owned by the renderer.
//! Every load belongs to a *generation*; bumping the generation (new
//! navigation, stop) cancels the tasks of older generations, which drops
//! their network requests. Image decoding runs on the blocking pool so the
//! renderer thread only receives ready-to-paint bitmaps.

use std::sync::Arc;
use std::sync::mpsc;

use encoding_rs::Encoding;
use rustomium_base::load_timing::{LoadTiming, unix_us};
use rustomium_gfx::Image;
use rustomium_net::{FetchEvent, FetchRequest, NetClient, NetError, ResponseHead};
use tokio::sync::{Semaphore, watch};

use crate::document::ResourceRequest;
use crate::encoding;
use crate::image_decode;
use crate::protocol::ToRenderer;

/// Image downloads running at once (stylesheets and fonts are not limited).
const MAX_CONCURRENT_SUBRESOURCES: usize = 8;

/// How long an image download holds its turn: a slower one (a stalled ad
/// server, a large photo on a slow link) goes on without it, so a few of
/// them cannot hold up every other image of the page until they time out.
const IMAGE_TURN: std::time::Duration = std::time::Duration::from_millis(1500);

/// A step of the main document fetch.
#[derive(Debug)]
pub(crate) enum DocEvent {
    Head(Box<ResponseHead>),
    Body(Vec<u8>),
    Timing(Box<LoadTiming>),
    Done,
    Failed(NetError),
}

/// What a subresource is fetched for.
#[derive(Debug, Clone, Copy)]
pub(crate) enum ResourceKind {
    /// A stylesheet; decoded with the referring document's encoding as fallback.
    Stylesheet(&'static Encoding),
    /// An image, decoded to a bitmap.
    Image,
    /// A web font, decoded to OpenType (WOFF/WOFF2 are unpacked).
    Font,
}

/// A finished subresource.
#[derive(Debug)]
pub(crate) enum Payload {
    Stylesheet {
        text: String,
        url: String,
        /// The MIME type essence of the response, if it had one.
        content_type: Option<String>,
        /// The sheet parsed off the main thread (`text/css` responses).
        parsed: Option<Arc<rustomium_style::stylesheet::Stylesheet>>,
    },
    /// A decoded image, with the natural aspect ratio of an SVG image that
    /// has no natural size, and whether it is CORS-same-origin (not an
    /// opaque response): a canvas it is drawn into stays origin-clean.
    Image(Image, Option<f32>, bool),
    /// A decoded web font (OpenType data).
    Font(std::sync::Arc<Vec<u8>>),
    Failed(String),
    /// It does not match its integrity metadata: failed, and why, for the
    /// page's console.
    Refused(String),
}

/// A load with a result of its own event.
#[derive(Debug, Clone, Copy)]
pub(crate) enum Load {
    /// [`Event::Resource`].
    Resource(u64),
    /// [`Event::Script`].
    Script(rustomium_script::FetchId),
    /// [`Event::Frame`].
    Frame(rustomium_script::FetchId),
}

/// Everything the renderer's main loop reacts to.
#[derive(Debug)]
pub(crate) enum Event {
    Browser(ToRenderer),
    /// The frame clock's wake-up: a rendering opportunity is due (see
    /// `renderer::frame_clock`).
    FrameDue,
    /// The storage service sent events (see `rustomium_bindings::storage::pump`).
    Storage,
    /// Media job commands are queued (see `renderer::media::JobBroker`).
    MediaJobs,
    /// A media player's event (from the media process's link).
    Media(rustomium_media::MediaToRenderer),
    BrowserGone,
    Doc {
        generation: u64,
        event: DocEvent,
    },
    Resource {
        generation: u64,
        key: u64,
        payload: Payload,
    },
    /// When the steps of a load happened, right before its result.
    Timed {
        generation: u64,
        load: Load,
        timing: Box<LoadTiming>,
    },
    /// The page icon at `url` arrived, decoded (`None`: failed).
    Favicon {
        generation: u64,
        url: String,
        image: Option<rustomium_gfx::RgbaImage>,
    },
    /// A classic script arrived (`None`: failed).
    Script {
        generation: u64,
        id: rustomium_script::FetchId,
        body: Option<String>,
        /// Why it was refused, if it does not match its integrity
        /// metadata (for the page's console).
        refused: Option<String>,
    },
    /// A frame's response is a PDF (shown by the viewer, see
    /// `Document::frame_pdf_loaded`).
    FramePdf {
        generation: u64,
        id: rustomium_script::FetchId,
        /// The final URL.
        url: String,
        bytes: Vec<u8>,
    },
    /// A frame document arrived (`None`: failed or not displayable).
    Frame {
        generation: u64,
        id: rustomium_script::FetchId,
        /// The decoded document.
        result: Option<rustomium_script::FrameDocument>,
    },
    /// The form submission to a frame was redirected to another site.
    FrameRedirected {
        generation: u64,
        id: rustomium_script::FetchId,
        url: String,
        keeps_body: bool,
    },
    /// A `fetch()` / XHR response.
    Net {
        generation: u64,
        id: u64,
        result: Result<rustomium_script::NetResponse, String>,
    },
}

/// What a frame's response becomes.
enum FrameResult {
    Document(Box<rustomium_script::FrameDocument>),
    /// A PDF: final URL and body.
    Pdf(String, Vec<u8>),
    /// To another site: the URL, and whether the body goes along.
    Redirected(String, bool),
}

/// Whether a redirect with this status keeps the method and the body.
pub(crate) fn keeps_body(status: u16) -> bool {
    matches!(status, 307 | 308)
}

/// `request` as the `POST` of a form. `lock`: the site of this process, if
/// another one can go on where a redirect leaves it (then this one never
/// asks there: a submission must not be sent twice).
pub(crate) fn with_post(
    request: FetchRequest,
    post: rustomium_bindings::submission::PostBody,
    lock: Option<&rustomium_net::SiteLock>,
) -> FetchRequest {
    let here = lock
        .is_some_and(|l| rustomium_url::Url::parse(&request.url).is_ok_and(|url| l.contains(&url)));
    let request = request
        .with_method("POST")
        .with_header("content-type", &post.content_type)
        .with_body(post.body);
    if here {
        request.with_redirect(rustomium_net::RedirectMode::WithinSite)
    } else {
        request
    }
}

pub(crate) struct Loader {
    runtime: tokio::runtime::Runtime,
    net: NetClient,
    events: mpsc::Sender<Event>,
    generation: watch::Sender<u64>,
    permits: Arc<Semaphore>,
    /// Speculative fetches started by the preload scanner, by URL (see
    /// [`Loader::preload`]).
    preloads: std::sync::Mutex<std::collections::HashMap<String, Preload>>,
    /// Counts the results that become page tasks (scripts, frame
    /// documents, `fetch()` / XHR responses) sent so far: the page's run of
    /// tasks ends early once it moves on (see [`Loader::task_results`]).
    task_results: Arc<std::sync::atomic::AtomicU64>,
    /// The parsed stylesheets of the last documents.
    sheets: Arc<crate::sheet_cache::SheetCache>,
}

/// Checks a response against the integrity metadata of its request (empty:
/// none); `Err` is the reason for the page's console.
pub(crate) fn check_integrity(
    response: &rustomium_net::Response,
    integrity: &str,
) -> Result<(), String> {
    use rustomium_net::ResponseType;
    let opaque = matches!(
        response.response_type,
        ResponseType::Opaque | ResponseType::OpaqueRedirect
    );
    rustomium_bindings::integrity::check(integrity, &response.url, opaque, &response.body)
}

/// Whether a response has a JSON MIME type (JSON modules need one).
pub(crate) fn is_json(response: &rustomium_net::Response) -> bool {
    let mime = response.headers.get_combined("content-type");
    mime.is_some_and(|m| rustomium_script::workers::is_json_mime(&m))
}

type Fetched = Result<rustomium_net::Response, NetError>;

/// The timing of the request for `url`, asked for at `started`, with the
/// result `fetched`.
pub(crate) fn timing_of(url: &str, started: u64, fetched: &mut Fetched) -> Box<LoadTiming> {
    use rustomium_bindings::loadtiming;
    match fetched {
        Ok(r) => match r.timing.take() {
            Some(t) => Box::new(t.asked_at(started)),
            // (No fetch of the network service: the page's service worker.)
            None => Box::new(loadtiming::answered_by_worker(
                url,
                started,
                r.status,
                r.headers.get_combined("content-type").unwrap_or_default(),
                r.body.len() as u64,
                r.response_type == rustomium_net::ResponseType::Opaque,
            )),
        },
        Err(_) => Box::new(loadtiming::failed(url, started)),
    }
}

/// The MIME type essence and the decoded text of the response for a
/// stylesheet.
fn sheet_text(
    response: &rustomium_net::Response,
    environment: &'static Encoding,
) -> (Option<String>, String) {
    let mime = response.mime_type();
    let charset = mime
        .as_ref()
        .and_then(|m| m.parameter("charset").map(str::to_owned));
    let text = encoding::decode_stylesheet(&response.body, charset.as_deref(), Some(environment));
    (mime.as_ref().map(|m| m.essence()), text)
}

/// A speculative fetch: its request and (once done) its result.
#[derive(Debug)]
struct Preload {
    request: FetchRequest,
    result: watch::Receiver<Option<Fetched>>,
}

/// Waits for a preload's result.
async fn preloaded(mut rx: watch::Receiver<Option<Fetched>>) -> Fetched {
    match rx.wait_for(Option::is_some).await {
        Ok(v) => v.clone().expect("checked"),
        Err(_) => Err(NetError::Cancelled),
    }
}

/// Runs `work` holding `permit` for at most `turn`; after that the permit
/// goes back (the next waiting download starts) and `work` goes on.
async fn with_turn<T>(
    permit: tokio::sync::SemaphorePermit<'_>,
    turn: std::time::Duration,
    work: impl std::future::Future<Output = T>,
) -> T {
    tokio::pin!(work);
    let out = tokio::select! {
        r = &mut work => Some(r),
        () = tokio::time::sleep(turn) => None,
    };
    drop(permit);
    match out {
        Some(r) => r,
        None => work.await,
    }
}

impl std::fmt::Debug for Loader {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Loader").finish_non_exhaustive()
    }
}

/// Resolves when the current generation is no longer `generation`.
async fn cancelled(mut rx: watch::Receiver<u64>, generation: u64) {
    while *rx.borrow_and_update() == generation {
        if rx.changed().await.is_err() {
            return;
        }
    }
}

impl Loader {
    pub(crate) fn new(net: NetClient, events: mpsc::Sender<Event>) -> std::io::Result<Loader> {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .max_blocking_threads(4)
            .thread_name("rustomium-renderer-io")
            .enable_time()
            .build()?;
        Ok(Loader {
            runtime,
            net,
            events,
            generation: watch::Sender::new(0),
            permits: Arc::new(Semaphore::new(MAX_CONCURRENT_SUBRESOURCES)),
            preloads: std::sync::Mutex::default(),
            task_results: Arc::default(),
            sheets: Arc::default(),
        })
    }

    /// The document of `generation` came to rest: the parsed stylesheets
    /// of earlier ones that it did not use go.
    pub(crate) fn forget_sheets_before(&self, generation: u64) {
        self.sheets.forget_before(generation);
    }

    /// The count of results sent that become page tasks (incremented after
    /// each is queued): a run of page tasks stops between two tasks once
    /// it changes, so a script that arrived does not wait behind a long
    /// run of timers (HTML: the event loop picks among its task sources;
    /// networking ones should not starve).
    pub(crate) fn task_results(&self) -> Arc<std::sync::atomic::AtomicU64> {
        self.task_results.clone()
    }

    /// Starts a new generation, cancelling everything older.
    pub(crate) fn set_generation(&self, generation: u64) {
        self.generation.send_replace(generation);
        self.preloads
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clear();
    }

    /// Starts a speculative fetch of `request` (found by the preload
    /// scanner) unless one for its URL is running. The parser's own
    /// request for the resource takes the result if it is identical.
    ///
    /// A stylesheet is parsed at once, for [`Loader::fetch_resource`] to
    /// find: the page asks for it only when its main thread gets to it
    /// (`environment`: the encoding of the document).
    pub(crate) fn preload(
        &self,
        generation: u64,
        request: FetchRequest,
        environment: &'static Encoding,
    ) {
        let mut preloads = self
            .preloads
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if preloads.contains_key(&request.url) {
            return;
        }
        let (tx, rx) = watch::channel(None);
        preloads.insert(
            request.url.clone(),
            Preload {
                request: request.clone(),
                result: rx,
            },
        );
        drop(preloads);
        crate::stats::count_preload(false);
        let net = self.net.clone();
        let cancel = self.generation.subscribe();
        let sw = crate::workers::interception();
        let sheets =
            (request.destination == rustomium_net::Destination::Style).then(|| self.sheets.clone());
        self.runtime.spawn(async move {
            let work = crate::workers::fetch(&net, sw.as_deref(), generation, request);
            let result = tokio::select! {
                r = work => r,
                () = cancelled(cancel, generation) => return,
            };
            let sheet = match (&result, sheets) {
                (Ok(r), Some(sheets))
                    if r.ok() && crate::sheet_cache::worth_keeping(r.body.len()) =>
                {
                    Some((r.clone(), sheets))
                }
                _ => None,
            };
            let _ = tx.send(Some(result));
            if let Some((response, sheets)) = sheet {
                tokio::task::spawn_blocking(move || {
                    let (essence, text) = sheet_text(&response, environment);
                    if essence.as_deref() == Some("text/css") {
                        sheets.parse(generation, &response.url, &text);
                    }
                });
            }
        });
    }

    /// The preload for exactly `request`, if any (taken: used once).
    fn take_preload(&self, request: &FetchRequest) -> Option<watch::Receiver<Option<Fetched>>> {
        let mut preloads = self
            .preloads
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if preloads.get(&request.url)?.request != *request {
            return None;
        }
        crate::stats::count_preload(true);
        preloads.remove(&request.url).map(|p| p.result)
    }

    /// Streams the main document.
    pub(crate) fn fetch_document(&self, generation: u64, request: FetchRequest) {
        let net = self.net.clone();
        let events = self.events.clone();
        let cancel = self.generation.subscribe();
        self.runtime.spawn(async move {
            let mut handle = net.start(request);
            let stop = cancelled(cancel, generation);
            tokio::pin!(stop);
            loop {
                let event = tokio::select! {
                    e = handle.next_event() => e,
                    () = &mut stop => return,
                };
                let Some(event) = event else { return };
                let (event, last) = match event {
                    FetchEvent::Head(h) => (DocEvent::Head(Box::new(h)), false),
                    FetchEvent::Body(b) => (DocEvent::Body(b), false),
                    FetchEvent::Timing(t) => (DocEvent::Timing(t), false),
                    FetchEvent::Done => (DocEvent::Done, true),
                    FetchEvent::Failed(e) => (DocEvent::Failed(e), true),
                };
                if events.send(Event::Doc { generation, event }).is_err() || last {
                    return;
                }
            }
        });
    }

    /// Fetches a classic script; the body is decoded with the BOM, the
    /// `charset` parameter or the document's encoding. A response that does
    /// not match the `integrity` metadata (if not empty) is a failure.
    pub(crate) fn fetch_script(
        &self,
        generation: u64,
        id: rustomium_script::FetchId,
        request: FetchRequest,
        fallback: &'static Encoding,
        integrity: String,
    ) {
        let net = self.net.clone();
        let events = self.events.clone();
        let results = self.task_results.clone();
        let cancel = self.generation.subscribe();
        // A controlled page's requests go through its service worker.
        let sw = crate::workers::interception();
        let pre = self.take_preload(&request);
        let json = request.destination == rustomium_net::Destination::Json;
        let (url, started) = (request.url.clone(), unix_us());
        self.runtime.spawn(async move {
            // The script, or why it was refused (`None`: another failure).
            let work = async {
                let mut fetched = match pre {
                    Some(rx) => preloaded(rx).await,
                    None => crate::workers::fetch(&net, sw.as_deref(), generation, request).await,
                };
                let _ = events.send(Event::Timed {
                    generation,
                    load: Load::Script(id),
                    timing: timing_of(&url, started, &mut fetched),
                });
                let response = fetched.map_err(|_| None)?;
                if !response.ok() {
                    return Err(None);
                }
                check_integrity(&response, &integrity).map_err(Some)?;
                if json && !is_json(&response) {
                    return Err(Some(format!("{}: not a JSON MIME type", response.url)));
                }
                let charset = response
                    .mime_type()
                    .and_then(|m| m.parameter("charset").map(str::to_owned));
                Ok(encoding::decode_script(
                    &response.body,
                    charset.as_deref(),
                    fallback,
                ))
            };
            let (body, refused) = tokio::select! {
                r = work => match r {
                    Ok(body) => (Some(body), None),
                    Err(refused) => (None, refused),
                },
                () = cancelled(cancel, generation) => return,
            };
            crate::view::script_trace("Script body received", id, "");
            let _ = events.send(Event::Script {
                generation,
                id,
                body,
                refused,
            });
            results.fetch_add(1, std::sync::atomic::Ordering::Release);
        });
    }

    /// Fetches a frame document (`<iframe src>`): HTML or XML only, decoded
    /// with the HTML encoding sniffing rules. `X-Frame-Options: DENY` (and
    /// `SAMEORIGIN` from another origin than `top_origin`) blocks it.
    pub(crate) fn fetch_frame(
        &self,
        generation: u64,
        id: rustomium_script::FetchId,
        request: FetchRequest,
        top_origin: String,
        ancestors: Vec<String>,
    ) {
        let net = self.net.clone();
        let events = self.events.clone();
        let results = self.task_results.clone();
        let cancel = self.generation.subscribe();
        // A frame navigation goes through the service worker controlling
        // its URL, if any.
        let sw = crate::workers::interception();
        let (url, started) = (request.url.clone(), unix_us());
        self.runtime.spawn(async move {
            let work = async {
                let mut fetched =
                    crate::workers::fetch_navigation(&net, sw.as_deref(), request).await;
                let _ = events.send(Event::Timed {
                    generation,
                    load: Load::Frame(id),
                    timing: timing_of(&url, started, &mut fetched),
                });
                let response = fetched.ok()?;
                if response.response_type == rustomium_net::ResponseType::Elsewhere {
                    let keeps_body = keeps_body(response.status);
                    return Some(FrameResult::Redirected(response.url, keeps_body));
                }
                if !response.ok() {
                    return None;
                }
                let policies = crate::workers::policies_of(&response);
                // (`frame-ancestors` replaces it: the page checks that.)
                if !policies.csp.overrides_frame_options()
                    && let Some(xfo) = response.headers.get("x-frame-options")
                {
                    let v = xfo.trim().to_ascii_lowercase();
                    let same = rustomium_url::Url::parse(&response.url)
                        .is_ok_and(|u| u.origin().ascii_serialization() == top_origin);
                    if v == "deny" || (v == "sameorigin" && !same) {
                        return None;
                    }
                }
                let mime = response.mime_type();
                let essence = mime.as_ref().map(|m| m.essence()).unwrap_or_default();
                // A PDF (not an attachment) goes to the viewer.
                if crate::pdf::is_pdf_mime(&essence)
                    && !response
                        .headers
                        .get("content-disposition")
                        .is_some_and(|d| {
                            d.split(';')
                                .next()
                                .is_some_and(|t| t.trim().eq_ignore_ascii_case("attachment"))
                        })
                {
                    // (The viewer is not the response's document: checked
                    // here.)
                    if policies.csp.frame_ancestors(&ancestors).blocked {
                        return None;
                    }
                    return Some(FrameResult::Pdf(response.url, response.body));
                }
                let displayable = essence.is_empty()
                    || matches!(
                        essence.as_str(),
                        "text/html"
                            | "application/xhtml+xml"
                            | "text/xml"
                            | "application/xml"
                            | "image/svg+xml"
                    );
                if !displayable {
                    return None;
                }
                let charset = mime
                    .as_ref()
                    .and_then(|m| m.parameter("charset").map(str::to_owned));
                let xml = essence == "text/xml"
                    || essence == "application/xml"
                    || essence.ends_with("+xml");
                let (source, decode_error, used) = if xml {
                    encoding::decode_xml(&response.body, charset.as_deref())
                } else {
                    let sniffed = encoding::sniff_html(
                        &response.body[..response.body.len().min(encoding::PRESCAN_BYTES)],
                        charset.as_deref(),
                    );
                    let (text, _, _) = sniffed.encoding.decode(&response.body);
                    (text.into_owned(), None, sniffed.encoding)
                };
                Some(FrameResult::Document(Box::new(
                    rustomium_script::FrameDocument {
                        policies,
                        url: response.url,
                        source,
                        content_type: (!essence.is_empty()).then_some(essence),
                        decode_error,
                        encoding: (used != encoding_rs::UTF_8).then(|| used.name()),
                        timing: None,
                    },
                )))
            };
            let result = tokio::select! {
                r = work => r,
                () = cancelled(cancel, generation) => return,
            };
            let _ = events.send(match result {
                Some(FrameResult::Pdf(url, bytes)) => Event::FramePdf {
                    generation,
                    id,
                    url,
                    bytes,
                },
                Some(FrameResult::Document(d)) => Event::Frame {
                    generation,
                    id,
                    result: Some(*d),
                },
                Some(FrameResult::Redirected(url, keeps_body)) => Event::FrameRedirected {
                    generation,
                    id,
                    url,
                    keeps_body,
                },
                None => Event::Frame {
                    generation,
                    id,
                    result: None,
                },
            });
            results.fetch_add(1, std::sync::atomic::Ordering::Release);
        });
    }

    /// Runs a `fetch()` / XHR request that passed the policy.
    pub(crate) fn fetch_api(&self, generation: u64, id: u64, prepared: crate::netapi::Prepared) {
        let net = self.net.clone();
        let events = self.events.clone();
        let results = self.task_results.clone();
        let cancel = self.generation.subscribe();
        let sw = crate::workers::interception().filter(|_| !prepared.skip_service_worker);
        self.runtime.spawn(async move {
            let trace = std::env::var_os("RUSTOMIUM_TRACE_RENDERER").is_some();
            let work = async {
                let started = std::time::Instant::now();
                let asked = unix_us();
                let request = &prepared.request;
                if trace {
                    eprintln!(
                        "rustomium-renderer: fetch #{id} {} {} (mode {:?}, credentials {:?})",
                        request.method, request.url, request.mode, request.credentials
                    );
                }
                let mut fetched =
                    crate::workers::fetch(&net, sw.as_deref(), generation, request.clone()).await;
                let timing = timing_of(&request.url, asked, &mut fetched);
                let result = match fetched {
                    Ok(r) => crate::netapi::finish(&prepared, r).map(|mut r| {
                        r.timing = Some(timing);
                        r
                    }),
                    Err(e) => Err(e.to_string()),
                };
                if trace {
                    let ms = started.elapsed().as_millis();
                    match &result {
                        Ok(r) => eprintln!(
                            "rustomium-renderer: fetch #{id} -> {} {} ({} bytes, {ms} ms)",
                            r.status,
                            r.kind,
                            r.body.len()
                        ),
                        Err(e) => {
                            eprintln!("rustomium-renderer: fetch #{id} failed: {e} ({ms} ms)")
                        }
                    }
                }
                result
            };
            let result = tokio::select! {
                r = work => r,
                () = cancelled(cancel, generation) => return,
            };
            let _ = events.send(Event::Net {
                generation,
                id,
                result,
            });
            results.fetch_add(1, std::sync::atomic::Ordering::Release);
        });
    }

    /// Fetches (and for images, decodes) a subresource. Returns whether the
    /// response is here already (a finished preload).
    pub(crate) fn fetch_resource(&self, generation: u64, resource: ResourceRequest) -> bool {
        let ResourceRequest {
            key,
            request,
            kind,
            integrity,
        } = resource;
        let net = self.net.clone();
        let events = self.events.clone();
        let cancel = self.generation.subscribe();
        let permits = self.permits.clone();
        let sw = crate::workers::interception();
        let pre = match kind {
            ResourceKind::Stylesheet(_) => self.take_preload(&request),
            ResourceKind::Image | ResourceKind::Font => None,
        };
        let here = pre.as_ref().is_some_and(|rx| rx.borrow().is_some());
        let (url, started) = (request.url.clone(), unix_us());
        let sheets = self.sheets.clone();
        self.runtime.spawn(async move {
            let work = async {
                // Images take turns; stylesheets and fonts (render-blocking,
                // few) never wait behind them.
                let permit = match kind {
                    ResourceKind::Image => permits.acquire().await.ok(),
                    ResourceKind::Stylesheet(_) | ResourceKind::Font => None,
                };
                let fetch = async {
                    match pre {
                        Some(rx) => preloaded(rx).await,
                        None => {
                            crate::workers::fetch(&net, sw.as_deref(), generation, request).await
                        }
                    }
                };
                let mut fetched = match permit {
                    Some(permit) => with_turn(permit, IMAGE_TURN, fetch).await,
                    None => fetch.await,
                };
                let _ = events.send(Event::Timed {
                    generation,
                    load: Load::Resource(key),
                    timing: timing_of(&url, started, &mut fetched),
                });
                let response = match fetched {
                    Ok(r) => r,
                    Err(e) => return Payload::Failed(e.to_string()),
                };
                // (Decoding runs on the blocking pool without a turn; the
                // next download may start meanwhile.)
                if !response.ok() {
                    return Payload::Failed(format!("HTTP {}", response.status));
                }
                if let Err(why) = check_integrity(&response, &integrity) {
                    return Payload::Refused(why);
                }
                match kind {
                    ResourceKind::Stylesheet(environment) => {
                        let (content_type, text) = sheet_text(&response, environment);
                        // Parsed on the blocking pool: a page's sheets
                        // parse in parallel, while the main thread runs
                        // scripts (GitHub: 2.5 MB of CSS, about 45 ms).
                        let (text, parsed) = match content_type.as_deref() {
                            Some("text/css") => {
                                let url = response.url.clone();
                                let parse = tokio::task::spawn_blocking(move || {
                                    let sheet = sheets.parse(generation, &url, &text);
                                    (text, sheet)
                                });
                                match parse.await {
                                    Ok((text, sheet)) => (text, Some(sheet)),
                                    Err(_) => {
                                        return Payload::Failed("stylesheet parser crashed".into());
                                    }
                                }
                            }
                            _ => (text, None),
                        };
                        Payload::Stylesheet {
                            text,
                            url: response.url,
                            content_type,
                            parsed,
                        }
                    }
                    ResourceKind::Font => {
                        let body = response.body;
                        let decoded = tokio::task::spawn_blocking(move || {
                            rustomium_text::decode_web_font(&body)
                        })
                        .await;
                        match decoded {
                            Ok(Ok(sfnt)) => Payload::Font(std::sync::Arc::new(sfnt)),
                            Ok(Err(e)) => Payload::Failed(e.to_string()),
                            Err(_) => Payload::Failed("font decoder crashed".into()),
                        }
                    }
                    ResourceKind::Image => {
                        let clean = response.response_type != rustomium_net::ResponseType::Opaque;
                        let body = response.body;
                        let decoded =
                            tokio::task::spawn_blocking(move || image_decode::decode_image(&body))
                                .await;
                        match decoded {
                            Ok(Ok((img, ratio))) => Payload::Image(img, ratio, clean),
                            Ok(Err(e)) => Payload::Failed(e.to_string()),
                            Err(_) => Payload::Failed("image decoder crashed".into()),
                        }
                    }
                }
            };
            let payload = tokio::select! {
                p = work => p,
                () = cancelled(cancel, generation) => return,
            };
            let _ = events.send(Event::Resource {
                generation,
                key,
                payload,
            });
        });
        here
    }

    /// Fetches and decodes the page icon (see [`crate::favicon`]); it
    /// takes no image turn and does not go through service workers (as in
    /// Chrome, where the browser fetches icons).
    pub(crate) fn fetch_favicon(&self, generation: u64, request: FetchRequest) {
        let net = self.net.clone();
        let events = self.events.clone();
        let cancel = self.generation.subscribe();
        let url = request.url.clone();
        self.runtime.spawn(async move {
            let work = async {
                let response = crate::workers::fetch(&net, None, generation, request)
                    .await
                    .ok()
                    .filter(rustomium_net::Response::ok)?;
                let body = response.body;
                tokio::task::spawn_blocking(move || crate::favicon::decode(&body))
                    .await
                    .ok()
                    .flatten()
            };
            let image = tokio::select! {
                i = work => i,
                () = cancelled(cancel, generation) => return,
            };
            let _ = events.send(Event::Favicon {
                generation,
                url,
                image,
            });
        });
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    fn runtime() -> tokio::runtime::Runtime {
        tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .unwrap()
    }

    #[test]
    fn a_slow_download_gives_its_turn_back() {
        runtime().block_on(async {
            let permits = Semaphore::new(1);
            let permit = permits.acquire().await.unwrap();
            let slow = with_turn(permit, Duration::from_millis(30), async {
                tokio::time::sleep(Duration::from_millis(300)).await;
                "slow"
            });
            // The next download gets the permit while the slow one runs.
            let next = async {
                let started = std::time::Instant::now();
                let _p = permits.acquire().await.unwrap();
                started.elapsed()
            };
            let (slow, waited) = tokio::join!(slow, next);
            assert_eq!(slow, "slow");
            assert!(waited < Duration::from_millis(250), "waited {waited:?}");
        });
    }

    #[test]
    fn a_quick_download_returns_its_permit_when_done() {
        runtime().block_on(async {
            let permits = Semaphore::new(1);
            let permit = permits.acquire().await.unwrap();
            let r = with_turn(permit, Duration::from_secs(60), async { 7 }).await;
            assert_eq!(r, 7);
            assert_eq!(permits.available_permits(), 1);
        });
    }
}
