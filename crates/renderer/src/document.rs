//! One loaded document: decoding, incremental parsing (with or without
//! scripts), subresource discovery, and the hand-off to the style → layout
//! → paint [`Engine`].
//!
//! The document does not fetch anything itself: discovery returns
//! [`ResourceRequest`]s for the renderer to start, and finished resources
//! come back through [`Document::resource_loaded`]. With JavaScript on, the
//! document is a [`rustomium_script::Page`] (parser with script execution,
//! event loop, DOM bindings); its requests (script fetches, `fetch()`,
//! navigations) are queued in the shared [`Outbox`](crate::view::Outbox)
//! for the renderer. With JavaScript off (or for internal pages), the HTML
//! parser builds the DOM directly with the scripting flag off, so
//! `<noscript>` content shows.

use std::cell::{Ref, RefCell};
use std::collections::{HashMap, HashSet};
use std::ops::Deref;
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use encoding_rs::{Encoding, UTF_8};
use rustomium_base::load_timing::LoadTiming;
use rustomium_bindings::csp::{self, Effective, PolicyList};
use rustomium_dom::{Dom, DomChange, Namespace, NodeData, NodeId, OwnedDomSink};
use rustomium_gfx::Image;
use rustomium_html_parser::{HtmlParser, TreeBuilderOptions};
use rustomium_layout::Size;
use rustomium_net::{Destination, FetchRequest, Initiator, NetClient, NetError, Purpose};
use rustomium_script::{FetchId, FrameContent, FrameDocument, Page, PageOptions};
use rustomium_style::computed::{ColorScheme, Device};
use rustomium_style::media::{MediaContext, MediaQueryList};
use rustomium_style::stylesheet::{ImportSource, Origin, Stylesheet, UrlModifiers};
use rustomium_text::FontContext;
use rustomium_url::Url;

use crate::answer::FrameBody;
use crate::encoding::{self, PRESCAN_BYTES, StreamDecoder};
use crate::engine::{Engine, Rendered};
use crate::forms::with_shadow_trees;
use crate::loader::{Payload, ResourceKind};
use crate::protocol::{NavigationId, Viewport};
use crate::srcset;
use crate::view::{RendererView, ScriptHost, SharedOutbox};

/// [`with_cors`] of a request a document of `origin` makes (a frame's may
/// not be the page's).
pub(crate) fn from_origin(
    mut request: FetchRequest,
    origin: &str,
    cors: rustomium_script::CorsSetting,
) -> FetchRequest {
    if request.origin.is_some() {
        request.origin = Some(origin.to_owned());
    }
    with_cors(request, cors)
}

/// Applies a CORS setting (`crossorigin`, module scripts) to a subresource
/// request: CORS mode, enforced by the network service. `file:` requests
/// (local pages) are left alone.
pub(crate) fn with_cors(
    mut request: FetchRequest,
    cors: rustomium_script::CorsSetting,
) -> FetchRequest {
    use rustomium_script::CorsSetting;
    if request.origin.is_none() || cors == CorsSetting::NoCors {
        return request;
    }
    request.mode = rustomium_net::RequestMode::Cors;
    request.credentials = if cors == CorsSetting::UseCredentials {
        rustomium_net::CredentialsMode::Include
    } else {
        rustomium_net::CredentialsMode::SameOrigin
    };
    request
}

/// An `@import` to load.
struct Import {
    owner: NodeId,
    doc: NodeId,
    url: Url,
    /// The sheet with the rule: its key and URL (`None`: a `<style>`
    /// element's).
    parent: Option<(u64, Url)>,
    /// How to request it.
    modifiers: UrlModifiers,
    /// Whether it holds up rendering (for its Resource Timing entry).
    blocks: bool,
}

/// The `Referer` of a request that `from` makes to `url`
/// (`strict-origin-when-cross-origin`).
fn referrer_of(from: &Url, url: &Url) -> Option<String> {
    if url.origin() == from.origin() {
        let mut r = from.without_fragment();
        r.set_username("");
        r.set_password("");
        return Some(r.href());
    }
    let downgrade = from.scheme() == "https" && url.scheme() == "http";
    (!downgrade).then(|| format!("{}/", from.origin().ascii_serialization()))
}

/// The `Referer` of a request that `from` makes to `url` with a referrer
/// policy.
///
/// <https://w3c.github.io/webappsec-referrer-policy/#determine-requests-referrer>
fn referrer_with(policy: &str, from: &Url, url: &Url) -> Option<String> {
    let origin = || Some(format!("{}/", from.origin().ascii_serialization()));
    // (What a page sends to itself is the whole URL.)
    let full = || referrer_of(from, from);
    let same = url.origin() == from.origin();
    let downgrade = from.scheme() == "https" && url.scheme() == "http";
    match policy {
        "no-referrer" => None,
        "same-origin" if !same => None,
        "strict-origin" | "no-referrer-when-downgrade" if downgrade => None,
        "origin" | "strict-origin" => origin(),
        "origin-when-cross-origin" if !same => origin(),
        "same-origin"
        | "origin-when-cross-origin"
        | "no-referrer-when-downgrade"
        | "unsafe-url" => full(),
        _ => referrer_of(from, url),
    }
}

/// Most stylesheets (including imports) loaded per document (the page's
/// and each frame document's count separately).
const MAX_STYLESHEETS: usize = 64;
/// Deepest `@import` chain followed.
const MAX_IMPORT_DEPTH: u32 = 8;
/// Most images loaded per document (the page's and each frame
/// document's count separately; CSS images count apart).
const MAX_IMAGES: usize = 512;
/// Largest non-HTML text body shown.
pub(crate) const MAX_TEXT_BODY: usize = 8 * 1024 * 1024;
/// How long render-blocking stylesheets may delay the first paint.
pub(crate) const STYLESHEET_TIMEOUT: Duration = Duration::from_millis(3000);

/// [`STYLESHEET_TIMEOUT`], or `RUSTOMIUM_STYLESHEET_TIMEOUT_MS` (tests).
pub(crate) fn stylesheet_timeout() -> Duration {
    static TIMEOUT: std::sync::LazyLock<Duration> = std::sync::LazyLock::new(|| {
        std::env::var("RUSTOMIUM_STYLESHEET_TIMEOUT_MS")
            .ok()
            .and_then(|v| v.parse().ok())
            .map_or(STYLESHEET_TIMEOUT, Duration::from_millis)
    });
    *TIMEOUT
}
/// How long page tasks give way to a first paint that only waits for the
/// parse of stylesheets that already arrived (from the last arrival; a
/// sheet of 3 MB takes about 100 ms).
const ARRIVED_SHEETS_HOLD: Duration = Duration::from_millis(250);
/// How long a slow document may delay the first paint while parsing (a
/// quick one is painted once, when it is complete).
pub(crate) const PARSE_PAINT_DELAY: Duration = Duration::from_millis(100);
/// JS heap limit per document (live cells).
const SCRIPT_HEAP_LIMIT: usize = 24_000_000;
/// Console messages kept per document.
const MAX_CONSOLE: usize = 1000;
/// Longest console message text kept for DevTools (bytes).
const MAX_CONSOLE_TEXT: usize = 16 * 1024;

/// See [`Document::favicon`].
#[derive(Debug)]
struct FaviconMemo {
    links: Vec<crate::favicon::IconLink>,
    parse_done: bool,
    url: Url,
    base: Url,
    result: Option<Rc<(Url, String)>>,
}

/// A console message kept for DevTools sessions that enable `Runtime`
/// later (Chrome replays the messages logged before DevTools opened).
#[derive(Debug, Clone)]
pub(crate) struct ConsoleEntry {
    /// `log`, `warn`, `error`, …
    pub(crate) level: String,
    /// The text (at most [`MAX_CONSOLE_TEXT`] bytes).
    pub(crate) text: String,
    /// Script URL, line and column (1-based).
    pub(crate) source: Option<(String, u32, u32)>,
}

/// How the response body is turned into a document.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum BodyKind {
    /// Parse as HTML.
    Html,
    /// Show as plain text.
    Text,
    /// An image, shown once complete.
    Image,
    /// A PDF, shown by the viewer once complete (`crate::pdf`).
    Pdf,
    /// Not displayable; the document was replaced by an internal page.
    Ignore,
}

/// What a document needs from its renderer.
#[derive(Clone)]
pub(crate) struct DocumentContext {
    pub(crate) fonts: Rc<RefCell<FontContext>>,
    pub(crate) viewport: Viewport,
    pub(crate) net: NetClient,
    pub(crate) javascript: bool,
    pub(crate) logging: bool,
    /// Embedder settings (host bridge, console forwarding).
    pub(crate) embedder: crate::protocol::EmbedderSettings,
    /// The renderer's storage connection (Web Storage, IndexedDB, caches).
    pub(crate) storage: Option<rustomium_storage::StorageClient>,
    /// Reports slow script tasks to the browser (the `after` threshold is
    /// replaced by [`crate::ScriptLimits::current`]).
    pub(crate) slow_script: Option<rustomium_script::SlowScriptNotice>,
    /// The page is hidden (see [`crate::protocol::ToRenderer::SetHidden`]).
    pub(crate) hidden: bool,
    /// Out-of-process iframes (`None`: frames stay in this renderer).
    pub(crate) oopif: Option<crate::renderer::oopif::PageOopif>,
}

enum StaticTree {
    Parsing(Box<HtmlParser<OwnedDomSink>>),
    Done(Box<OwnedDomSink>),
    /// Transient state while switching.
    Empty,
}

enum Tree {
    /// Parsed without scripts.
    Static(StaticTree),
    /// A scripted page.
    Scripted(Box<Page>),
}

/// Shared access to a document's DOM.
pub(crate) enum DomRef<'a> {
    Plain(&'a Dom),
    Shared(Ref<'a, Dom>),
}

impl Deref for DomRef<'_> {
    type Target = Dom;
    fn deref(&self) -> &Dom {
        match self {
            DomRef::Plain(d) => d,
            DomRef::Shared(d) => d,
        }
    }
}

enum Input {
    Html {
        sniff: Vec<u8>,
        decoder: Option<StreamDecoder>,
    },
    Text(Vec<u8>),
    Image(Vec<u8>),
    /// PDF bytes (whole file; `None` once over the size limit).
    Pdf(Option<Vec<u8>>),
    Ignore,
}

/// A subresource to fetch.
#[derive(Debug)]
pub(crate) struct ResourceRequest {
    pub(crate) key: u64,
    pub(crate) request: FetchRequest,
    pub(crate) kind: ResourceKind,
    /// Its integrity metadata (empty: none).
    pub(crate) integrity: String,
    /// The bytes, if they are here: the answer to a navigation that is an
    /// image.
    pub(crate) answer: Option<Vec<u8>>,
}

struct SheetEntry {
    owner: NodeId,
    /// The owner's document (the page's or a frame's).
    doc: NodeId,
    /// Root sheet key (itself for `<link>` sheets).
    root: u64,
    /// The sheet that imports it (`None` for `<link>` sheets and the
    /// imports of `<style>` elements, which are roots too).
    parent: Option<u64>,
    /// Whether it is an import of `<style>` elements: `owner` is the first
    /// that asked, the others are in [`Document::styles`].
    inline: bool,
    /// The requested URL.
    url: String,
    /// Whether it holds up rendering, for the timing entries of its
    /// imports.
    blocks: bool,
    depth: u32,
    sheet: Option<Arc<Stylesheet>>,
    /// `(import index, child key)`.
    children: Vec<(usize, u64)>,
}

/// A `<style>` element discovery handled.
struct StyleState {
    /// Of its text (what scripts do through the CSSOM aside).
    text: u64,
    /// Its imports: what the rules ask for and the keys of the loads
    /// (`None`: refused).
    imports: Vec<(ImportSource, Option<u64>)>,
    /// Its `load` or `error` event is still to come.
    waiting: bool,
}

enum Resource {
    Sheet(SheetEntry),
    Image { targets: Vec<(NodeId, f32)> },
}

pub(crate) struct Document {
    pub(crate) navigation: NavigationId,
    /// The generation of the navigation that created this document (its
    /// identity for embedders and DevTools contexts).
    pub(crate) generation: u64,
    /// The load generation of its subresources: `generation` until a Stop
    /// cancels the loads in flight (later loads run under the new one).
    pub(crate) loads: u64,
    pub(crate) url: Url,
    base: Url,
    base_set: bool,
    tree: Tree,
    input: Input,
    charset: Option<String>,
    status: u16,
    body_bytes: usize,
    pub(crate) encoding: &'static Encoding,
    pub(crate) engine: Rc<RefCell<Engine>>,
    pub(crate) outbox: SharedOutbox,
    /// Elements already handled by discovery, with the URL they requested.
    seen: HashMap<NodeId, String>,
    /// `<img loading=lazy>` elements whose image waits until they come
    /// near the viewport (see [`Document::release_lazy_images`]).
    lazy_pending: HashSet<NodeId>,
    /// Lazy images released for loading.
    lazy_released: HashSet<NodeId>,
    /// Lazy images were released: discovery must run again.
    pub(crate) lazy_ready: bool,
    /// The document scrolled while lazy images wait: check them at the
    /// next rendering opportunity.
    pub(crate) lazy_check: bool,
    title: String,
    next_key: u64,
    resources: HashMap<u64, Resource>,
    /// The key of each image, by its URL (and its document, if that has a
    /// policy: a redirect may be allowed in one and not in another).
    image_keys: HashMap<String, u64>,
    /// The images some documents were made to show, by the URL they have in
    /// common, until they are decoded.
    image_answers: HashMap<String, Vec<u8>>,
    /// The Content Security Policies of the response, for a document whose
    /// scripts do not run (else the page has them).
    static_policies: PolicyList,
    /// The policies the preload scanner met, if there are any.
    scanned_policies: Option<PolicyList>,
    /// The CSS images checked against policies, with their documents:
    /// whether each may load.
    checked_css_images: HashMap<(Option<NodeId>, Arc<str>), bool>,
    decoded: HashMap<u64, Image>,
    /// Image resources that failed to load or decode.
    failed_images: HashSet<u64>,
    /// Stylesheet resources (and imports) that failed to load.
    failed_sheets: HashSet<u64>,
    /// Image resources from opaque (cross-origin, no CORS) responses.
    unclean: HashSet<u64>,
    /// Natural aspect ratios of decoded SVG images without a natural size.
    ratio_only: HashMap<u64, f32>,
    /// CSS image fetches (backgrounds, masks).
    css: crate::css_images::CssImageLoader,
    /// Stylesheets requested per document (see [`MAX_STYLESHEETS`]).
    sheet_counts: HashMap<NodeId, usize>,
    /// The `<style>` elements met by discovery.
    styles: HashMap<NodeId, StyleState>,
    /// The loads of their imports, by document, URL and modifiers.
    style_imports: HashMap<(NodeId, String, UrlModifiers), u64>,
    /// Those that loaded, with their own imports.
    built_imports: RefCell<HashMap<u64, Arc<Stylesheet>>>,
    /// `<style>` elements the parser may still be adding text to: they
    /// wait for the next discovery.
    styles_open: bool,
    /// Images requested per document (see [`MAX_IMAGES`]).
    image_counts: HashMap<NodeId, usize>,
    /// The documents whose subresources were discovered last time (the
    /// page's and its frames'), to forget those of discarded frame
    /// documents.
    discovered_docs: Vec<NodeId>,
    pending: HashSet<u64>,
    /// The Resource Timing entries that loads will make: whose document,
    /// the initiator type, and whether they hold up rendering.
    timed: HashMap<u64, (NodeId, &'static str, bool)>,
    /// The navigation that made it, until it is committed.
    pub(crate) made_by: Option<Box<rustomium_bindings::loadtiming::Navigation>>,
    blocking: HashSet<u64>,
    /// Those of [`Document::blocking`] whose response arrived (they are
    /// being parsed off the main thread), and when the last one did.
    arrived_sheets: (HashSet<u64>, Option<Instant>),
    /// The render-blocking stylesheets of frame documents that were not
    /// rendered yet (by document, with when the first was found): a frame
    /// is not styled or painted before they arrive, like the page before
    /// its first paint. (Styled earlier, its elements would see the
    /// stylesheets arrive as style changes, and start transitions.)
    frame_blocking: HashMap<NodeId, (HashSet<u64>, Instant)>,
    /// Frame documents rendered at least once.
    frames_rendered: HashSet<NodeId>,
    /// Script fetches in flight.
    pub(crate) script_fetches: HashSet<FetchId>,
    /// Scripts that arrived while the first frame was about to be ready:
    /// one the parser waits for would run at once, before it.
    held_scripts: Vec<(FetchId, Option<String>)>,
    /// `fetch()` / XHR requests in flight.
    pub(crate) net_inflight: HashSet<u64>,
    /// Frame documents in flight.
    pub(crate) frame_fetches: HashSet<FetchId>,
    /// Whether the response allows keeping the document for Back and
    /// Forward.
    pub(crate) cacheable: bool,
    /// The screen changes seen (`renderer/bfcache.rs`).
    pub(crate) screen_seen: u64,
    /// This document is an out-of-process frame: a PDF viewer gets its
    /// own toolbar (the browser's belongs to the tab).
    in_frame: bool,
    /// All body bytes were handed to the parser.
    input_done: bool,
    pub(crate) committed_at: Instant,
    pub(crate) first_paint_done: bool,
    pub(crate) dirty: bool,
    /// An animation frame changed styles or fragments: repaint (unlike
    /// `dirty`, this does not hold back the load state).
    pub(crate) anim_dirty: bool,
    pub(crate) next_render_at: Instant,
    /// The last frame was one of the rare ones while the document is
    /// parsed: the next one is due when that is done.
    pub(crate) parse_frame: bool,
    pub(crate) complete_sent: bool,
    pub(crate) settled_sent: bool,
    pub(crate) interactive_sent: bool,
    pub(crate) fragment_scrolled: bool,
    pub(crate) stopped: bool,
    /// When the window `load` event was seen to have fired.
    pub(crate) load_seen_at: Option<Instant>,
    /// The browser knows that nothing but frames is missing.
    pub(crate) frames_awaited: bool,
    /// Recent console messages (at most [`MAX_CONSOLE`]).
    pub(crate) console: Vec<ConsoleEntry>,
    logging: bool,
    /// Forward console output to the embedder.
    forward_console: bool,
    /// The script engine panicked; scripts no longer run.
    script_crashed: bool,
    /// `@font-face` loading (see [`crate::webfonts`]).
    webfonts: crate::webfonts::WebFonts,
    /// Inputs of the last `@font-face` rule collection: loaded sheets,
    /// `<style>` elements, parse state, layout count.
    font_rules_key: Option<(usize, usize, bool)>,
    font_layout_seen: u64,
    /// Before the first layout: the rules the styled text was looked
    /// through with (see [`Document::discover_first_fonts`]), and until
    /// when the fonts it needs hold the first paint.
    first_fonts: Option<((usize, usize, bool), Instant)>,
    /// When web fonts were first requested before the first paint.
    fonts_asked: Option<Instant>,
    /// The families whose text is not drawn while their fonts load
    /// (see [`crate::webfonts`]).
    unseen_families: Vec<String>,
    /// Number of `<style>` elements seen by the last discovery.
    style_elements: usize,
    /// The `<link rel=icon>` elements of the document, as of the last
    /// discovery (see [`Document::favicon`]).
    icon_links: Vec<crate::favicon::IconLink>,
    /// The last answer of [`Document::favicon`] and its inputs (asked
    /// after every turn; resolving and serializing the URL each time was
    /// 1.5 % of a busy page's renderer thread).
    favicon_memo: RefCell<Option<FaviconMemo>>,
    /// Stylesheets that finished loading.
    sheets_loaded: usize,
    /// The speculative preload scanner (scripted HTTP(S) documents).
    preload: Option<crate::preload::PreloadScanner>,
    /// Speculative fetches for the renderer to start.
    pub(crate) preloads: Vec<FetchRequest>,
}

/// `RUSTOMIUM_NO_PRELOAD=1` turns the preload scanner off (comparisons).
fn preload_enabled() -> bool {
    static ON: std::sync::LazyLock<bool> =
        std::sync::LazyLock::new(|| std::env::var_os("RUSTOMIUM_NO_PRELOAD").is_none());
    *ON
}

impl std::fmt::Debug for Document {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Document")
            .field("url", &self.url.href())
            .field("parse_done", &self.parse_done())
            .field("pending", &self.pending.len())
            .finish_non_exhaustive()
    }
}

fn new_static_parser() -> HtmlParser<OwnedDomSink> {
    let mut dom = Dom::new();
    let document = dom.create_document();
    // The scripting flag is off, so <noscript> content is parsed and shown.
    dom.set_scripting_enabled(document, false);
    HtmlParser::for_document(
        OwnedDomSink::new(dom, document),
        TreeBuilderOptions {
            scripting: false,
            iframe_srcdoc: false,
            pause_on_scripts: false,
        },
    )
}

/// Collapses ASCII whitespace runs and trims (for `document.title`).
fn collapse_whitespace(s: &str) -> String {
    s.split([' ', '\t', '\n', '\x0C', '\r'])
        .filter(|w| !w.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}

/// Whether the DOM changes since `since` (DOM version, HTML images in the
/// arena) touch what [`Document::discover`] reads (see
/// [`Document::discovery_needed`]).
fn discovery_changes(dom: &Dom, since: (u64, usize)) -> bool {
    if dom.html_image_count() != since.1 {
        return true;
    }
    let Some(changes) = dom.changes_since(since.0) else {
        return true;
    };
    if changes.is_empty() {
        return false;
    }
    let read = |n: NodeId| {
        dom.element(n).is_some_and(|e| {
            (e.namespace == Some(Namespace::Html)
                && matches!(
                    &*e.local_name,
                    "title" | "base" | "link" | "style" | "img" | "picture" | "source" | "video"
                ))
                || is_style(dom, n)
        })
    };
    // (Elements whose text is read.)
    let texts = |p: NodeId| dom.is_html_element(p, "title") || is_style(dom, p);
    let in_title = |n: NodeId| dom.parent(n).is_some_and(texts);
    let subtree_read =
        |n: NodeId| !dom.contains(n) || read(n) || with_shadow_trees(dom, n).any(read);
    changes.iter().any(|&(v, c)| match c {
        // (Discovery does not read `style` attributes: a script animating
        // images' styles discovers nothing.)
        DomChange::Data(n) => {
            !dom.is_style_attribute_change(v)
                && (!dom.contains(n) || read(n) || (dom.element(n).is_none() && in_title(n)))
        }
        DomChange::Inserted(n) => subtree_read(n) || (dom.contains(n) && in_title(n)),
        DomChange::Removed { node, parent, .. } => {
            subtree_read(node) || (dom.contains(parent) && texts(parent))
        }
        DomChange::Children(p) => !dom.contains(p) || texts(p),
    })
}

/// Whether `n` is an HTML or SVG `style` element.
fn is_style(dom: &Dom, n: NodeId) -> bool {
    dom.element(n).is_some_and(|e| {
        matches!(e.namespace, Some(Namespace::Html | Namespace::Svg)) && &*e.local_name == "style"
    })
}

/// Whether the parser may still be adding text to `n`: nothing follows it.
fn is_last_in_document(dom: &Dom, n: NodeId) -> bool {
    std::iter::once(n)
        .chain(dom.ancestors(n))
        .all(|a| dom.next_sibling(a).is_none())
}

fn is_html(dom: &Dom, n: NodeId, name: &str) -> bool {
    dom.is_html_element(n, name)
}

impl Document {
    /// A document whose body will be streamed in with [`Document::feed`].
    pub(crate) fn new(
        navigation: NavigationId,
        generation: u64,
        url: Url,
        kind: BodyKind,
        charset: Option<String>,
        status: u16,
        ctx: &DocumentContext,
    ) -> Document {
        let input = match kind {
            BodyKind::Html => Input::Html {
                sniff: Vec::new(),
                decoder: None,
            },
            BodyKind::Text => Input::Text(Vec::new()),
            BodyKind::Image => Input::Image(Vec::new()),
            BodyKind::Pdf => Input::Pdf(Some(Vec::new())),
            BodyKind::Ignore => Input::Ignore,
        };
        let engine = Rc::new(RefCell::new(Engine::new(ctx.fonts.clone(), ctx.viewport)));
        let outbox = SharedOutbox::default();
        let tree = if kind == BodyKind::Html && ctx.javascript {
            let view = RendererView {
                engine: engine.clone(),
                outbox: outbox.clone(),
                net: ctx.net.clone(),
                document: url.clone(),
            };
            rustomium_bindings::canvas::set_image_decoder(crate::image_decode::decode_for_script);
            let mut page = Page::new(PageOptions {
                url: url.href(),
                scripting: true,
                host: Box::new(ScriptHost {
                    outbox: outbox.clone(),
                    document: url.clone(),
                    net: ctx.net.clone(),
                    timing: None,
                }),
                console_to_stderr: false,
                view: Some(Rc::new(view)),
            });
            page.use_real_time_timers();
            if let Some(storage) = &ctx.storage {
                let backend: Rc<dyn rustomium_storage::StorageBackend> = Rc::new(storage.clone());
                rustomium_bindings::storage::set_backend(page.env(), Some(backend));
            }
            if let Some(o) = &ctx.oopif {
                crate::renderer::oopif::setup_page(&mut page, o);
            }
            crate::workers::setup_page(&mut page, generation, &url);
            let limits = crate::ScriptLimits::current();
            page.set_slow_script_notice(limits.slow_notice.and_then(|after| {
                ctx.slow_script
                    .as_ref()
                    .map(|n| rustomium_script::SlowScriptNotice { after, ..n.clone() })
            }));
            page.set_time_budget(Some(limits.hard));
            page.set_unpainted(Some(Instant::now()));
            page.set_heap_limit(Some(SCRIPT_HEAP_LIMIT));
            if let Some(global) = &ctx.embedder.host_bridge {
                page.install_host_bridge(global);
            }
            page.allow_video_windows(ctx.embedder.video_windows);
            if ctx.embedder.desktop {
                page.allow_desktop();
            }
            if ctx.embedder.speech {
                page.allow_speech();
            }
            if ctx.hidden {
                page.start_hidden();
            }
            Tree::Scripted(Box::new(page))
        } else {
            Tree::Static(StaticTree::Parsing(Box::new(new_static_parser())))
        };
        let now = Instant::now();
        let preload = (matches!(tree, Tree::Scripted(_))
            && matches!(url.scheme(), "http" | "https")
            && preload_enabled())
        .then(|| crate::preload::PreloadScanner::new(true));
        Document {
            navigation,
            generation,
            loads: generation,
            base: url.clone(),
            url,
            base_set: false,
            tree,
            input,
            charset,
            status,
            body_bytes: 0,
            encoding: UTF_8,
            engine,
            outbox,
            seen: HashMap::new(),
            lazy_pending: HashSet::new(),
            lazy_released: HashSet::new(),
            lazy_ready: false,
            lazy_check: false,
            title: String::new(),
            next_key: 1,
            resources: HashMap::new(),
            image_keys: HashMap::new(),
            image_answers: HashMap::new(),
            static_policies: PolicyList::default(),
            scanned_policies: None,
            checked_css_images: HashMap::new(),
            decoded: HashMap::new(),
            failed_images: HashSet::new(),
            failed_sheets: HashSet::new(),
            unclean: HashSet::new(),
            ratio_only: HashMap::new(),
            css: crate::css_images::CssImageLoader::default(),
            sheet_counts: HashMap::new(),
            styles: HashMap::new(),
            style_imports: HashMap::new(),
            built_imports: RefCell::default(),
            styles_open: false,
            image_counts: HashMap::new(),
            discovered_docs: Vec::new(),
            pending: HashSet::new(),
            timed: HashMap::new(),
            made_by: None,
            blocking: HashSet::new(),
            arrived_sheets: (HashSet::new(), None),
            frame_blocking: HashMap::new(),
            frames_rendered: HashSet::new(),
            script_fetches: HashSet::new(),
            held_scripts: Vec::new(),
            net_inflight: HashSet::new(),
            cacheable: false,
            screen_seen: 0,
            frame_fetches: HashSet::new(),
            in_frame: ctx.oopif.as_ref().is_some_and(|o| o.context.is_some()),
            input_done: false,
            committed_at: now,
            first_paint_done: false,
            dirty: true,
            anim_dirty: false,
            next_render_at: now,
            parse_frame: false,
            complete_sent: false,
            settled_sent: false,
            interactive_sent: false,
            fragment_scrolled: false,
            stopped: false,
            load_seen_at: None,
            frames_awaited: false,
            console: Vec::new(),
            logging: ctx.logging,
            forward_console: ctx.embedder.forward_console,
            script_crashed: false,
            webfonts: crate::webfonts::WebFonts::default(),
            font_rules_key: None,
            font_layout_seen: 0,
            first_fonts: None,
            fonts_asked: None,
            unseen_families: Vec::new(),
            style_elements: 0,
            icon_links: Vec::new(),
            favicon_memo: RefCell::new(None),
            sheets_loaded: 0,
            preload,
            preloads: Vec::new(),
        }
    }

    /// A document from complete HTML text (internal pages; never scripted).
    pub(crate) fn from_html(
        navigation: NavigationId,
        generation: u64,
        url: Url,
        html: &str,
        ctx: &DocumentContext,
    ) -> Document {
        let mut doc = Document::new(
            navigation,
            generation,
            url,
            BodyKind::Ignore,
            None,
            200,
            ctx,
        );
        doc.feed_text(html);
        doc.end_parser();
        doc
    }

    /// An internal page: static like [`Document::from_html`], except the
    /// pages that run their own script (see
    /// [`crate::pages::runs_scripts`]) when scripts are on.
    pub(crate) fn from_internal_html(
        navigation: NavigationId,
        generation: u64,
        url: Url,
        html: &str,
        ctx: &DocumentContext,
    ) -> Document {
        if !crate::pages::runs_scripts(&url) {
            return Document::from_html(navigation, generation, url, html, ctx);
        }
        let mut doc = Document::new(navigation, generation, url, BodyKind::Html, None, 200, ctx);
        doc.feed_text(html);
        doc.end_parser();
        doc
    }

    /// Replaces the content with an internal page (e.g. an error page
    /// for an empty HTTP error response) before anything was shown.
    /// Parses a complete PDF body (in this, the renderer, process) and
    /// returns the viewer page, or an error page; the viewer's state goes
    /// to the engine, whose paint draws the pages.
    fn open_pdf(&mut self, bytes: Option<Vec<u8>>) -> String {
        let url = self.url.href();
        // (A load stopped midway shows what arrived, if it parses.)
        let opened = match bytes {
            Some(b) => crate::pdf::PdfFile::open(b),
            None => Err(crate::pdf::PdfError::TooLarge),
        };
        match opened {
            Ok(file) => {
                let mut engine = self.engine.borrow_mut();
                let fonts = engine.fonts.clone();
                let (html, view) = if self.in_frame {
                    let token = crate::pdf::new_token();
                    let html =
                        crate::pdf::viewer_html(&file, &url, &mut fonts.borrow_mut(), Some(&token));
                    (html, crate::pdf::PdfView::embedded(file, token))
                } else {
                    let html = crate::pdf::viewer_html(&file, &url, &mut fonts.borrow_mut(), None);
                    (html, crate::pdf::PdfView::new(file))
                };
                engine.pdf = Some(Rc::new(view));
                html
            }
            Err(e) => crate::pages::pdf_error_page(&url, e),
        }
    }

    /// The PDF viewer state, when this document is a PDF.
    pub(crate) fn pdf(&self) -> Option<Rc<crate::pdf::PdfView>> {
        self.engine.borrow().pdf.clone()
    }

    fn replace_with_html(&mut self, html: &str) {
        self.tree = Tree::Static(StaticTree::Parsing(Box::new(new_static_parser())));
        self.seen.clear();
        self.input = Input::Ignore;
        self.feed_text(html);
        self.end_parser();
    }

    /// Whether a full [`Document::trim_memory`] should wait: its garbage
    /// collection is running in steps ahead of it (see
    /// [`rustomium_script::Page::collect_before_trim`]).
    pub(crate) fn collect_before_trim(&mut self) -> bool {
        self.with_page(Page::collect_before_trim).unwrap_or(false)
    }

    /// Gives back memory the page's scripts can rebuild on demand (see
    /// [`rustomium_script::Page::trim_memory`]) and, with `full`, the
    /// layout caches (see [`Engine::trim_memory`]): the approximate bytes
    /// released and the number of syntax trees kept.
    pub(crate) fn trim_memory(&mut self, full: bool, keep_code: bool) -> (usize, usize) {
        let (released, kept) = self
            .with_page(|p| p.trim_memory(full, keep_code))
            .unwrap_or((0, 0));
        let layout = if full {
            self.engine.borrow_mut().trim_memory()
        } else {
            0
        };
        (released + layout, kept)
    }

    /// The memory breakdown line printed with `RUSTOMIUM_MEM_STATS` (see
    /// [`crate::memstats`]); `gc` runs a full collection first.
    /// With `probe`, the engine's caches and layout state are then dropped
    /// one at a time to measure what each held (destructive: shutdown).
    pub(crate) fn mem_stats_json(&mut self, reason: &str, gc: bool, probe: bool) -> String {
        use crate::memstats::{ImageTally, JsonOut};
        if gc {
            self.with_page(|p| p.collect_garbage());
        }
        let mut o = JsonOut::default();
        o.str("reason", reason);
        o.str("url", &self.url.href());
        {
            let a = rustomium_alloc::stats();
            o.num("alloc_in_use", a.in_use.iter().sum::<usize>() + a.huge_live);
            o.num(
                "alloc_committed",
                a.committed.iter().sum::<usize>() + a.huge_live,
            );
        }
        if let Some((dom, _)) = self.dom() {
            o.num("dom_nodes", dom.len());
            o.num("dom_slots", dom.slot_count());
            o.num("dom_table_bytes", dom.table_bytes());
        }
        let mut images = ImageTally::default();
        for image in self.decoded.values() {
            images.add(image);
        }
        let mut css = ImageTally::default();
        {
            let engine = self.engine.borrow();
            engine.tally_images(&mut images, &mut css);
        }
        o.count("images", images.count, images.bytes);
        o.count("css_images", css.count, css.bytes);
        {
            let mut engine = JsonOut::default();
            self.engine.borrow().mem_json(&mut engine);
            o.raw("engine", &engine.finish());
        }
        if let Some(js) = self.with_page(|p| p.memory_report()) {
            o.raw("js", &crate::memstats::js_json(&js));
        }
        if probe {
            let mut freed = JsonOut::default();
            self.engine.borrow_mut().mem_probe(&mut freed);
            o.raw("freed_by_dropping", &freed.finish());
        }
        o.finish()
    }

    /// The DOM and the document node.
    pub(crate) fn dom(&self) -> Option<(DomRef<'_>, NodeId)> {
        match &self.tree {
            Tree::Static(StaticTree::Parsing(p)) => {
                let sink = p.builder().sink();
                Some((DomRef::Plain(sink.dom()), sink.document_id()))
            }
            Tree::Static(StaticTree::Done(sink)) => {
                Some((DomRef::Plain(sink.dom()), sink.document_id()))
            }
            Tree::Static(StaticTree::Empty) => None,
            Tree::Scripted(page) => {
                Some((DomRef::Shared(page.env().dom.borrow()), page.document()))
            }
        }
    }

    /// Runs `f` with the DOM borrowed mutably (form state changes from user
    /// input). The DOM version changes, so the next frame relays out.
    pub(crate) fn with_dom_mut<R>(&mut self, f: impl FnOnce(&mut Dom, NodeId) -> R) -> Option<R> {
        let r = match &mut self.tree {
            Tree::Static(StaticTree::Parsing(p)) => {
                let sink = p.builder_mut().sink_mut();
                let document = sink.document_id();
                Some(f(sink.dom_mut(), document))
            }
            Tree::Static(StaticTree::Done(sink)) => {
                let document = sink.document_id();
                Some(f(sink.dom_mut(), document))
            }
            Tree::Static(StaticTree::Empty) => None,
            Tree::Scripted(page) => {
                let document = page.document();
                let env = page.env().clone();
                let mut dom = env.dom.borrow_mut();
                Some(f(&mut dom, document))
            }
        };
        if r.is_some() {
            self.dirty = true;
        }
        r
    }

    /// The document base URL (`<base href>` aware).
    pub(crate) fn base_url(&self) -> &Url {
        &self.base
    }

    /// Whether JavaScript runs in this document.
    pub(crate) fn has_page(&self) -> bool {
        matches!(self.tree, Tree::Scripted(_)) && !self.script_crashed
    }

    /// Runs `f` with the scripted page, if JavaScript runs in this document.
    /// A panic inside the script engine (a bug, never expected) disables the
    /// page's scripts instead of taking the renderer down.
    pub(crate) fn with_page<R>(&mut self, f: impl FnOnce(&mut Page) -> R) -> Option<R> {
        if self.script_crashed {
            return None;
        }
        let Tree::Scripted(page) = &mut self.tree else {
            return None;
        };
        let page: &mut Page = page;
        match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| f(page))) {
            Ok(r) => Some(r),
            Err(_) => {
                self.script_crashed = true;
                eprintln!(
                    "rustomium-renderer: the script engine failed on {}; scripts are disabled for this page",
                    self.url.href()
                );
                None
            }
        }
    }

    /// Whether parsing finished (all input parsed, scripts included).
    /// The URL of the page's icon and its serialization: its best
    /// `<link rel=icon>`, else (once the document is parsed)
    /// `/favicon.ico` of an HTTP(S) page. Kept while its inputs (icon
    /// links, base and document URL, parse state) stay the same.
    pub(crate) fn favicon(&self) -> Option<Rc<(Url, String)>> {
        let parse_done = self.parse_done();
        let mut memo = self.favicon_memo.borrow_mut();
        if let Some(m) = memo.as_ref()
            && m.parse_done == parse_done
            && m.links == self.icon_links
            && m.url == self.url
            && m.base == self.base
        {
            return m.result.clone();
        }
        let result = self.favicon_uncached().map(|u| {
            let href = u.href();
            Rc::new((u, href))
        });
        *memo = Some(FaviconMemo {
            links: self.icon_links.clone(),
            parse_done,
            url: self.url.clone(),
            base: self.base.clone(),
            result: result.clone(),
        });
        result
    }

    fn favicon_uncached(&self) -> Option<Url> {
        if let Some(link) = crate::favicon::best_icon_link(&self.icon_links) {
            return self.base.join(&link.href).ok();
        }
        if !matches!(self.url.scheme(), "http" | "https") || !self.parse_done() {
            return None;
        }
        self.url.join("/favicon.ico").ok()
    }

    pub(crate) fn parse_done(&self) -> bool {
        match &self.tree {
            Tree::Static(StaticTree::Parsing(_)) => false,
            Tree::Static(_) => true,
            Tree::Scripted(p) => {
                self.input_done
                    && (p.ready_state() != "loading" || p.is_halted() || self.script_crashed)
            }
        }
    }

    /// Sets the policies of the document's response (before any of its body
    /// is parsed).
    pub(crate) fn set_policies(&mut self, policies: rustomium_bindings::policies::Policies) {
        if policies.is_empty() {
            return;
        }
        if !policies.csp.is_empty() {
            self.scanned_policies = Some(policies.csp.clone());
            if matches!(self.tree, Tree::Static(_)) {
                self.static_policies = policies.csp;
                return;
            }
        }
        self.with_page(|p| {
            let document = p.with_dom(|_, d| d);
            rustomium_bindings::policies::set_policies(p.env(), Some(document), policies);
            p.with_vm(csp::sandbox_page);
        });
    }

    /// The Content Security Policy's checks of a request `doc` makes (for
    /// `element`, if any): `Err` if it is blocked, else what its redirects
    /// are checked against. `url` becomes the one to request.
    fn check_policy(
        &mut self,
        doc: NodeId,
        element: Option<NodeId>,
        effective: Effective,
        integrity: &str,
        url: &mut Url,
    ) -> Result<Option<Box<csp::Guard>>, ()> {
        if matches!(self.tree, Tree::Static(_)) {
            let list = &self.static_policies;
            if list.is_empty() {
                return Ok(None);
            }
            if list.upgrades_insecure_requests() {
                rustomium_csp::upgrade(url);
            }
            let request = csp::Request {
                integrity,
                ..csp::Request::plain(effective)
            };
            if list.request(&request, url, false).blocked {
                return Err(());
            }
            return Ok(list.guard(&request, Default::default()).map(Box::new));
        }
        self.with_page(|p| {
            let env = p.env();
            if !csp::settle(env) {
                return Ok(None);
            }
            let owner = Some(doc);
            let mut href = url.href();
            if let Some(u) = csp::upgraded(env, owner, &href)
                && let Ok(parsed) = Url::parse(&u)
            {
                *url = parsed;
                href = u;
            }
            let metadata = match element {
                Some(e) => csp::Metadata::of(env, e, integrity, false),
                None => csp::Metadata::default(),
            };
            if csp::request(env, owner, element, effective, &metadata, &href) {
                return Err(());
            }
            Ok(csp::guard(env, owner, element, effective, &metadata))
        })
        .unwrap_or(Ok(None))
    }

    /// The submission `plan` of `form` in a document without scripts, if
    /// its policies allow it (`form-action`, `sandbox`): the URL, the
    /// request and whether it is for a new tab.
    pub(crate) fn static_submission(
        &mut self,
        form: NodeId,
        plan: rustomium_forms::submit::Submission,
    ) -> Option<(String, (crate::protocol::Submission, bool))> {
        let sandbox = self.static_policies.sandbox();
        let lacks = |flag: &str| {
            sandbox.iter().any(|flags| {
                !flags
                    .split_ascii_whitespace()
                    .any(|f| f.eq_ignore_ascii_case(flag))
            })
        };
        let new_tab = plan.target.trim().eq_ignore_ascii_case("_blank");
        if lacks("allow-forms") || (new_tab && lacks("allow-popups")) {
            return None;
        }
        let opaque = lacks("allow-same-origin");
        let (document, nameless) = {
            let (dom, document) = self.dom()?;
            let rel = dom.get_attribute(form, "rel").unwrap_or("");
            let nameless = rel
                .split_ascii_whitespace()
                .any(|r| r.eq_ignore_ascii_case("noreferrer"));
            (document, nameless)
        };
        let mut target = Url::parse(&plan.url).ok()?;
        // (No scripts here.)
        if target.scheme() == "javascript" {
            return None;
        }
        let guard = self
            .check_policy(document, None, Effective::FormAction, "", &mut target)
            .ok()?;
        let origin = match self.url.origin().ascii_serialization() {
            _ if opaque => "null".to_owned(),
            origin => origin,
        };
        let web = matches!(self.url.scheme(), "http" | "https");
        let submission = crate::protocol::Submission {
            post: plan.body.map(|body| crate::protocol::PostBody {
                body,
                content_type: plan.content_type.unwrap_or_default(),
            }),
            referrer: (web && !opaque && !nameless).then(|| self.url.href()),
            origin,
            nameless,
            // (Only the user submits here.)
            user: true,
            hops: 0,
            guard,
        };
        Some((target.href(), (submission, new_tab)))
    }

    /// Whether `doc` has a Content Security Policy.
    fn has_policy(&mut self, doc: NodeId) -> bool {
        !self.static_policies.is_empty()
            || self
                .with_page(|p| csp::policies_of(p.env(), Some(doc)).is_some())
                .unwrap_or(false)
    }

    /// Whether the policy allows the page's icon (`img-src`).
    pub(crate) fn icon_request(&mut self, url: &Url) -> Option<FetchRequest> {
        let document = self.dom().map(|(_, d)| d)?;
        let mut url = url.clone();
        let guard = self
            .check_policy(document, None, Effective::ImgSrc, "", &mut url)
            .ok()?;
        self.request_for(&url, Destination::Image)
            .map(|r| r.with_csp(guard))
    }

    /// Runs the preload scanner over `text` (see [`crate::preload`]).
    fn scan_for_preloads(&mut self, text: &str) {
        let Some(scanner) = self.preload.as_mut() else {
            return;
        };
        let found = scanner.scan(text);
        if found.is_empty() {
            return;
        }
        let base = match &scanner.base {
            Some(b) => self.url.join(b).unwrap_or_else(|_| self.url.clone()),
            None => self.url.clone(),
        };
        let mut policies = self.scanned_policies.take();
        for f in found {
            if f.kind == crate::preload::PreloadKind::Policy {
                policies
                    .get_or_insert_with(PolicyList::default)
                    .add_meta(&f.url, &self.url.href());
                continue;
            }
            let Ok(mut url) = base.join(&f.url) else {
                continue;
            };
            if !matches!(url.scheme(), "http" | "https") {
                continue;
            }
            let destination = match f.kind {
                crate::preload::PreloadKind::Script => Destination::Script,
                _ => Destination::Style,
            };
            let cors = rustomium_script::CorsSetting::from_attribute(f.crossorigin.as_deref());
            // (What a policy blocks is reported when the parser gets
            // there.)
            let mut guard = None;
            if let Some(list) = &policies {
                if list.upgrades_insecure_requests() {
                    rustomium_csp::upgrade(&mut url);
                }
                let effective = match destination {
                    Destination::Script => Effective::ScriptSrcElem,
                    _ => Effective::StyleSrcElem,
                };
                let metadata = csp::Metadata {
                    nonce: f.nonce.clone(),
                    integrity: f.integrity.clone(),
                    parser_inserted: destination == Destination::Script,
                };
                if csp::list_blocks(list, effective, &metadata, &url.href()) {
                    continue;
                }
                guard = self
                    .with_page(|p| {
                        let document = p.with_dom(|_, d| d);
                        csp::list_guard(p.env(), list, Some(document), effective, &metadata)
                    })
                    .flatten();
            }
            let blocked = self.with_page(|p| {
                let document = p.with_dom(|_, d| d);
                rustomium_bindings::integrity::would_block(
                    p.env(),
                    Some(document),
                    match destination {
                        Destination::Script => rustomium_bindings::integrity::Destination::Script,
                        _ => rustomium_bindings::integrity::Destination::Style,
                    },
                    &url.href(),
                    cors != rustomium_script::CorsSetting::NoCors,
                    &f.integrity,
                )
            });
            if blocked != Some(true)
                && let Some(r) = self.request_for(&url, destination)
            {
                self.preloads.push(
                    with_cors(r, cors)
                        .with_integrity(&f.integrity)
                        .with_csp(guard),
                );
            }
        }
        self.scanned_policies = policies;
    }

    fn feed_text(&mut self, text: &str) {
        self.scan_for_preloads(text);
        match &mut self.tree {
            Tree::Static(StaticTree::Parsing(p)) => {
                p.feed(text);
            }
            Tree::Scripted(_) => {
                crate::stats::script(|| self.with_page(|p| p.feed(text)));
            }
            Tree::Static(_) => {}
        }
        self.after_script();
        self.dirty = true;
    }

    fn end_parser(&mut self) {
        match &mut self.tree {
            Tree::Static(t) => {
                if let StaticTree::Parsing(mut p) = std::mem::replace(t, StaticTree::Empty) {
                    p.end();
                    *t = StaticTree::Done(Box::new(p.finish()));
                }
            }
            Tree::Scripted(_) => {
                crate::stats::script(|| self.with_page(Page::finish));
            }
        }
        self.input_done = true;
        self.after_script();
        self.dirty = true;
    }

    /// Bookkeeping after the page ran: console output and DOM changes.
    pub(crate) fn after_script(&mut self) {
        let logging = self.logging;
        let Some((console, changed)) =
            self.with_page(|p| (p.take_console(), p.dom_version_changed()))
        else {
            return;
        };
        if changed || self.selection_changed() {
            self.dirty = true;
        }
        // WebGL: what the task drew goes to the compositor directly.
        self.with_page(|p| rustomium_bindings::webgl::present_all(p.env()));
        // Canvas drawing changes pixels without touching the DOM.
        if self
            .with_page(|p| rustomium_bindings::canvas::take_canvas_changes(p.env()))
            .unwrap_or(false)
        {
            self.dirty = true;
        }
        if std::mem::take(&mut self.outbox.borrow_mut().element_scrolled) {
            self.dirty = true;
        }
        // (The next frame looks at the text for them.)
        if !self.outbox.borrow().font_watches.is_empty() {
            self.dirty = true;
        }
        if std::mem::take(&mut self.outbox.borrow_mut().fonts_changed) {
            self.dirty = true;
            self.with_page(|p| p.invalidate_layout());
        }
        for m in console {
            if logging || std::env::var_os("RUSTOMIUM_TRACE_RENDERER").is_some() {
                eprintln!("[console.{}] {}: {}", m.level, self.url.href(), m.text);
            }
            if self.forward_console {
                let mut out = self.outbox.borrow_mut();
                if out.console.len() < MAX_CONSOLE {
                    out.console.push((m.level.to_owned(), m.text.clone()));
                }
            }
            if self.console.len() >= MAX_CONSOLE {
                self.console.remove(0);
            }
            let mut text = m.text;
            if text.len() > MAX_CONSOLE_TEXT {
                let mut end = MAX_CONSOLE_TEXT;
                while !text.is_char_boundary(end) {
                    end -= 1;
                }
                text.truncate(end);
                text.push('\u{2026}');
            }
            self.console.push(ConsoleEntry {
                level: m.level.to_owned(),
                text,
                source: m.source,
            });
        }
    }

    /// Whether the selection differs from the one last painted.
    fn selection_changed(&self) -> bool {
        let Some((dom, document)) = self.dom() else {
            return false;
        };
        let now = crate::selection::current_selection(&dom, document);
        let engine = self.engine.borrow();
        now != engine.selection.painted
            || crate::selection::custom_highlights(&dom, document)
                != engine.selection.painted_highlights
    }

    /// Adds body bytes.
    pub(crate) fn feed(&mut self, bytes: &[u8]) {
        self.body_bytes = self.body_bytes.saturating_add(bytes.len());
        match &mut self.input {
            Input::Html { sniff, decoder } => match decoder {
                Some(d) => {
                    let text = d.decode(bytes, false);
                    self.feed_text(&text);
                }
                None => {
                    sniff.extend_from_slice(bytes);
                    if sniff.len() >= PRESCAN_BYTES {
                        self.start_decoding(false);
                    }
                }
            },
            Input::Text(buf) => {
                if buf.len() < MAX_TEXT_BODY {
                    buf.extend_from_slice(&bytes[..bytes.len().min(MAX_TEXT_BODY - buf.len())]);
                }
            }
            Input::Image(buf) => buf.extend_from_slice(bytes),
            Input::Pdf(buf) => {
                if let Some(b) = buf {
                    if b.len() + bytes.len() > crate::pdf::MAX_PDF_BYTES {
                        *buf = None;
                    } else {
                        b.extend_from_slice(bytes);
                    }
                }
            }
            Input::Ignore => {}
        }
    }

    /// Sniffs the encoding from the buffered bytes and feeds them.
    fn start_decoding(&mut self, last: bool) {
        let Input::Html { sniff, decoder } = &mut self.input else {
            return;
        };
        let sniffed = encoding::sniff_html(sniff, self.charset.as_deref());
        self.encoding = sniffed.encoding;
        let mut d = StreamDecoder::new(sniffed.encoding);
        let text = d.decode(&std::mem::take(sniff), last);
        *decoder = Some(d);
        let name = sniffed.encoding.name();
        self.with_page(|p| p.set_encoding(name));
        self.feed_text(&text);
    }

    /// The body is complete (or the load was stopped / failed midway).
    pub(crate) fn finish_body(&mut self) {
        if self.input_done {
            return;
        }
        if self.status >= 400 && self.body_bytes == 0 {
            let html = crate::pages::http_error_page(&self.url.href(), self.status);
            self.replace_with_html(&html);
            return;
        }
        match std::mem::replace(&mut self.input, Input::Ignore) {
            Input::Html { sniff, decoder } => match decoder {
                None => {
                    self.input = Input::Html {
                        sniff,
                        decoder: None,
                    };
                    self.start_decoding(true);
                }
                Some(mut d) => {
                    let text = d.decode(&[], true);
                    self.feed_text(&text);
                }
            },
            Input::Text(bytes) => {
                let (text, _) = crate::answer::decode_text(&bytes, self.charset.as_deref());
                let html = crate::pages::text_document(&text);
                self.feed_text(&html);
            }
            Input::Image(bytes) => {
                let url = self.url.href();
                let html = crate::pages::image_document(&url);
                self.image_answers.insert(url, bytes);
                self.feed_text(&html);
            }
            Input::Pdf(bytes) => {
                let html = self.open_pdf(bytes);
                self.feed_text(&html);
            }
            Input::Ignore => {}
        }
        self.end_parser();
    }

    /// Whether the body was fully handed over.
    pub(crate) fn input_done(&self) -> bool {
        self.input_done
    }

    /// Stops loading: ends parsing with what arrived and drops pending
    /// resources (pending scripts and frames fail).
    pub(crate) fn stop(&mut self) {
        self.stopped = true;
        self.finish_body();
        self.pending.clear();
        self.blocking.clear();
        self.frame_blocking.clear();
        self.with_page(|p| p.stop_waiting());
        self.fail_loads_in_flight();
        self.update_load_delay();
        self.after_script();
        self.dirty = true;
    }

    /// The loads in flight were cancelled (a Stop): scripts, frames and
    /// `fetch()` / XHR requests waiting for them fail now instead of never
    /// hearing back.
    pub(crate) fn fail_loads_in_flight(&mut self) {
        for id in std::mem::take(&mut self.script_fetches) {
            self.with_page(|p| p.fetch_complete(id, None));
        }
        self.fail_frames();
        for id in std::mem::take(&mut self.net_inflight) {
            self.with_page(|p| p.net_response(id, Err("the load was stopped".into())));
        }
        // Streamed `fetch()` bodies too (event sources stay open).
        if let Tree::Scripted(p) = &self.tree {
            rustomium_bindings::netstream::fail_busy(p.env(), "the load was stopped");
        }
        self.after_script();
    }

    /// The answers to the frames' requests will not come: the frames stay
    /// as they are.
    pub(crate) fn fail_frames(&mut self) {
        for id in std::mem::take(&mut self.frame_fetches) {
            let stays = FrameDocument::none("", FrameContent::Stays);
            self.with_page(|p| p.frame_complete(id, Some(stays)));
        }
    }

    /// A script fetch finished: it is delivered now, or by
    /// [`Document::deliver_held_scripts`] if it is long and the first frame
    /// of a `shown` page goes first (see [`Document::first_frame_near`]).
    pub(crate) fn script_arrived(&mut self, id: FetchId, body: Option<String>, shown: bool) {
        let long = body
            .as_ref()
            .is_some_and(|b| b.len() > rustomium_script::QUICK_SCRIPTS);
        if shown
            && (!self.held_scripts.is_empty()
                || long && self.first_frame_near(Instant::now()).is_some())
        {
            self.held_scripts.push((id, body));
        } else {
            self.script_loaded(id, body);
        }
    }

    /// Whether scripts wait for the first frame.
    pub(crate) fn holds_scripts(&self) -> bool {
        !self.held_scripts.is_empty()
    }

    /// Delivers the scripts that waited for the first frame.
    pub(crate) fn deliver_held_scripts(&mut self) {
        for (id, body) in std::mem::take(&mut self.held_scripts) {
            self.script_loaded(id, body);
        }
    }

    /// A script fetch finished.
    pub(crate) fn script_loaded(&mut self, id: FetchId, body: Option<String>) {
        if !self.script_fetches.remove(&id) {
            return;
        }
        crate::stats::script(|| self.with_page(|p| p.fetch_complete(id, body)));
        self.after_script();
    }

    /// The viewer document (or an error page) for a frame's PDF, which is
    /// parsed here, in the renderer.
    fn frame_pdf(&mut self, url: &str, bytes: Vec<u8>) -> String {
        match crate::pdf::PdfFile::open(bytes) {
            Ok(file) => {
                let engine = self.engine.borrow();
                let token = crate::pdf::new_token();
                let html = crate::pdf::viewer_html(
                    &file,
                    url,
                    &mut engine.fonts.borrow_mut(),
                    Some(&token),
                );
                let view = Rc::new(crate::pdf::PdfView::embedded(file, token));
                engine.pdf_frames.borrow_mut().expect(url.to_owned(), view);
                html
            }
            Err(e) => crate::pages::pdf_error_page(url, e),
        }
    }

    /// The answer to a frame's navigation arrived (see
    /// `Loader::fetch_frame`). Returns whether it is a download that may
    /// start.
    pub(crate) fn frame_answered(
        &mut self,
        id: FetchId,
        mut document: FrameDocument,
        body: FrameBody,
    ) -> bool {
        if !self.frame_fetches.contains(&id) {
            return false;
        }
        match body {
            FrameBody::Pdf(bytes) => document.source = self.frame_pdf(&document.url, bytes),
            FrameBody::Image(bytes) => {
                self.image_answers.insert(document.url.clone(), bytes);
            }
            FrameBody::None => {}
        }
        self.frame_loaded(id, document)
    }

    /// A frame document is there (or says why it is not). Returns whether
    /// it is a download that may start.
    pub(crate) fn frame_loaded(&mut self, id: FetchId, document: FrameDocument) -> bool {
        self.frame_fetches.remove(&id);
        // The frame navigated: links to its URL are now `:visited`.
        if matches!(document.content, FrameContent::Page | FrameContent::Made) {
            let mut engine = self.engine.borrow_mut();
            if engine.visited_links.insert(document.url.clone()) {
                engine.invalidate_style();
            }
        }
        let downloads = crate::stats::script(|| {
            self.with_page(|p| p.frame_complete(id, Some(document)))
                .unwrap_or(false)
        });
        self.after_script();
        self.dirty = true;
        downloads
    }

    /// The request for a frame document: a navigation request (only
    /// documents may load `file:` URLs, and only from `file:` pages).
    ///
    /// `options` is what the documents around the frame, and the form that
    /// is submitted there, say about it. `Err`: what the frame shows
    /// instead.
    pub(crate) fn frame_request(
        &self,
        url: &Url,
        options: &mut rustomium_script::FrameOptions,
    ) -> Result<FetchRequest, Box<FrameDocument>> {
        let refused = |why: &str| {
            let href = url.href();
            let page = crate::pages::error_page(&href, &NetError::Blocked(why.into()));
            Box::new(FrameDocument::error(href, page))
        };
        match url.scheme() {
            "http" | "https" | "data" => {}
            "file" => {
                return crate::renderer::local_subresource_request(&self.url, url)
                    .ok_or_else(|| refused("local file"));
            }
            s if rustomium_net::is_custom_scheme(s) => {
                return crate::renderer::custom_scheme_request(&self.url, url)
                    .map(|r| r.with_destination(Destination::Document))
                    .ok_or_else(|| refused("scheme"));
            }
            _ => {
                let stays = FrameDocument::none(url.href(), FrameContent::Stays);
                return Err(Box::new(stays));
            }
        }
        if self.url.scheme() == "https" && url.scheme() == "http" {
            return Err(refused("mixed content"));
        }
        let mut request = FetchRequest::navigate(url.href());
        if matches!(self.url.scheme(), "http" | "https") {
            let doc_origin = self.url.origin();
            request.referrer = if url.origin() == doc_origin {
                let mut r = self.url.without_fragment();
                r.set_username("");
                r.set_password("");
                Some(r.href())
            } else {
                Some(format!("{}/", doc_origin.ascii_serialization()))
            };
        }
        request.initiator = Initiator::document(&self.url.href(), false);
        request.purpose = Some(Purpose::Iframe);
        request.csp = options.csp.take();
        if let Some(s) = &options.submission {
            request.referrer = None;
            request.initiator = crate::protocol::initiator_of(s);
            request.form_csp.clone_from(&s.guard);
        }
        Ok(request)
    }

    /// Whether the sandbox of the document of `node` (`None`: the top-level
    /// one) lets it start a download.
    pub(crate) fn may_download(&mut self, node: Option<NodeId>) -> bool {
        self.with_page(|p| {
            let node = node.or(p.env().document.get());
            p.with_vm(|vm| {
                node.is_none_or(|n| rustomium_bindings::frames::download_allowed_from(vm, n))
            })
        })
        .unwrap_or(true)
    }

    /// The form submission to a frame was redirected to another site.
    pub(crate) fn frame_redirected(&mut self, id: FetchId, url: &str, keeps_body: bool) {
        if !self.frame_fetches.remove(&id) {
            return;
        }
        crate::stats::script(|| self.with_page(|p| p.frame_redirected(id, url, keeps_body)));
        self.after_script();
        self.dirty = true;
    }

    /// A `fetch()` / XHR response arrived.
    pub(crate) fn net_loaded(
        &mut self,
        id: u64,
        result: Result<rustomium_script::NetResponse, String>,
    ) {
        if !self.net_inflight.remove(&id) {
            return;
        }
        crate::stats::script(|| self.with_page(|p| p.net_response(id, result)));
    }

    /// Runs due tasks, timers and microtasks (for a while, or until
    /// `input_arrived`, `results_arrived` (the loader sent results that
    /// become tasks: a script, a frame document, a `fetch()` response) or
    /// a task asked for a fetch: the run ends between two tasks so the
    /// renderer starts the request and queues what arrived, instead of
    /// keeping them waiting behind the rest of the run). Until the page has
    /// painted content, a run also ends after the task in which the next
    /// frame became due, if the page is `shown`: the first frames go out as
    /// soon as they may, however many scripts are ready.
    pub(crate) fn run_event_loop(
        &mut self,
        now: Instant,
        shown: bool,
        input_arrived: &dyn Fn() -> bool,
        results_arrived: &dyn Fn() -> bool,
    ) {
        /// Longest run of consecutive tasks between renderer loop turns
        /// (long enough that a page's start-up work, such as hydration,
        /// usually finishes in one run, as some pages expect).
        const TASK_SLICE: Duration = Duration::from_millis(1000);
        let _span =
            rustomium_base::trace::span(rustomium_base::trace::Category::Js, "Event loop run");
        let t = self.page_time(now);
        let outbox = self.outbox.clone();
        let (first_paint_done, next_render_at) = (self.first_paint_done, self.next_render_at);
        crate::stats::script(|| {
            self.with_page(|p| {
                p.set_time_at(t, now);
                // (Before the first frame, whatever became ready is looked at
                // after each task.)
                let next = if first_paint_done {
                    next_render_at
                } else {
                    now
                };
                p.set_unpainted((shown && !p.painted_content()).then_some(next));
                // Bounded: a page that keeps queueing tasks must not starve
                // rendering, input and the browser's liveness probes (the loop
                // comes back at once while tasks are ready). User input
                // ends the run early: it goes before the remaining tasks.
                // (Asked before each task: network results and requests
                // end the run after one task at least, so a stream of them
                // cannot keep the page's tasks from running.)
                let first = std::cell::Cell::new(true);
                p.run_for_unless(TASK_SLICE, &|| {
                    if input_arrived() {
                        return true;
                    }
                    if first.replace(false) {
                        return false;
                    }
                    results_arrived() || outbox.borrow().has_fetches()
                });
            })
        });
        self.after_script();
        if self.load_seen_at.is_none() && self.page_load_fired() {
            self.load_seen_at = Some(now);
            crate::stats::load_event();
        }
    }

    /// The page became hidden or visible (see [`rustomium_script::Page::set_hidden`]).
    pub(crate) fn set_hidden(&mut self, hidden: bool) {
        self.with_page(|p| p.set_hidden(hidden));
    }

    /// The DOM's mutation counter (`None` without a DOM).
    pub(crate) fn dom_version(&self) -> Option<u64> {
        self.dom().map(|(dom, _)| dom.version())
    }

    /// Runs the `requestAnimationFrame` callbacks for a frame at `now`.
    pub(crate) fn run_animation_frame(&mut self, now: Instant) {
        let t = self.page_time(now);
        crate::stats::script(|| {
            self.with_page(|p| {
                if p.has_animation_frame_callbacks() {
                    p.run_animation_frame(t);
                }
            })
        });
        self.after_script();
    }

    /// When the document's animations need the next frame.
    pub(crate) fn animation_due(&self) -> Option<Instant> {
        if self.stopped {
            return None;
        }
        let t = self.engine.borrow().animation_deadline()?;
        let t = if t.is_finite() {
            t.clamp(0.0, 1.0e12)
        } else {
            0.0
        };
        Some(self.committed_at + Duration::from_secs_f64(t / 1000.0))
    }

    /// Advances CSS and script animations to `now` (marking the document
    /// for a repaint when anything changed) and dispatches their events.
    pub(crate) fn tick_animations(&mut self, now: Instant) {
        let t = self.page_time(now);
        let tick = {
            let Some((dom, document)) = self.dom() else {
                return;
            };
            self.engine.borrow_mut().tick_animations(&dom, document, t)
        };
        if tick != crate::animations::Tick::Idle {
            self.anim_dirty = true;
        }
        self.dispatch_animation_events();
    }

    /// Dispatches the queued `animation*` / `transition*` events.
    pub(crate) fn dispatch_animation_events(&mut self) {
        let events = {
            let Some((dom, _)) = self.dom() else { return };
            self.engine.borrow().take_animation_events(&dom)
        };
        if events.is_empty() {
            return;
        }
        use rustomium_script::InitValue;
        self.with_page(|p| {
            for e in events {
                // Nothing can observe it: no page task (and no garbage
                // event objects) for it.
                if !p.may_reach_listener(e.target.0, e.kind.event_type()) {
                    continue;
                }
                let pseudo = match e.target.1 {
                    Some(rustomium_style::selectors::PseudoElement::Before) => "::before",
                    Some(rustomium_style::selectors::PseudoElement::After) => "::after",
                    Some(rustomium_style::selectors::PseudoElement::Marker) => "::marker",
                    _ => "",
                };
                p.call_hook(
                    "animationEvent",
                    &[
                        InitValue::Str(e.kind.event_type().to_owned()),
                        InitValue::Node(Some(e.target.0)),
                        InitValue::Str(e.name),
                        InitValue::Number(e.elapsed),
                        InitValue::Str(pseudo.to_owned()),
                    ],
                );
            }
        });
        self.after_script();
    }

    /// The page clock: ms since the document was committed.
    /// The document is committed: its clock runs.
    pub(crate) fn start_clock(&mut self) {
        let now = Instant::now();
        let t = self.page_time(now);
        self.with_page(|p| p.start_clock(t, now));
    }

    fn page_time(&self, now: Instant) -> f64 {
        now.saturating_duration_since(self.committed_at)
            .as_secs_f64()
            * 1000.0
    }

    fn page_load_fired(&self) -> bool {
        match &self.tree {
            Tree::Scripted(p) => p.load_fired() || p.is_halted() || self.script_crashed,
            Tree::Static(_) => true,
        }
    }

    /// When the event loop must run next: now for queued tasks, else the
    /// next timer.
    pub(crate) fn next_script_deadline(&self) -> Option<Instant> {
        let Tree::Scripted(p) = &self.tree else {
            return None;
        };
        if p.is_halted() || self.script_crashed {
            return None;
        }
        if p.has_tasks() {
            return Some(Instant::now());
        }
        // A frame document's `load` that stops waiting for its
        // subresources.
        let frame_load = p.frame_load_deadline();
        let timer = p.next_timer_due().map(|due| {
            let ms = if due.is_finite() {
                due.clamp(0.0, 1.0e12)
            } else {
                0.0
            };
            self.committed_at + Duration::from_secs_f64(ms / 1000.0)
        });
        match (timer, frame_load) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        }
    }

    /// Lazy-loaded images (`<img loading=lazy>`) come within this distance
    /// of the viewport before they load (CSS px; Chrome uses 1250 px on
    /// fast connections).
    const LAZY_MARGIN: f64 = 1250.0;

    /// Releases the pending lazy images that are rendered within
    /// [`Self::LAZY_MARGIN`] of the top-level viewport (the intersection
    /// observer geometry of the current layout); returns whether any was
    /// (discovery then requests them).
    pub(crate) fn release_lazy_images(&mut self) -> bool {
        self.lazy_check = false;
        if self.lazy_pending.is_empty() || !self.first_paint_done {
            return false;
        }
        self.sync_frames();
        let released: Vec<NodeId> = {
            let Some((dom, document)) = self.dom() else {
                return false;
            };
            let targets: Vec<NodeId> = self
                .lazy_pending
                .iter()
                .copied()
                .filter(|&n| dom.contains(n) && dom.is_connected(n))
                .collect();
            if targets.is_empty() {
                Vec::new()
            } else {
                let margin = rustomium_bindings::view::MarginLength {
                    value: Self::LAZY_MARGIN,
                    percent: false,
                };
                let query = rustomium_bindings::view::IntersectionQuery {
                    root: rustomium_bindings::view::IntersectionRoot::Implicit,
                    root_margin: [margin; 4],
                    scroll_margin: [rustomium_bindings::view::MarginLength::default(); 4],
                    same_origin: vec![true; targets.len()],
                    targets,
                };
                let geometry = self
                    .engine
                    .borrow_mut()
                    .intersections(&dom, document, &query);
                query
                    .targets
                    .iter()
                    .zip(geometry)
                    .filter(|(_, g)| g.intersection.is_some())
                    .map(|(&n, _)| n)
                    .collect()
            }
        };
        let gone: Vec<NodeId> = match self.dom() {
            Some((dom, _)) => self
                .lazy_pending
                .iter()
                .copied()
                .filter(|&n| !dom.contains(n))
                .collect(),
            None => Vec::new(),
        };
        for n in gone {
            self.lazy_pending.remove(&n);
        }
        for n in &released {
            self.lazy_pending.remove(n);
            self.lazy_released.insert(*n);
        }
        if !released.is_empty() {
            self.lazy_ready = true;
        }
        !released.is_empty()
    }

    /// Whether something waits for its place in the viewport: lazy images,
    /// or videos that play only on screen (scrolling checks them).
    pub(crate) fn watches_viewport(&self) -> bool {
        !self.lazy_pending.is_empty() || !self.watched_videos().is_empty()
    }

    fn watched_videos(&self) -> Vec<NodeId> {
        match &self.tree {
            Tree::Scripted(p) if !p.is_halted() && !self.script_crashed => p.videos_to_watch(),
            _ => Vec::new(),
        }
    }

    /// Tells the videos that play only on screen whether they are (in the
    /// current layout).
    pub(crate) fn check_videos(&mut self) {
        self.lazy_check = false;
        let targets = self.watched_videos();
        if targets.is_empty() || !self.first_paint_done {
            return;
        }
        self.sync_frames();
        let shown: Vec<(NodeId, bool)> = {
            let Some((dom, document)) = self.dom() else {
                return;
            };
            let none = rustomium_bindings::view::MarginLength::default();
            let query = rustomium_bindings::view::IntersectionQuery {
                root: rustomium_bindings::view::IntersectionRoot::Implicit,
                root_margin: [none; 4],
                scroll_margin: [none; 4],
                same_origin: vec![true; targets.len()],
                targets,
            };
            let geometry = self
                .engine
                .borrow_mut()
                .intersections(&dom, document, &query);
            let shown = geometry.iter().map(|g| g.intersection.is_some());
            query.targets.iter().copied().zip(shown).collect()
        };
        self.with_page(|p| p.videos_visible(&shown));
        self.after_script();
    }

    /// Whether the page has intersection or resize observers.
    pub(crate) fn has_layout_observers(&self) -> bool {
        !self.script_crashed
            && matches!(&self.tree, Tree::Scripted(p) if !p.is_halted() && p.has_layout_observers())
    }

    /// Whether the observation steps must run at the next rendering
    /// opportunity even if no frame is painted (an observation started,
    /// something scrolled).
    pub(crate) fn observations_due(&self) -> bool {
        !self.script_crashed
            && matches!(&self.tree, Tree::Scripted(p) if !p.is_halted() && p.observations_due())
    }

    /// "Update the rendering", after style and layout: the resize
    /// observer steps (with the layout the frame paints: frames synced,
    /// the viewport set). No-op without observers.
    pub(crate) fn run_resize_observers(&mut self, viewport: Viewport) {
        if !self.has_layout_observers() {
            return;
        }
        self.sync_frames();
        {
            let mut engine = self.engine.borrow_mut();
            if engine.viewport != viewport {
                engine.viewport = viewport;
            }
        }
        crate::stats::script(|| self.with_page(|p| p.update_resize_observations()));
        self.after_script();
    }

    /// "Update the rendering", after layout: the update intersection
    /// observations steps. No-op without observers.
    pub(crate) fn run_intersection_observers(&mut self) {
        if !self.has_layout_observers() {
            return;
        }
        self.sync_frames();
        crate::stats::script(|| self.with_page(|p| p.update_intersection_observations()));
        self.after_script();
    }

    /// "Update the rendering" after a painted frame: the performance
    /// timeline entries of the frame (paint timing, largest contentful
    /// paint, layout shifts, event timing).
    pub(crate) fn run_timeline(&mut self) {
        if self.script_crashed || !matches!(&self.tree, Tree::Scripted(p) if !p.is_halted()) {
            return;
        }
        self.sync_frames();
        crate::stats::script(|| self.with_page(|p| p.update_timeline()));
        self.after_script();
    }

    /// Whether the performance timeline wants a rendering opportunity
    /// without a new frame (input events wait for one to end).
    pub(crate) fn timeline_due(&self) -> bool {
        matches!(&self.tree, Tree::Scripted(p) if !p.is_halted() && p.timeline_due())
    }

    /// Whether `requestAnimationFrame` callbacks wait for a frame.
    pub(crate) fn wants_animation_frame(&self) -> bool {
        !self.script_crashed
            && matches!(&self.tree, Tree::Scripted(p) if !p.is_halted() && p.has_animation_frame_callbacks())
    }

    /// Whether the page is quiet: no runnable task, no timer due soon, no
    /// request in flight.
    fn script_idle(&self, now: Instant) -> bool {
        let Tree::Scripted(p) = &self.tree else {
            return true;
        };
        if p.is_halted() || self.script_crashed {
            return true;
        }
        if p.has_tasks()
            || !self.net_inflight.is_empty()
            || rustomium_bindings::netstream::busy(p.env())
            || p.has_animation_frame_callbacks()
        {
            return false;
        }
        let t = self.page_time(now);
        p.next_timer_due().is_none_or(|due| due > t + 50.0)
    }

    /// Keeps the window `load` event waiting while subresources load.
    pub(crate) fn update_load_delay(&mut self) {
        let delayed = !self.pending.is_empty();
        // The documents with subresources still loading (frame documents'
        // `load` waits for theirs).
        let mut pending_docs: Vec<NodeId> = Vec::new();
        if let Some((dom, _)) = self.dom() {
            for key in &self.pending {
                match self.resources.get(key) {
                    Some(Resource::Sheet(e)) => pending_docs.push(e.doc),
                    Some(Resource::Image { targets }) => pending_docs.extend(
                        targets
                            .iter()
                            .filter(|(n, _)| dom.contains(*n))
                            .map(|(n, _)| dom.node_document(*n)),
                    ),
                    None => {}
                }
            }
        }
        pending_docs.sort_unstable_by_key(|d| d.to_bits());
        pending_docs.dedup();
        let discovered = self.discovered_docs.clone();
        self.with_page(|p| {
            p.set_load_delayed(delayed);
            p.set_frame_load_gate(discovered, pending_docs);
        });
    }

    /// Whether the load is complete: parsed and `load` fired (what scripts
    /// load after it does not count), or stopped.
    pub(crate) fn is_complete(&self) -> bool {
        let fired = matches!(&self.tree, Tree::Scripted(p) if p.load_fired());
        self.parse_done() && fired
            || self.nothing_loading() && (self.stopped || self.page_load_fired())
    }

    /// Whether the document is there but for some of its frames.
    pub(crate) fn waits_for_frames(&self) -> bool {
        matches!(&self.tree, Tree::Scripted(p) if p.waits_for_frames())
            && self.parse_done()
            && self.pending.is_empty()
            && self.script_fetches.is_empty()
    }

    /// Whether the document is parsed and nothing it asked for is on its
    /// way.
    /// Whether the document finished loading, and nothing it asked for
    /// through the renderer is on its way.
    pub(crate) fn loaded(&self) -> bool {
        self.nothing_loading()
            && self.net_inflight.is_empty()
            && self.page_load_fired()
            && !self.script_crashed
    }

    fn nothing_loading(&self) -> bool {
        self.parse_done()
            && self.pending.is_empty()
            && self.script_fetches.is_empty()
            && self.frame_fetches.is_empty()
    }

    /// Whether the page came to rest after its load: nothing loading, no
    /// task or request pending and no timer due within 50 ms, or 1 s after
    /// `load`.
    pub(crate) fn is_settled(&self) -> bool {
        if !self.nothing_loading() {
            return false;
        }
        if self.stopped {
            return true;
        }
        if !self.page_load_fired() {
            return false;
        }
        let now = Instant::now();
        let settled_by_time = self
            .load_seen_at
            .is_some_and(|t| now.saturating_duration_since(t) >= Duration::from_secs(1));
        settled_by_time || self.script_idle(now)
    }

    /// The current title (whitespace collapsed).
    pub(crate) fn title(&self) -> &str {
        &self.title
    }

    fn media_context(&self, viewport: Viewport) -> MediaContext {
        MediaContext::new(device(viewport), matches!(self.tree, Tree::Scripted(_)))
    }

    /// Notes that [`Document::discover`] runs now, or has nothing to find
    /// up to here (the collector keeps images whose source changed later,
    /// see `ViewHost::image_sources_seen`). Returns the DOM state for
    /// [`Document::discovery_needed`]: (DOM version, HTML images in the
    /// arena).
    pub(crate) fn mark_discovered(&self) -> Option<(u64, usize)> {
        let state = self
            .dom()
            .map(|(dom, _)| (dom.version(), dom.html_image_count()))?;
        self.engine.borrow_mut().sources_seen = state.0;
        Some(state)
    }

    /// Whether [`Document::discover`] may find something new since it ran
    /// with DOM state `since` (see [`Document::mark_discovered`]): an
    /// element it reads (`title`, `base`, `link`, `style`, `img`,
    /// `picture`/`source`, `video`) changed, came or went, the text of a
    /// `title` changed, an `<img>` was created, or the frame documents
    /// changed. Conservative (`true` when the change log does not reach
    /// back). Script that only animates other elements discovers nothing.
    pub(crate) fn discovery_needed(&self, since: (u64, usize)) -> bool {
        let Some((dom, _)) = self.dom() else {
            return true;
        };
        let dom = &*dom;
        if self.styles_open || discovery_changes(dom, since) {
            return true;
        }
        // Frame documents that came or went.
        let live: Vec<NodeId> = std::iter::once(self.dom().map(|(_, d)| d))
            .flatten()
            .chain(
                self.frame_docs()
                    .into_iter()
                    .map(|(_, d)| d)
                    .filter(|&d| dom.contains(d)),
            )
            .collect();
        live != self.discovered_docs
    }

    /// Finds new elements (title, `<base>`, stylesheets, images) and returns
    /// the fetches to start.
    pub(crate) fn discover(&mut self, viewport: Viewport) -> Vec<ResourceRequest> {
        enum Found {
            Base(NodeId, String),
            Sheet {
                node: NodeId,
                doc: NodeId,
                href: String,
                blocking: bool,
                cors: rustomium_script::CorsSetting,
                integrity: String,
            },
            Style {
                node: NodeId,
                doc: NodeId,
                /// Of its text.
                text: u64,
                /// Whether its `media` matches.
                blocking: bool,
                /// As written, resolved in a frame document, and whether
                /// the rule's media queries match.
                imports: Vec<(ImportSource, Option<String>, bool)>,
            },
            Image {
                node: NodeId,
                doc: NodeId,
                url: String,
                density: f32,
                cors: rustomium_script::CorsSetting,
            },
        }
        // (Policies of `<meta>` elements apply to what follows them.)
        self.with_page(|p| csp::settle(p.env()));
        let media = self.media_context(viewport);
        let mut found = Vec::new();
        let mut title = None;
        let mut seen_now = Vec::new();
        // Lazy images met that wait for the viewport (scripting enabled:
        // HTML "will lazy load element steps").
        let mut lazy_now = Vec::new();
        let scripted = matches!(self.tree, Tree::Scripted(_));
        let mut style_elements = 0;
        let mut styles_met = HashSet::new();
        let mut styles_open = false;
        let parsed = self.parse_done();
        let mut icon_links = Vec::new();
        // HTML `img` elements met walking the documents.
        let mut images = 0;
        let frame_docs: Vec<NodeId> = self.frame_docs().into_iter().map(|(_, d)| d).collect();
        // Documents discovered before that are gone (discarded frame
        // documents), and the elements of theirs discovery handled.
        let mut gone_docs: Vec<NodeId> = Vec::new();
        let mut gone_nodes: Vec<NodeId> = Vec::new();
        let mut live_docs = None;
        let mut frame_urls = FrameUrls::default();
        {
            let Some((dom, document)) = self.dom() else {
                return Vec::new();
            };
            let dom = &*dom;
            let live: Vec<NodeId> = std::iter::once(document)
                .chain(frame_docs.iter().copied().filter(|&d| dom.contains(d)))
                .collect();
            if live != self.discovered_docs {
                gone_docs = self
                    .discovered_docs
                    .iter()
                    .copied()
                    .filter(|d| !live.contains(d))
                    .collect();
                if !gone_docs.is_empty() {
                    gone_nodes = self
                        .seen
                        .keys()
                        .copied()
                        .filter(|&n| !dom.contains(n) || !live.contains(&dom.node_document(n)))
                        .collect();
                }
                live_docs = Some(live);
            }
            let nodes = std::iter::once(document)
                .chain(frame_docs.iter().copied().filter(|&d| dom.contains(d)))
                .flat_map(|d| with_shadow_trees(dom, d));
            for n in nodes {
                let Some(e) = dom.element(n) else { continue };
                if is_style(dom, n) {
                    style_elements += 1;
                    if !parsed && dom.node_document(n) == document && is_last_in_document(dom, n) {
                        styles_open = true;
                        styles_met.insert(n);
                        continue;
                    }
                    let mut engine = self.engine.borrow_mut();
                    let Some(sources) = engine.stylist.style_import_sources(dom, n) else {
                        continue;
                    };
                    styles_met.insert(n);
                    let text = {
                        use std::hash::{Hash, Hasher};
                        let mut h = std::collections::hash_map::DefaultHasher::new();
                        for c in dom.children(n) {
                            dom.character_data(c).hash(&mut h);
                        }
                        h.finish()
                    };
                    let known = self.styles.get(&n).is_some_and(|s| {
                        s.text == text
                            && s.imports.len() == sources.len()
                            && s.imports.iter().zip(&sources).all(|(a, b)| a.0 == b.0)
                    });
                    if known {
                        continue;
                    }
                    let in_frame = dom.node_document(n) != document;
                    found.push(Found::Style {
                        node: n,
                        doc: dom.node_document(n),
                        text,
                        blocking: e
                            .attribute("media")
                            .is_none_or(|m| MediaQueryList::parse_str(m).evaluate(&media)),
                        imports: sources
                            .into_iter()
                            .map(|(source, queries)| {
                                let resolved = in_frame
                                    .then(|| {
                                        let url = source.url.trim();
                                        self.resolve_in_frame(dom, n, url, &mut frame_urls)
                                    })
                                    .flatten();
                                (source, resolved, queries.evaluate(&media))
                            })
                            .collect(),
                    });
                    continue;
                }
                if e.namespace != Some(Namespace::Html) {
                    continue;
                }
                if title.is_none()
                    && &*e.local_name == "title"
                    && dom.node_document(n) == document
                    && dom.containing_shadow_root(n).is_none()
                {
                    title = Some(collapse_whitespace(&text_of_children(dom, n)));
                }
                let previous = self.seen.get(&n);
                match &*e.local_name {
                    "base"
                        if dom.node_document(n) != document
                            || dom.containing_shadow_root(n).is_some() => {}
                    "base" => {
                        if previous.is_none()
                            && let Some(href) = e.attribute("href")
                        {
                            found.push(Found::Base(n, href.to_owned()));
                        }
                        seen_now.push((n, String::new()));
                    }
                    "link" => {
                        let rel = e.attribute("rel").unwrap_or("");
                        let has = |t: &str| {
                            rel.split_ascii_whitespace()
                                .any(|r| r.eq_ignore_ascii_case(t))
                        };
                        // The page's icon (`icon`, also in `shortcut icon`;
                        // not `apple-touch-icon`).
                        if has("icon")
                            && dom.node_document(n) == document
                            && let Some(href) = e.attribute("href").map(str::trim)
                            && !href.is_empty()
                        {
                            icon_links.push(crate::favicon::IconLink {
                                href: href.to_owned(),
                                sizes: e.attribute("sizes").map(str::to_owned),
                                mime: e.attribute("type").map(str::to_owned),
                            });
                        }
                        if dom.link_wants_sheet(n)
                            && let Some(href) = e.attribute("href").filter(|h| !h.trim().is_empty())
                        {
                            let mut href = href.trim().to_owned();
                            // Frame documents resolve against their own base.
                            if dom.node_document(n) != document
                                && let Some(u) =
                                    self.resolve_in_frame(dom, n, &href, &mut frame_urls)
                            {
                                href = u;
                            }
                            if previous != Some(&href) {
                                let blocking = e
                                    .attribute("media")
                                    .is_none_or(|m| MediaQueryList::parse_str(m).evaluate(&media));
                                found.push(Found::Sheet {
                                    node: n,
                                    doc: dom.node_document(n),
                                    href: href.clone(),
                                    blocking,
                                    cors: rustomium_script::CorsSetting::from_attribute(
                                        e.attribute("crossorigin"),
                                    ),
                                    integrity: e
                                        .attribute("integrity")
                                        .unwrap_or_default()
                                        .to_owned(),
                                });
                                seen_now.push((n, href));
                            }
                        }
                    }
                    "img" => {
                        images += 1;
                        if scripted
                            && previous.is_none()
                            && !self.lazy_released.contains(&n)
                            && e.attribute("loading")
                                .is_some_and(|v| v.trim().eq_ignore_ascii_case("lazy"))
                        {
                            lazy_now.push(n);
                            continue;
                        }
                        let selected = select_image(dom, n, &media).map(|mut sel| {
                            // Frame documents resolve against their own base.
                            if dom.node_document(n) != document
                                && let Some(u) =
                                    self.resolve_in_frame(dom, n, sel.url.trim(), &mut frame_urls)
                            {
                                sel.url = u;
                            }
                            sel
                        });
                        if let Some(sel) = selected
                            && previous != Some(&sel.url)
                        {
                            seen_now.push((n, sel.url.clone()));
                            found.push(Found::Image {
                                node: n,
                                doc: dom.node_document(n),
                                url: sel.url,
                                density: sel.density,
                                cors: rustomium_script::CorsSetting::from_attribute(
                                    e.attribute("crossorigin"),
                                ),
                            });
                        }
                    }
                    // A `<video>`'s poster frame (shown until playback
                    // starts; its size is the video's natural size until
                    // then).
                    "video" => {
                        if let Some(poster) = e
                            .attribute("poster")
                            .map(str::trim)
                            .filter(|p| !p.is_empty())
                        {
                            let mut url = poster.to_owned();
                            if dom.node_document(n) != document
                                && let Some(u) =
                                    self.resolve_in_frame(dom, n, &url, &mut frame_urls)
                            {
                                url = u;
                            }
                            if previous != Some(&url) {
                                seen_now.push((n, url.clone()));
                                found.push(Found::Image {
                                    node: n,
                                    doc: dom.node_document(n),
                                    url,
                                    density: 1.0,
                                    cors: rustomium_script::CorsSetting::NoCors,
                                });
                            }
                        }
                    }
                    _ => {}
                }
            }
            // `<img>` elements that are not in the document still load
            // their image (`new Image()` preloading, HTML "update the image
            // data"), so their `load` / `error` events fire; those of the
            // frame documents too (`new frame.contentWindow.Image()`, as
            // MotionMark's tests preload their images). Visiting every node
            // of the arena is skipped when all its images were met.
            let disconnected = dom.html_image_count() > images;
            for n in disconnected.then(|| dom.all_nodes()).into_iter().flatten() {
                let Some(e) = dom.element(n) else { continue };
                if e.namespace != Some(Namespace::Html)
                    || &*e.local_name != "img"
                    || dom.is_connected(n)
                {
                    continue;
                }
                let owner = dom.node_document(n);
                if owner != document && !frame_docs.contains(&owner) {
                    continue;
                }
                let selected = select_image(dom, n, &media).map(|mut sel| {
                    // Frame documents resolve against their own base.
                    if owner != document
                        && let Some(u) =
                            self.resolve_in_frame(dom, n, sel.url.trim(), &mut frame_urls)
                    {
                        sel.url = u;
                    }
                    sel
                });
                if selected.is_none() {
                    // Nothing to load: no event will fire at it.
                    self.engine.borrow_mut().unloaded_images.insert(n);
                }
                if let Some(sel) = selected
                    && self.seen.get(&n) != Some(&sel.url)
                {
                    seen_now.push((n, sel.url.clone()));
                    found.push(Found::Image {
                        node: n,
                        doc: dom.node_document(n),
                        url: sel.url,
                        density: sel.density,
                        cors: rustomium_script::CorsSetting::from_attribute(
                            e.attribute("crossorigin"),
                        ),
                    });
                }
            }
        }
        let discovered_changed = live_docs.is_some();
        if let Some(live) = live_docs {
            self.discovered_docs = live;
        }
        if !gone_docs.is_empty() {
            self.forget_documents(&gone_docs, &gone_nodes);
        }
        for (n, key) in seen_now {
            self.seen.insert(n, key);
        }
        self.lazy_pending.extend(lazy_now);
        self.style_elements = style_elements;
        self.styles_open = styles_open;
        self.forget_styles(&styles_met);
        self.icon_links = icon_links;
        if let Some(t) = title {
            self.title = t;
        }
        let mut requests = Vec::new();
        let mut image_events: Vec<(NodeId, &'static str)> = Vec::new();
        let top = self.dom().map(|(_, d)| d);
        for f in found {
            match f {
                Found::Base(node, href) => {
                    // The first <base href> sets the document base URL.
                    if !self.base_set {
                        self.base_set = true;
                        if let Ok(u) = self.url.join(href.trim())
                            && !self.base_refused(node, &u)
                        {
                            self.base = u;
                        }
                    }
                }
                Found::Sheet {
                    node,
                    doc,
                    href,
                    blocking,
                    cors,
                    integrity,
                } => {
                    let count = self.sheet_counts.entry(doc).or_default();
                    if *count >= MAX_STYLESHEETS {
                        continue;
                    }
                    let Ok(mut url) = self.base.join(&href) else {
                        image_events.push((node, "error"));
                        continue;
                    };
                    let effective = Effective::StyleSrcElem;
                    let checked =
                        self.check_policy(doc, Some(node), effective, &integrity, &mut url);
                    let Ok(guard) = checked else {
                        image_events.push((node, "error"));
                        continue;
                    };
                    if self.style_blocked(doc, &url, cors, &integrity) {
                        image_events.push((node, "error"));
                        continue;
                    }
                    let Some(request) = self.request_for(&url, Destination::Style) else {
                        image_events.push((node, "error"));
                        continue;
                    };
                    let href = url.href();
                    let origin = self
                        .with_page(|p| rustomium_bindings::frames::document_origin(p.env(), doc));
                    let request = match origin {
                        Some(origin) => from_origin(request, &origin, cors),
                        None => with_cors(request, cors),
                    }
                    .with_integrity(&integrity)
                    .with_csp(guard);
                    let key = self.key();
                    let (in_head, holds) = self.sheet_blocks(node);
                    let blocks = blocking && in_head;
                    self.timed.insert(key, (doc, "link", blocks));
                    *self.sheet_counts.entry(doc).or_default() += 1;
                    self.resources.insert(
                        key,
                        Resource::Sheet(SheetEntry {
                            owner: node,
                            doc,
                            root: key,
                            parent: None,
                            inline: false,
                            url: href,
                            blocks,
                            depth: 0,
                            sheet: None,
                            children: Vec::new(),
                        }),
                    );
                    self.pending.insert(key);
                    if blocking && holds {
                        self.block_rendering(key, doc, top);
                    }
                    requests.push(ResourceRequest {
                        key,
                        request,
                        kind: ResourceKind::Stylesheet(self.encoding),
                        integrity,
                        answer: None,
                    });
                }
                Found::Style {
                    node,
                    doc,
                    text,
                    blocking,
                    imports,
                } => {
                    let changed = self.styles.get(&node).is_none_or(|s| s.text != text);
                    let waited = self.styles.get(&node).is_some_and(|s| s.waiting);
                    let (in_head, holds) = self.sheet_blocks(node);
                    let mut keys = Vec::with_capacity(imports.len());
                    for (written, resolved, matches) in imports {
                        let url = self
                            .base
                            .join(resolved.as_deref().unwrap_or(written.url.trim()));
                        let key = url.ok().and_then(|url| {
                            // (Loaded for another element, or before a
                            // change of this one.)
                            let at = (doc, url.href(), written.modifiers.clone());
                            if let Some(&key) = self.style_imports.get(&at)
                                && self.resources.contains_key(&key)
                                && !self.failed_sheets.contains(&key)
                            {
                                return Some(key);
                            }
                            let import = Import {
                                owner: node,
                                doc,
                                url,
                                parent: None,
                                modifiers: written.modifiers.clone(),
                                blocks: blocking && matches && in_head,
                            };
                            let request = self.import_request(import)?;
                            let key = request.key;
                            self.style_imports.insert(at, key);
                            if blocking && matches && holds {
                                self.block_rendering(key, doc, top);
                            }
                            requests.push(request);
                            Some(key)
                        });
                        keys.push((written, key));
                    }
                    let attach = !keys.is_empty()
                        || self
                            .styles
                            .get(&node)
                            .is_some_and(|s| !s.imports.is_empty());
                    self.styles.insert(
                        node,
                        StyleState {
                            text,
                            imports: keys,
                            waiting: changed || waited,
                        },
                    );
                    if attach {
                        self.attach_style_imports(node);
                    }
                    image_events.extend(self.style_event(node));
                }
                Found::Image {
                    node,
                    doc,
                    url,
                    density,
                    cors,
                } => {
                    // (Loaded or not, it is no longer given up on.)
                    self.engine.borrow_mut().unloaded_images.remove(&node);
                    // Nor does it wait for an earlier source.
                    self.engine.borrow_mut().fetching_images.remove(&node);
                    let Ok(mut url) = self.base.join(&url) else {
                        self.engine.borrow_mut().unloaded_images.insert(node);
                        continue;
                    };
                    let checked =
                        self.check_policy(doc, Some(node), Effective::ImgSrc, "", &mut url);
                    let Ok(guard) = checked else {
                        self.engine.borrow_mut().broken_images.insert(node);
                        image_events.push((node, "error"));
                        continue;
                    };
                    let mut href = url.href();
                    let answer = self.image_answer(doc, &href);
                    if self.has_policy(doc) {
                        href = format!("{} {href}", doc.to_bits());
                    }
                    if answer.is_none()
                        && let Some(&key) = self.image_keys.get(&href)
                    {
                        if let Some(Resource::Image { targets }) = self.resources.get_mut(&key) {
                            targets.push((node, density));
                        }
                        // Already decoded: use it right away.
                        if let Some(image) = self.decoded.get(&key).cloned() {
                            let d = if density > 0.0 { density } else { 1.0 };
                            let size =
                                Size::new(image.width() as f32 / d, image.height() as f32 / d);
                            let mut engine = self.engine.borrow_mut();
                            engine.images.insert(node, (image, size));
                            engine.broken_images.remove(&node);
                            if self.unclean.contains(&key) {
                                engine.unclean_images.insert(node);
                            } else {
                                engine.unclean_images.remove(&node);
                            }
                            if let Some(&r) = self.ratio_only.get(&key) {
                                engine.ratio_only.insert(node, r);
                            }
                            engine.invalidate_replaced_sizes();
                            image_events.push((node, "load"));
                        } else if self.failed_images.contains(&key) {
                            self.engine.borrow_mut().broken_images.insert(node);
                            image_events.push((node, "error"));
                        } else {
                            // Joins a fetch in flight.
                            self.engine.borrow_mut().fetching_images.insert(node);
                        }
                        continue;
                    }
                    if self.image_counts.get(&doc).copied().unwrap_or(0) >= MAX_IMAGES {
                        self.engine.borrow_mut().unloaded_images.insert(node);
                        continue;
                    }
                    let Some(request) = self.request_for(&url, Destination::Image) else {
                        self.engine.borrow_mut().unloaded_images.insert(node);
                        continue;
                    };
                    let request = with_cors(request, cors).with_csp(guard);
                    let key = self.key();
                    *self.image_counts.entry(doc).or_default() += 1;
                    // (An answer is of its navigation only.)
                    if answer.is_none() {
                        let initiator = self.with_page(|p| {
                            rustomium_bindings::loadtiming::initiator_of(p.env(), node)
                        });
                        if let Some(initiator) = initiator {
                            self.timed.insert(key, (doc, initiator, false));
                        }
                        self.image_keys.insert(href, key);
                    }
                    self.resources.insert(
                        key,
                        Resource::Image {
                            targets: vec![(node, density)],
                        },
                    );
                    self.pending.insert(key);
                    self.engine.borrow_mut().fetching_images.insert(node);
                    requests.push(ResourceRequest {
                        key,
                        request,
                        kind: ResourceKind::Image,
                        integrity: String::new(),
                        answer,
                    });
                }
            }
        }
        if !requests.is_empty() || discovered_changed {
            self.update_load_delay();
        }
        self.fire_image_events(image_events);
        requests
    }

    /// The image at `url`, if `doc` was made to show it and it is still to
    /// be decoded.
    fn image_answer(&mut self, doc: NodeId, url: &str) -> Option<Vec<u8>> {
        if self.image_answers.is_empty() {
            return None;
        }
        let own = self.dom().is_some_and(|(dom, document)| {
            doc == document && self.url.href() == url
                || dom
                    .document_data(doc)
                    .is_some_and(|d| d.url.as_deref() == Some(url))
        });
        own.then(|| self.image_answers.remove(url)).flatten()
    }

    /// Whether the stylesheet of `node` blocks rendering in the terms of
    /// HTML, and whether the first paint waits for it here.
    fn sheet_blocks(&mut self, node: NodeId) -> (bool, bool) {
        self.with_page(|p| {
            let dom = p.env().dom.borrow();
            (
                rustomium_bindings::loadtiming::sheet_blocks_rendering(p.env(), &dom, node),
                rustomium_bindings::loadtiming::sheet_holds_paint(p.env(), &dom, node),
            )
        })
        .unwrap_or((false, true))
    }

    /// The first paint of the document `doc` (`top`: the page's) waits for
    /// the stylesheet `key`: a frame is shown when its own sheets are there,
    /// the page around it does not wait for them.
    fn block_rendering(&mut self, key: u64, doc: NodeId, top: Option<NodeId>) {
        if !self.first_paint_done && Some(doc) == top {
            self.blocking.insert(key);
        }
        if Some(doc) != top && !self.frames_rendered.contains(&doc) {
            self.frame_blocking
                .entry(doc)
                .or_insert_with(|| (HashSet::new(), Instant::now()))
                .0
                .insert(key);
        }
    }

    /// Starts loading an `@import`; `None` when it may not.
    fn import_request(&mut self, import: Import) -> Option<ResourceRequest> {
        let Import {
            owner,
            doc,
            mut url,
            parent,
            modifiers,
            blocks,
        } = import;
        if self.sheet_counts.get(&doc).copied().unwrap_or(0) >= MAX_STYLESHEETS {
            return None;
        }
        let cors = match modifiers.cross_origin {
            None => rustomium_script::CorsSetting::NoCors,
            Some(false) => rustomium_script::CorsSetting::Anonymous,
            Some(true) => rustomium_script::CorsSetting::UseCredentials,
        };
        let integrity = modifiers.integrity.as_deref().unwrap_or_default();
        let guard = self
            .check_policy(doc, None, Effective::StyleSrcElem, integrity, &mut url)
            .ok()?;
        if self.style_blocked(doc, &url, cors, integrity) {
            return None;
        }
        let mut request = self
            .request_for(&url, Destination::Style)?
            .with_integrity(integrity);
        // The referrer is the sheet with the rule, or the element's
        // document.
        let from = match &parent {
            Some((_, base)) => Some(base.clone()),
            None => self.dom().and_then(|(dom, _)| {
                let data = dom.document_data(doc)?;
                Url::parse(data.url.as_deref()?).ok()
            }),
        };
        if let Some(from) = from.filter(|u| matches!(u.scheme(), "http" | "https")) {
            request.referrer = match modifiers.referrer_policy {
                Some(policy) => referrer_with(policy, &from, &url),
                None => referrer_of(&from, &url),
            };
        }
        let origin = self.with_page(|p| rustomium_bindings::frames::document_origin(p.env(), doc));
        if let Some(origin) = origin {
            request = from_origin(request, &origin, cors);
        }
        let key = self.key();
        *self.sheet_counts.entry(doc).or_default() += 1;
        let (parent, root, depth, inline) = match parent {
            Some((parent, _)) => match self.resources.get(&parent) {
                Some(Resource::Sheet(e)) => (Some(parent), e.root, e.depth + 1, e.inline),
                _ => return None,
            },
            None => (None, key, 1, true),
        };
        self.resources.insert(
            key,
            Resource::Sheet(SheetEntry {
                owner,
                doc,
                root,
                parent,
                inline,
                url: url.href(),
                blocks,
                depth,
                sheet: None,
                children: Vec::new(),
            }),
        );
        self.pending.insert(key);
        self.timed.insert(key, (doc, "css", blocks));
        Some(ResourceRequest {
            key,
            request: request.with_csp(guard),
            kind: ResourceKind::Stylesheet(self.encoding),
            integrity: integrity.to_owned(),
            answer: None,
        })
    }

    /// Whether `url` is the sheet `key` or one that imports it.
    fn imports_itself(&self, key: u64, url: &str) -> bool {
        let mut at = Some(key);
        while let Some(Resource::Sheet(e)) = at.and_then(|k| self.resources.get(&k)) {
            let sheet = e.sheet.as_ref().and_then(|s| s.base_url.as_deref());
            if e.url == url || sheet == Some(url) {
                return true;
            }
            at = e.parent;
        }
        false
    }

    /// Gives the stylist the loaded imports of the `<style>` element `node`.
    fn attach_style_imports(&mut self, node: NodeId) {
        let Some(state) = self.styles.get(&node) else {
            return;
        };
        let loaded = state
            .imports
            .iter()
            .filter_map(|(url, key)| Some((url.clone(), self.built_import((*key)?)?)))
            .collect();
        let mut engine = self.engine.borrow_mut();
        engine.stylist.set_style_imports(node, loaded);
        engine.invalidate_rules();
        self.dirty = true;
    }

    /// The import `key` of `<style>` elements, with its own: the same one
    /// for each.
    fn built_import(&self, key: u64) -> Option<Arc<Stylesheet>> {
        if let Some(sheet) = self.built_imports.borrow().get(&key) {
            return Some(sheet.clone());
        }
        let sheet = self.build_sheet(key, 0)?;
        self.built_imports.borrow_mut().insert(key, sheet.clone());
        Some(sheet)
    }

    /// The event the `<style>` element `node` waits for, once it and its
    /// imports are done (HTML "update a style block").
    fn style_event(&mut self, node: NodeId) -> Option<(NodeId, &'static str)> {
        let state = self.styles.get(&node).filter(|s| s.waiting)?;
        let mut failed = false;
        for (_, key) in &state.imports {
            match key {
                Some(key) if !self.sheet_tree_done(*key, 0) => return None,
                Some(key) => failed |= self.sheet_tree_failed(*key),
                None => failed = true,
            }
        }
        self.styles.get_mut(&node)?.waiting = false;
        Some((node, if failed { "error" } else { "load" }))
    }

    /// Whether the sheet `key` or one of its imports failed to load.
    fn sheet_tree_failed(&self, key: u64) -> bool {
        self.failed_sheets.contains(&key)
            || matches!(self.resources.get(&key), Some(Resource::Sheet(e))
                if e.children.iter().any(|&(_, c)| self.sheet_tree_failed(c)))
    }

    /// Forgets the `<style>` elements that are not in `met`: they went
    /// away (inserted again, they start over).
    fn forget_styles(&mut self, met: &HashSet<NodeId>) {
        if self.styles.len() <= met.len() && self.styles.keys().all(|n| met.contains(n)) {
            return;
        }
        let mut engine = self.engine.borrow_mut();
        self.styles.retain(|n, s| {
            let keep = met.contains(n);
            if !keep && !s.imports.is_empty() {
                engine.stylist.set_style_imports(*n, Vec::new());
            }
            keep
        });
    }

    /// Whether the policy forbids `url` as the base URL that the `base`
    /// element `node` asks for.
    fn base_refused(&mut self, node: NodeId, url: &Url) -> bool {
        self.static_policies.base(url).blocked
            || self
                .with_page(|p| csp::base_refused(p.env(), node, url))
                .unwrap_or(false)
    }

    /// Whether the integrity policy of `doc` blocks this style sheet.
    fn style_blocked(
        &mut self,
        doc: NodeId,
        url: &Url,
        cors: rustomium_script::CorsSetting,
        integrity: &str,
    ) -> bool {
        self.with_page(|p| {
            rustomium_bindings::integrity::blocks(
                p.env(),
                Some(doc),
                rustomium_bindings::integrity::Destination::Style,
                &url.href(),
                cors != rustomium_script::CorsSetting::NoCors,
                integrity,
            )
        })
        .unwrap_or(false)
    }

    /// Fires `load` / `error` at elements whose resource finished: `<img>`
    /// (HTML "update the image data") and stylesheet `<link>`s.
    fn fire_image_events(&mut self, events: Vec<(NodeId, &'static str)>) {
        if events.is_empty() {
            return;
        }
        self.with_page(|p| {
            // (A `<video>`'s poster fires nothing.)
            let events: Vec<(NodeId, &str)> = p.with_dom(|dom, _| {
                events
                    .into_iter()
                    .filter(|&(node, _)| dom.contains(node) && !dom.is_html_element(node, "video"))
                    .collect()
            });
            // The images are no longer loading for the collector
            // (`image_loading`): the later ones stay pinned while the
            // listeners of the earlier ones run.
            p.dispatch_simple_events(&events, false);
        });
    }

    /// The CSS images among `wanted` that the policies of their documents
    /// allow (`img-src`), and what to request instead of some: the URL and
    /// what its redirects are checked against.
    #[allow(clippy::type_complexity)]
    fn allowed_css_images(
        &mut self,
        wanted: Vec<(Option<NodeId>, Arc<str>)>,
        base: &Url,
    ) -> (
        Vec<Arc<str>>,
        HashMap<String, (Url, Option<Box<csp::Guard>>)>,
    ) {
        let mut requests = HashMap::new();
        let policies = !self.static_policies.is_empty()
            || self.with_page(|p| csp::settle(p.env())).unwrap_or(false);
        let page = self.dom().map(|(_, d)| d);
        let mut allowed = Vec::with_capacity(wanted.len());
        for (doc, url) in wanted {
            if !policies {
                allowed.push(url);
                continue;
            }
            let key = (doc, url);
            let known = self.checked_css_images.get(&key).copied();
            let ok = known.unwrap_or_else(|| {
                let (Some(owner), Ok(mut u)) = (doc.or(page), base.join(key.1.trim())) else {
                    return true;
                };
                let href = u.href();
                match self.check_policy(owner, None, Effective::ImgSrc, "", &mut u) {
                    Ok(guard) => {
                        requests.entry(href).or_insert((u, guard));
                        true
                    }
                    Err(()) => false,
                }
            });
            if known.is_none() {
                self.checked_css_images.insert(key.clone(), ok);
            }
            if ok {
                allowed.push(key.1);
            }
        }
        (allowed, requests)
    }

    /// Starts fetches for the CSS images used by the last layout (see
    /// [`crate::css_images`]).
    pub(crate) fn discover_css_images(&mut self) -> Vec<ResourceRequest> {
        let mut wanted = self.engine.borrow_mut().take_wanted_css_images();
        // (`url()` is no image, not the document itself.)
        wanted.retain(|(_, url)| !url.trim().is_empty());
        if wanted.is_empty() {
            return Vec::new();
        }
        let base = self.base.clone();
        let (wanted, mut checked) = self.allowed_css_images(wanted, &base);
        let mut css = std::mem::take(&mut self.css);
        let mut count = css.len();
        let mut requests = Vec::new();
        let document = self.dom().map(|(_, d)| d);
        let found = css.wanted(&wanted, &base, |url| {
            if count >= MAX_IMAGES {
                return None;
            }
            let request = match checked.remove(&url.href()) {
                Some((url, guard)) => self.request_for(&url, Destination::Image)?.with_csp(guard),
                None => self.request_for(url, Destination::Image)?,
            };
            count += 1;
            let key = self.key();
            self.pending.insert(key);
            if let Some(d) = document {
                self.timed.insert(key, (d, "css", false));
            }
            requests.push(ResourceRequest {
                key,
                request,
                kind: ResourceKind::Image,
                integrity: String::new(),
                answer: None,
            });
            Some(key)
        });
        self.css = css;
        for (url, key) in found.shared {
            if let Some(image) = self.decoded.get(&key).cloned() {
                self.engine.borrow_mut().insert_css_image(url, image);
                self.dirty = true;
            }
        }
        if !requests.is_empty() {
            self.update_load_delay();
        }
        requests
    }

    fn key(&mut self) -> u64 {
        let k = self.next_key;
        self.next_key += 1;
        k
    }

    /// A subresource request for `url` with the referrer policy
    /// `strict-origin-when-cross-origin`.
    pub(crate) fn request_for(&self, url: &Url, destination: Destination) -> Option<FetchRequest> {
        match url.scheme() {
            "http" | "https" | "data" => {}
            "file" => return crate::renderer::local_subresource_request(&self.url, url),
            s if rustomium_net::is_custom_scheme(s) => {
                return crate::renderer::custom_scheme_request(&self.url, url)
                    .map(|r| r.with_destination(destination));
            }
            _ => return None,
        }
        let mut request = FetchRequest::get(url.href()).with_destination(destination);
        let doc_origin = self.url.origin();
        if matches!(self.url.scheme(), "http" | "https") {
            request.origin = Some(doc_origin.ascii_serialization());
            request.referrer = referrer_of(&self.url, url);
        }
        Some(request)
    }

    /// The response for the stylesheet `key` is in this process (it is
    /// being parsed).
    pub(crate) fn sheet_arrived(&mut self, key: u64) {
        if self.blocking.contains(&key) {
            self.arrived_sheets.0.insert(key);
            self.arrived_sheets.1 = Some(Instant::now());
        }
    }

    /// When the steps of a load happened (its result follows).
    pub(crate) fn load_timed(&mut self, load: crate::loader::Load, timing: Box<LoadTiming>) {
        use crate::loader::Load;
        match load {
            Load::Script(id) | Load::Frame(id) => {
                self.with_page(|p| p.fetch_timed(id, timing));
            }
            Load::Resource(key) => {
                self.sheet_arrived(key);
                if let Some((doc, initiator, blocking)) = self.timed.remove(&key) {
                    if matches!(self.resources.get(&key), Some(Resource::Sheet(_))) {
                        self.with_page(|p| p.sheet_timed(doc, &timing));
                    }
                    self.with_page(|p| {
                        p.resource_timed(Some(doc), initiator, blocking, *timing);
                    });
                }
            }
        }
    }

    /// The navigation that made this document is over, with this timing.
    pub(crate) fn navigation_timed(&mut self, timing: &LoadTiming) {
        self.with_page(|p| p.navigation_ended(timing));
    }

    /// Handles a finished subresource; may return `@import` fetches.
    pub(crate) fn resource_loaded(&mut self, key: u64, payload: Payload) -> Vec<ResourceRequest> {
        if !self.pending.remove(&key) {
            return Vec::new();
        }
        // (What it blocks waits for its imports too.)
        let blocked = self.blocking.remove(&key);
        self.arrived_sheets.0.remove(&key);
        let mut frame_blocked = Vec::new();
        if !self.frame_blocking.is_empty() {
            for (&doc, (keys, since)) in &mut self.frame_blocking {
                if keys.remove(&key) {
                    frame_blocked.push((doc, *since));
                }
            }
            let before = self.frame_blocking.len();
            self.frame_blocking.retain(|_, (keys, _)| !keys.is_empty());
            // (Loaded or failed: the frame renders now, whatever else the
            // stylesheet does to the document.)
            if self.frame_blocking.len() != before {
                self.dirty = true;
            }
        }
        let payload = self.check_stylesheet_type(key, payload);
        if let Payload::Refused(why) = &payload {
            self.with_page(|p| p.console_error(why));
        }
        let mut requests = Vec::new();
        // The `<link>` a stylesheet (or one of its imports) belongs to:
        // `load` or `error` fires at it once the whole tree is done.
        let sheet_root = match self.resources.get(&key) {
            Some(Resource::Sheet(e)) => Some(e.root),
            _ => None,
        };
        if self.webfonts.owns(key) {
            let data = match payload {
                Payload::Font(data) => Ok(data),
                Payload::Failed(reason) => Err(reason),
                _ => Err("not a font".into()),
            };
            let (registered, next) = {
                let engine = self.engine.borrow();
                let mut fonts = engine.fonts.borrow_mut();
                self.webfonts.loaded(key, data, &mut fonts)
            };
            if registered {
                self.fonts_changed();
            }
            if let Some(r) = next {
                requests.extend(self.font_request(r));
            }
            self.update_unseen_families(Instant::now());
            self.update_load_delay();
            self.notify_fonts();
            return requests;
        }
        match payload {
            Payload::Stylesheet {
                text, url, parsed, ..
            } => {
                let Some(Resource::Sheet(entry)) = self.resources.get(&key) else {
                    return requests;
                };
                if !self.discovered_docs.contains(&entry.doc) {
                    // Its document was discarded while it loaded.
                    self.resources.remove(&key);
                    return requests;
                }
                self.sheets_loaded += 1;
                let (root, depth, owner, doc) = (entry.root, entry.depth, entry.owner, entry.doc);
                let (inline, blocks) = (entry.inline, entry.blocks);
                let sheet = match parsed {
                    Some(sheet) => sheet,
                    None => Arc::new(Stylesheet::parse(&text, Origin::Author, Some(&url))),
                };
                if key == root && !inline {
                    // What the `<link>`'s CSSOM shows (its own rules; the
                    // imports are rules of it).
                    self.with_page(|p| p.set_link_sheet_text(owner, Some(text.clone())));
                }
                let base = Url::parse(&url).unwrap_or_else(|_| self.url.clone());
                let media = {
                    let viewport = self.engine.borrow().viewport;
                    self.media_context(viewport)
                };
                let mut children = Vec::new();
                if depth < MAX_IMPORT_DEPTH {
                    for (index, import) in sheet.imports.iter().enumerate() {
                        if !import.supports || import.source.url.trim().is_empty() {
                            continue;
                        }
                        let Ok(u) = base.join(import.source.url.trim()) else {
                            continue;
                        };
                        if u.href() == base.href() || self.imports_itself(key, &u.href()) {
                            continue;
                        }
                        let matches = import.media.evaluate(&media);
                        let import = Import {
                            owner,
                            doc,
                            url: u,
                            parent: Some((key, base.clone())),
                            modifiers: import.source.modifiers.clone(),
                            blocks: blocks && matches,
                        };
                        let Some(request) = self.import_request(import) else {
                            continue;
                        };
                        let child = request.key;
                        if matches && blocked {
                            self.blocking.insert(child);
                        }
                        if matches {
                            for &(doc, since) in &frame_blocked {
                                self.frame_blocking
                                    .entry(doc)
                                    .or_insert_with(|| (HashSet::new(), since))
                                    .0
                                    .insert(child);
                            }
                        }
                        children.push((index, child));
                        requests.push(request);
                    }
                }
                if let Some(Resource::Sheet(entry)) = self.resources.get_mut(&key) {
                    entry.sheet = Some(sheet);
                    entry.children = children;
                }
                if inline {
                    self.built_imports.borrow_mut().remove(&root);
                    for node in self.styles_importing(root) {
                        self.attach_style_imports(node);
                    }
                } else if let Some(built) = self.build_sheet(root, 0) {
                    let mut engine = self.engine.borrow_mut();
                    engine.stylist.set_external_stylesheet_parsed(owner, built);
                    engine.invalidate_rules();
                }
                self.dirty = true;
            }
            Payload::Image(image, _, _) if self.css.owns(key) => {
                let mut engine = self.engine.borrow_mut();
                for url in self.css.targets(key) {
                    engine.insert_css_image(url.clone(), image.clone());
                }
                drop(engine);
                self.decoded.insert(key, image);
                self.dirty = true;
            }
            Payload::Image(image, ratio, clean) => {
                if let Some(r) = ratio {
                    self.ratio_only.insert(key, r);
                }
                if !clean {
                    self.unclean.insert(key);
                }
                if let Some(Resource::Image { targets }) = self.resources.get(&key) {
                    let mut engine = self.engine.borrow_mut();
                    let mut events = Vec::with_capacity(targets.len());
                    for &(node, density) in targets {
                        let d = if density > 0.0 { density } else { 1.0 };
                        let size = Size::new(image.width() as f32 / d, image.height() as f32 / d);
                        engine.images.insert(node, (image.clone(), size));
                        engine.broken_images.remove(&node);
                        // (Pinned while the events go out.)
                        engine.fetching_images.remove(&node);
                        if clean {
                            engine.unclean_images.remove(&node);
                        } else {
                            engine.unclean_images.insert(node);
                        }
                        match ratio {
                            Some(r) => engine.ratio_only.insert(node, r),
                            None => engine.ratio_only.remove(&node),
                        };
                        events.push((node, "load"));
                    }
                    engine.invalidate_replaced_sizes();
                    drop(engine);
                    self.decoded.insert(key, image);
                    self.dirty = true;
                    self.fire_image_events(events);
                }
            }
            Payload::Font(_) => {}
            Payload::Failed(reason) | Payload::Refused(reason) => {
                if std::env::var_os("RUSTOMIUM_TRACE_RENDERER").is_some() {
                    eprintln!("rustomium-renderer: subresource {key} failed: {reason}");
                }
                if let Some(root) = sheet_root {
                    self.failed_sheets.insert(key);
                    if root == key
                        && let Some(Resource::Sheet(e)) = self.resources.get(&key)
                        && !e.inline
                    {
                        let owner = e.owner;
                        self.with_page(|p| p.set_link_sheet_text(owner, None));
                    }
                }
                // Missing stylesheets are ignored; missing images keep
                // their placeholder (and fire `error`).
                if let Some(Resource::Image { targets }) = self.resources.get(&key) {
                    let targets: Vec<NodeId> = targets.iter().map(|&(n, _)| n).collect();
                    self.failed_images.insert(key);
                    let mut engine = self.engine.borrow_mut();
                    for &n in &targets {
                        engine.broken_images.insert(n);
                        engine.fetching_images.remove(&n);
                    }
                    drop(engine);
                    self.fire_image_events(targets.into_iter().map(|n| (n, "error")).collect());
                }
                self.dirty = true;
            }
        }
        if let Some(root) = sheet_root {
            self.sheet_events(root);
        }
        self.with_page(|p| p.invalidate_layout());
        self.update_load_delay();
        requests
    }

    /// A stylesheet served with another type than `text/css` is an error,
    /// except for a same-origin sheet of a quirks-mode document (HTML,
    /// "the link element": process the linked resource).
    fn check_stylesheet_type(&mut self, key: u64, payload: Payload) -> Payload {
        let Payload::Stylesheet {
            content_type: Some(ct),
            url,
            ..
        } = &payload
        else {
            return payload;
        };
        if ct == "text/css" {
            return payload;
        }
        let Some(Resource::Sheet(entry)) = self.resources.get(&key) else {
            return payload;
        };
        let doc = entry.doc;
        let same_origin = Url::parse(url).is_ok_and(|u| u.origin() == self.url.origin());
        let quirks = self.with_page(|p| {
            p.with_dom(|dom, _| {
                dom.contains(doc) && dom.document_mode(doc) == rustomium_dom::DocumentMode::Quirks
            })
        });
        if quirks == Some(true) && same_origin {
            payload
        } else {
            Payload::Failed(format!("not a stylesheet ({ct})"))
        }
    }

    /// Fires `load` (or `error`, when the sheet itself failed) at the
    /// `<link>` of the stylesheet `root` once it and all its imports are
    /// done (HTML "the link element" fetch and process steps: the event
    /// fires after the critical subresources; a failed import does not
    /// make the sheet fail). Module loaders (webpack's CSS chunks) wait
    /// for these events.
    fn sheet_events(&mut self, root: u64) {
        let Some(Resource::Sheet(entry)) = self.resources.get(&root) else {
            return;
        };
        if entry.inline {
            let nodes = self.styles_importing(root);
            let events = nodes.into_iter().filter_map(|n| self.style_event(n));
            let events = events.collect();
            self.fire_image_events(events);
            return;
        }
        let owner = entry.owner;
        let event = if self.failed_sheets.contains(&root) {
            "error"
        } else if self.sheet_tree_done(root, 0) {
            "load"
        } else {
            return;
        };
        self.fire_image_events(vec![(owner, event)]);
    }

    /// The `<style>` elements that import the sheet `root`.
    fn styles_importing(&self, root: u64) -> Vec<NodeId> {
        self.styles
            .iter()
            .filter(|(_, s)| s.imports.iter().any(|&(_, k)| k == Some(root)))
            .map(|(&n, _)| n)
            .collect()
    }

    /// Whether the sheet `key` and its imports finished loading (failed
    /// ones count as finished).
    fn sheet_tree_done(&self, key: u64, depth: u32) -> bool {
        if self.failed_sheets.contains(&key) {
            return true;
        }
        let Some(Resource::Sheet(entry)) = self.resources.get(&key) else {
            return true;
        };
        entry.sheet.is_some()
            && (depth > MAX_IMPORT_DEPTH
                || entry
                    .children
                    .iter()
                    .all(|&(_, c)| self.sheet_tree_done(c, depth + 1)))
    }

    /// Drops what discovery kept for documents that are gone (discarded
    /// frame documents): their stylesheets (parsed sheets and the
    /// stylist's entries for their `<link>`s), their stylesheet counts
    /// and the elements of theirs it handled (`nodes`). Sheets still
    /// loading are dropped when they finish.
    fn forget_documents(&mut self, docs: &[NodeId], nodes: &[NodeId]) {
        for d in docs {
            self.frame_blocking.remove(d);
            self.frames_rendered.remove(d);
        }
        let gone: HashSet<NodeId> = nodes.iter().copied().collect();
        let mut owners = Vec::new();
        let mut images_gone = Vec::new();
        self.resources.retain(|key, r| match r {
            Resource::Sheet(e) if docs.contains(&e.doc) && !self.pending.contains(key) => {
                if e.root == *key {
                    owners.push(e.owner);
                }
                self.failed_sheets.remove(key);
                false
            }
            // Images: kept while an element of a remaining document shows
            // the same URL.
            Resource::Image { targets } => {
                targets.retain(|(n, _)| !gone.contains(n));
                if targets.is_empty() && !self.pending.contains(key) {
                    images_gone.push(*key);
                    false
                } else {
                    true
                }
            }
            _ => true,
        });
        for key in &images_gone {
            self.decoded.remove(key);
            self.failed_images.remove(key);
            self.unclean.remove(key);
            self.ratio_only.remove(key);
        }
        if !images_gone.is_empty() {
            let gone_keys: HashSet<u64> = images_gone.into_iter().collect();
            self.image_keys.retain(|_, k| !gone_keys.contains(k));
        }
        self.style_imports.retain(|(d, _, _), _| !docs.contains(d));
        self.built_imports
            .borrow_mut()
            .retain(|k, _| self.resources.contains_key(k));
        for d in docs {
            self.sheet_counts.remove(d);
            self.image_counts.remove(d);
        }
        for n in nodes {
            self.seen.remove(n);
        }
        let mut engine = self.engine.borrow_mut();
        for owner in owners {
            engine.stylist.remove_external_stylesheet(owner);
        }
        for n in nodes {
            engine.images.remove(n);
            engine.ratio_only.remove(n);
            engine.broken_images.remove(n);
            engine.unloaded_images.remove(n);
            engine.fetching_images.remove(n);
            engine.unclean_images.remove(n);
        }
    }

    /// Builds the sheet `key` with its loaded imports attached.
    fn build_sheet(&self, key: u64, depth: u32) -> Option<Arc<Stylesheet>> {
        let Some(Resource::Sheet(entry)) = self.resources.get(&key) else {
            return None;
        };
        let mut sheet = entry.sheet.clone()?;
        if depth <= MAX_IMPORT_DEPTH && !entry.children.is_empty() {
            let sheet = Arc::make_mut(&mut sheet);
            for &(index, child) in &entry.children {
                if let Some(c) = self.build_sheet(child, depth + 1) {
                    sheet.set_import(index, c);
                }
            }
        }
        Some(sheet)
    }

    /// Before the first layout: starts loading the `@font-face` faces the
    /// styled text needs, without laying it out. `None` when there is none
    /// to wait for.
    fn discover_first_fonts(
        &mut self,
        rules_key: (usize, usize, bool),
    ) -> Option<Vec<ResourceRequest>> {
        if self.first_paint_done || self.engine.borrow().last_layout().is_some() {
            return None;
        }
        if self.first_fonts.is_some_and(|(key, _)| key == rules_key) {
            return self.first_fonts_wait(Instant::now()).map(|_| Vec::new());
        }
        let _forced = rustomium_base::trace::forced_by(|| "web font discovery".into());
        let rules = {
            let (dom, document) = self.dom()?;
            let mut engine = self.engine.borrow_mut();
            engine.ensure_styles(&dom, document)?;
            self.font_rules(&dom, document, &mut engine)
        };
        self.webfonts.add_rules(rules);
        let used = {
            let (dom, document) = self.dom()?;
            let mut engine = self.engine.borrow_mut();
            let styles = engine.ensure_styles(&dom, document)?;
            self.webfonts.styled_text(&dom, document, styles)
        };
        let wanted = {
            let engine = self.engine.borrow();
            let mut fonts = engine.fonts.borrow_mut();
            self.webfonts.wanted(&used, &mut fonts)
        };
        // (The wait begins with the requests, not before the restyle.)
        let now = Instant::now();
        let until = self.first_fonts.map_or_else(
            || now + crate::webfonts::FIRST_FONTS_TIMEOUT,
            |(_, until)| until,
        );
        self.first_fonts = Some((rules_key, until));
        let requests = self.request_fonts(wanted);
        self.first_fonts_wait(now).map(|_| requests)
    }

    /// Until when the first paint waits for the fonts found before the
    /// first layout.
    fn first_fonts_wait(&self, now: Instant) -> Option<Instant> {
        let (_, until) = self.first_fonts?;
        let until = self.blocking_fonts_wait().unwrap_or(until);
        (self.webfonts.loading() && now < until).then_some(until)
    }

    /// The document's `@font-face` rules, with the base URL of each: the
    /// sheet it came from, else the document (inline `<style>`).
    fn font_rules(
        &self,
        dom: &rustomium_dom::Dom,
        document: NodeId,
        engine: &mut Engine,
    ) -> Vec<(rustomium_style::stylesheet::FontFaceRule, Option<Url>)> {
        let mut bases: Vec<(&rustomium_style::stylesheet::FontFaceRule, Url)> = Vec::new();
        for r in self.resources.values() {
            if let Resource::Sheet(SheetEntry {
                sheet: Some(sheet), ..
            }) = r
            {
                let base = sheet
                    .base_url
                    .as_deref()
                    .and_then(|b| Url::parse(b).ok())
                    .unwrap_or_else(|| self.base.clone());
                bases.extend(sheet.font_faces.iter().map(|f| (f, base.clone())));
            }
        }
        let device = device(engine.viewport);
        let rules = engine.stylist.font_faces(dom, document, &device);
        rules
            .into_iter()
            .map(|rule| {
                let base = bases
                    .iter()
                    .find(|(f, _)| **f == rule)
                    .map_or_else(|| self.base.clone(), |(_, b)| b.clone());
                (rule, Some(base))
            })
            .collect()
    }

    /// Starts loading the `@font-face` faces the laid-out text needs
    /// (see [`crate::webfonts`]); forces a layout, unless fonts found
    /// before the first one are on their way.
    pub(crate) fn discover_fonts(&mut self) -> Vec<ResourceRequest> {
        self.take_font_wishes();
        let rules_key = (self.sheets_loaded, self.style_elements, self.parse_done());
        if let Some(requests) = self.discover_first_fonts(rules_key) {
            return requests;
        }
        let layout_count = self.engine.borrow().layout_count;
        let new_rules = self.font_rules_key != Some(rules_key);
        if !new_rules && layout_count == self.font_layout_seen {
            return Vec::new();
        }
        let mut rules = Vec::new();
        {
            let Some((dom, document)) = self.dom() else {
                return Vec::new();
            };
            let mut engine = self.engine.borrow_mut();
            let _forced = rustomium_base::trace::forced_by(|| "web font discovery".into());
            engine.ensure_layout(&dom, document);
            if new_rules {
                rules = self.font_rules(&dom, document, &mut engine);
            }
        }
        self.font_rules_key = Some(rules_key);
        self.font_layout_seen = layout_count;
        let wanted = {
            let engine = self.engine.borrow();
            if new_rules {
                self.webfonts.add_rules(rules);
            }
            let used = engine
                .last_layout()
                .map(|tree| self.webfonts.unseen_text(tree))
                .unwrap_or_default();
            let mut fonts = engine.fonts.borrow_mut();
            self.webfonts.wanted(&used, &mut fonts)
        };
        self.request_fonts(wanted)
    }

    /// Whether a script asked for the font of an `@font-face` rule since
    /// the fonts were looked for.
    pub(crate) fn script_asked_fonts(&self) -> bool {
        !self.outbox.borrow().font_loads.is_empty()
    }

    /// What scripts said about `document.fonts` since the last call.
    fn take_font_wishes(&mut self) {
        let (loads, watches) = {
            let mut out = self.outbox.borrow_mut();
            if out.font_loads.is_empty() && out.font_watches.is_empty() {
                return;
            }
            (
                std::mem::take(&mut out.font_loads),
                std::mem::take(&mut out.font_watches),
            )
        };
        for (number, face) in watches {
            self.webfonts.watch(number, face);
        }
        for key in loads {
            self.webfonts.force(key);
        }
        // The rules may be new, and the text is looked through again.
        self.font_rules_key = None;
        if let Some((key, _)) = &mut self.first_fonts {
            key.0 = usize::MAX;
        }
    }

    /// Fetches the `wanted` fonts.
    fn request_fonts(&mut self, wanted: crate::webfonts::Wanted) -> Vec<ResourceRequest> {
        let registered = wanted.registered;
        if registered {
            self.fonts_changed();
        }
        for number in wanted.scripts {
            self.with_page(|p| p.notify_font_wanted(number));
            self.after_script();
        }
        let mut requests = Vec::new();
        for r in wanted.requests {
            requests.extend(self.font_request(r));
        }
        if !requests.is_empty() {
            self.update_load_delay();
            self.fonts_asked.get_or_insert_with(Instant::now);
            self.update_unseen_families(Instant::now());
        }
        if registered || wanted.report || !requests.is_empty() {
            self.notify_fonts();
        }
        requests
    }

    /// A fetch for a web font: destination `font`, CORS mode (the network
    /// service checks cross-origin responses).
    fn font_request(&mut self, mut r: crate::webfonts::FontRequest) -> Option<ResourceRequest> {
        let document = self.dom().map(|(_, d)| d)?;
        let guard = loop {
            let checked = self.check_policy(document, None, Effective::FontSrc, "", &mut r.url);
            if let Ok(guard) = checked {
                break guard;
            }
            // The next source of the face, if there is one.
            let key = self.key();
            self.webfonts.started(r.face, key);
            let (registered, next) = {
                let engine = self.engine.borrow();
                let mut fonts = engine.fonts.borrow_mut();
                self.webfonts
                    .loaded(key, Err("blocked by a policy".into()), &mut fonts)
            };
            if registered {
                self.fonts_changed();
            }
            r = next?;
        };
        let integrity = r.modifiers.integrity.as_deref().unwrap_or_default();
        let mut request = self
            .request_for(&r.url, Destination::Font)?
            .with_integrity(integrity)
            .with_csp(guard);
        if request.origin.is_some() {
            request.mode = rustomium_net::RequestMode::Cors;
            request.credentials = if r.modifiers.cross_origin == Some(true) {
                rustomium_net::CredentialsMode::Include
            } else {
                rustomium_net::CredentialsMode::SameOrigin
            };
            if let Some(policy) = r.modifiers.referrer_policy {
                request.referrer = referrer_with(policy, &self.url, &r.url);
            }
        }
        let key = self.key();
        self.webfonts.started(r.face, key);
        self.pending.insert(key);
        self.timed.insert(key, (document, "css", false));
        Some(ResourceRequest {
            key,
            request,
            kind: ResourceKind::Font,
            integrity: integrity.to_owned(),
            answer: None,
        })
    }

    /// A web font was registered: relayout (computed values do not depend
    /// on font metrics: `ex` and `ch` are 0.5em).
    fn fonts_changed(&mut self) {
        self.engine.borrow_mut().invalidate_fonts();
        self.dirty = true;
        self.with_page(|p| p.invalidate_layout());
    }

    /// Reports the `@font-face` faces to `document.fonts`.
    fn notify_fonts(&mut self) {
        let statuses = self.webfonts.statuses();
        let loading = self.webfonts.loading();
        let faces: Vec<(String, &str)> = statuses.iter().map(|(f, s)| (f.clone(), *s)).collect();
        self.with_page(|p| p.notify_fonts(&faces, loading));
        self.after_script();
    }

    /// Until when the first paint waits for the fonts whose text is not
    /// drawn without them.
    fn blocking_fonts_wait(&self) -> Option<Instant> {
        let asked = self.fonts_asked.filter(|_| self.webfonts.blocking())?;
        let block_end = self.committed_at + crate::webfonts::FONT_BLOCK_TIMEOUT;
        Some(block_end.min(asked + crate::webfonts::BLOCKING_FONTS_TIMEOUT))
    }

    /// Which text is not drawn, for want of its font: that of the blocking
    /// faces asked for before the first paint, until the block period ends.
    /// (What was drawn in a fallback font stays.)
    pub(crate) fn update_unseen_families(&mut self, now: Instant) {
        if self.first_paint_done && self.unseen_families.is_empty() {
            return;
        }
        let mut families = if now < self.committed_at + crate::webfonts::FONT_BLOCK_TIMEOUT {
            self.webfonts.blocking_families()
        } else {
            Vec::new()
        };
        if self.first_paint_done {
            families.retain(|f| self.unseen_families.contains(f));
        }
        if families == self.unseen_families {
            return;
        }
        self.unseen_families.clone_from(&families);
        let changed = {
            let engine = self.engine.borrow();
            let mut fonts = engine.fonts.borrow_mut();
            fonts.set_unseen_families(families)
        };
        if changed {
            self.fonts_changed();
        }
    }

    /// When text that is not drawn shows in its fallback font.
    pub(crate) fn unseen_text_deadline(&self) -> Option<Instant> {
        (!self.unseen_families.is_empty())
            .then(|| self.committed_at + crate::webfonts::FONT_BLOCK_TIMEOUT)
    }

    /// Whether a web font that holds the first paint is still loading.
    pub(crate) fn fonts_blocking(&self) -> bool {
        self.blocking_fonts_wait()
            .is_some_and(|t| Instant::now() < t)
            || self.first_fonts_wait(Instant::now()).is_some()
    }

    /// Whether the first paint may happen now; otherwise when to check again.
    pub(crate) fn first_paint_gate(&self, now: Instant) -> Result<(), Instant> {
        if self.first_paint_done {
            return Ok(());
        }
        if (!self.blocking.is_empty() || self.head_unfinished())
            && now < self.committed_at + stylesheet_timeout()
        {
            return Err(self.committed_at + stylesheet_timeout());
        }
        if let Some(until) = self.blocking_fonts_wait().filter(|&t| now < t) {
            return Err(until);
        }
        if let Some(until) = self.first_fonts_wait(now) {
            return Err(until);
        }
        if self.parse_may_finish(now) {
            return Err(self.committed_at + PARSE_PAINT_DELAY);
        }
        Ok(())
    }

    /// Whether the parser has not come to the body yet: the rest of the
    /// head may hold stylesheets the first paint waits for
    /// (<https://html.spec.whatwg.org/#render-blocked>).
    fn head_unfinished(&self) -> bool {
        !self.parse_done()
            && self.dom().is_some_and(|(dom, document)| {
                let root = dom
                    .children(document)
                    .find(|&n| dom.is_html_element(n, "html"));
                !root.is_some_and(|root| {
                    dom.children(root).any(|n| {
                        dom.is_html_element(n, "body") || dom.is_html_element(n, "frameset")
                    })
                })
            })
    }

    /// Whether the document is still being parsed, and may be done soon.
    fn parse_may_finish(&self, now: Instant) -> bool {
        !self.parse_done() && now < self.committed_at + PARSE_PAINT_DELAY
    }

    /// Until when the page's tasks give way to the first frame: all it
    /// waits for is in this process already (stylesheets being parsed) or
    /// may be in a moment (the fonts of its text, if they are cached). A
    /// start-up script that is ready in that moment would hold the frame
    /// back for as long as it runs. `None`: tasks run (the frame may be
    /// painted now, or waits for something slow).
    ///
    /// (Which task queue goes first is the browser's choice:
    /// <https://html.spec.whatwg.org/#event-loop-processing-model>.)
    pub(crate) fn first_frame_near(&self, now: Instant) -> Option<Instant> {
        if self.first_paint_done || self.parse_may_finish(now) || self.head_unfinished() {
            return None;
        }
        let until = if self.blocking.is_empty() {
            if !self.fonts_blocking() {
                return None;
            }
            self.fonts_asked? + crate::webfonts::FIRST_FONTS_TIMEOUT
        } else {
            let (arrived, last) = &self.arrived_sheets;
            if !self.blocking.is_subset(arrived) {
                return None;
            }
            (*last)? + ARRIVED_SHEETS_HOLD
        };
        (now < until).then_some(until)
    }

    /// Runs style, layout (if anything changed) and paint.
    pub(crate) fn render(&mut self, viewport: Viewport) -> Option<Rendered> {
        self.sync_frames();
        self.sync_canvases();
        let rendered = {
            let (dom, document) = self.dom()?;
            let mut engine = self.engine.borrow_mut();
            if engine.viewport != viewport {
                engine.viewport = viewport;
            }
            engine.paint(&dom, document)
        };
        let mut rendered = rendered;
        self.add_wheel_listener_reasons(&mut rendered);
        // (Frames shown in this paint no longer wait for stylesheets.)
        let blocked = self.blocked_frames();
        for (_, d) in self.frame_docs() {
            if !blocked.contains(&d) {
                self.frames_rendered.insert(d);
            }
        }
        self.first_paint_done = true;
        self.dirty = false;
        self.anim_dirty = false;
        Some(rendered)
    }

    /// Marks the scrollers of `rendered` that a cancelable `wheel`
    /// listener may concern (on the scroller, an ancestor or a
    /// descendant, or on a window): the browser's compositor leaves them
    /// to the main thread, which dispatches the event first.
    fn add_wheel_listener_reasons(&self, rendered: &mut Rendered) {
        use rustomium_gfx::MainThreadReasons;
        let Tree::Scripted(page) = &self.tree else {
            return;
        };
        if rendered.scrollers.is_empty() {
            return;
        }
        let (window, targets) = page.blocking_wheel_targets();
        if !window && targets.is_empty() {
            return;
        }
        let dom = page.env().dom.borrow();
        let up = |n: NodeId| dom.parent(n).or_else(|| dom.shadow_host(n));
        // The listeners' nodes and their ancestors: a scroller among them
        // holds a listener's node (or is it); one below a listener's node
        // has it as an ancestor.
        let mut around = std::collections::HashSet::new();
        for &t in &targets {
            let mut cur = Some(t);
            while let Some(n) = cur {
                if !around.insert(n) {
                    break;
                }
                cur = up(n);
            }
        }
        let targets: std::collections::HashSet<NodeId> = targets.into_iter().collect();
        for (node, s) in rendered
            .scroller_nodes
            .iter()
            .zip(rendered.scrollers.iter_mut())
        {
            let below_listener = || {
                let mut cur = Some(*node);
                while let Some(n) = cur {
                    if targets.contains(&n) {
                        return true;
                    }
                    cur = up(n);
                }
                false
            };
            if window || around.contains(node) || below_listener() {
                s.main_thread = s
                    .main_thread
                    .union(MainThreadReasons::BLOCKING_WHEEL_LISTENER);
            }
        }
    }

    /// Takes the current pictures of the page's `<canvas>` elements for
    /// painting (snapshots are cached per bitmap version).
    fn sync_canvases(&mut self) {
        let Tree::Scripted(page) = &self.tree else {
            return;
        };
        let env = page.env().clone();
        let engine = self.engine.borrow();
        {
            let mut gl = engine.webgl_surfaces.borrow_mut();
            gl.clear();
            gl.extend(rustomium_bindings::webgl::webgl_canvases(&env));
        }
        let mut images = engine.canvas_images.borrow_mut();
        let nodes = rustomium_bindings::canvas::canvas_nodes(&env);
        images.retain(|n, _| nodes.contains(n));
        for node in nodes {
            match rustomium_bindings::canvas::canvas_image(&env, node) {
                Some(image) => {
                    images.insert(node, image);
                }
                None => {
                    images.remove(&node);
                }
            }
        }
    }

    /// The element at a document position (forces layout).
    pub(crate) fn element_at(&self, x: f32, y: f32) -> Option<NodeId> {
        self.sync_frames();
        let (dom, document) = self.dom()?;
        let mut n = self.engine.borrow_mut().element_at(&dom, document, x, y)?;
        // Inert content is not hit-testable: the nearest non-inert
        // ancestor gets the event (nothing outside a modal dialog).
        while dom.is_inert(n) {
            n = dom.parent_element(n)?;
        }
        Some(n)
    }

    /// The page's nested browsing contexts: (frame element, document).
    fn frame_docs(&self) -> Vec<(NodeId, NodeId)> {
        let Tree::Scripted(p) = &self.tree else {
            return Vec::new();
        };
        p.env()
            .windows
            .borrow()
            .iter()
            // Out-of-process frames render elsewhere.
            .filter(|w| w.remote.get() == 0)
            .filter_map(|w| Some((w.frame?, w.document.get()?)))
            .collect()
    }

    /// The page's out-of-process frames (frame element → window id).
    fn remote_frames(&self) -> HashMap<NodeId, u64> {
        let Tree::Scripted(p) = &self.tree else {
            return HashMap::new();
        };
        rustomium_bindings::oopif::remote_frames(p.env())
            .into_iter()
            .collect()
    }

    /// Requests for the browser about out-of-process frames.
    pub(crate) fn oopif_out(&self) -> Vec<rustomium_bindings::oopif::OopifOut> {
        let Tree::Scripted(p) = &self.tree else {
            return Vec::new();
        };
        rustomium_bindings::oopif::take_out(p.env())
    }

    /// The frame documents still waiting for their render-blocking
    /// stylesheets (for a while: see [`STYLESHEET_TIMEOUT`]).
    fn blocked_frames(&self) -> HashSet<NodeId> {
        let now = Instant::now();
        self.frame_blocking
            .iter()
            .filter(|(_, (keys, since))| !keys.is_empty() && now < *since + stylesheet_timeout())
            .map(|(&d, _)| d)
            .collect()
    }

    /// When a frame waiting for its stylesheets stops waiting (the
    /// renderer wakes up then: see [`Document::expire_frame_blocking`]).
    pub(crate) fn frame_blocking_deadline(&self) -> Option<Instant> {
        self.frame_blocking
            .values()
            .map(|(_, since)| *since + stylesheet_timeout())
            .min()
    }

    /// Frames whose stylesheets did not arrive in time are rendered
    /// without them (the document renders again: nothing else may).
    pub(crate) fn expire_frame_blocking(&mut self, now: Instant) {
        let before = self.frame_blocking.len();
        self.frame_blocking
            .retain(|_, (_, since)| now < *since + stylesheet_timeout());
        if self.frame_blocking.len() != before {
            self.dirty = true;
        }
    }

    /// Hands the current frames to the engine (before layout / hit tests).
    pub(crate) fn sync_frames(&self) {
        let frames = self.frame_docs();
        let remote = self.remote_frames();
        let blocked = self.blocked_frames();
        let mut engine = self.engine.borrow_mut();
        if engine.blocked_frames != blocked {
            engine.blocked_frames = blocked;
        }
        if engine.remote_frames != remote {
            engine.remote_frames = remote;
            engine.invalidate_layout();
        }
        if engine.frame_docs != frames {
            engine.frame_docs = frames;
            // Frame documents are laid out (and styled) by their own
            // engines; this document only relays out.
            engine.invalidate_frames();
        }
    }

    /// The frame element whose document contains `node` (`None` for the
    /// top-level document).
    pub(crate) fn frame_of(&self, node: NodeId) -> Option<NodeId> {
        let (dom, document) = self.dom()?;
        if !dom.contains(node) {
            return None;
        }
        let doc = dom.node_document(node);
        if doc == document {
            return None;
        }
        self.frame_docs()
            .into_iter()
            .find(|&(_, d)| d == doc)
            .map(|(f, _)| f)
    }

    /// The base URL of the document containing `node`.
    /// `raw` resolved against the base URL of `node`'s (frame) document,
    /// through `cache`: a discovery pass finds each frame document's base
    /// once, not once per element (that walked the document for `<base>`
    /// per image: quadratic, and every frame of an animation that changes
    /// the DOM is discovered), and resolves each distinct URL once.
    fn resolve_in_frame(
        &self,
        dom: &Dom,
        node: NodeId,
        raw: &str,
        cache: &mut FrameUrls,
    ) -> Option<String> {
        let doc = dom.node_document(node);
        let urls = cache.resolved.entry(doc).or_default();
        if let Some(r) = urls.get(raw) {
            return r.clone();
        }
        let base = cache
            .bases
            .entry(doc)
            .or_insert_with(|| self.base_of(dom, node));
        let r = base.join(raw).ok().map(|u| u.href());
        urls.insert(raw.to_owned(), r.clone());
        r
    }

    fn base_of(&self, dom: &Dom, node: NodeId) -> Url {
        let doc = dom.node_document(node);
        if self.dom().is_some_and(|(_, d)| d == doc) {
            return self.base.clone();
        }
        let url = dom
            .document_data(doc)
            .and_then(|d| d.url.as_deref().map(str::to_owned))
            .filter(|u| !u.starts_with("about:"));
        let base = dom
            .descendants(doc)
            .find(|&n| is_html(dom, n, "base") && dom.has_attribute(n, "href"))
            .and_then(|b| Some((b, dom.get_attribute(b, "href")?.to_owned())));
        let doc_url = url
            .and_then(|u| Url::parse(&u).ok())
            .unwrap_or_else(|| self.base.clone());
        base.and_then(|(b, href)| Some((b, doc_url.join(href.trim()).ok()?)))
            .filter(|(b, url)| match &self.tree {
                Tree::Scripted(p) => csp::base_allowed(p.env(), *b, url),
                Tree::Static(_) => true,
            })
            .map_or(doc_url, |(_, url)| url)
    }

    /// Wheel input at a document position: scrolls a frame under it if
    /// it can scroll (then the page must not).
    pub(crate) fn scroll_frame_at(&mut self, x: f32, y: f32, dx: f32, dy: f32) -> bool {
        let consumed = self.engine.borrow_mut().scroll_frame_at(x, y, dx, dy);
        if consumed {
            self.dirty = true;
        }
        consumed
    }

    /// Whether the document point is over the scrollport of a scroll
    /// container the browser treats as a scroll region (it does not scroll
    /// the page there; see [`crate::engine::scroll_regions`]).
    pub(crate) fn in_scroll_region(&self, x: f32, y: f32) -> bool {
        let Some((dom, document)) = self.dom() else {
            return false;
        };
        let mut engine = self.engine.borrow_mut();
        let tree = engine.ensure_layout(&dom, document);
        crate::engine::scroll_regions(tree).any(|r| r.contains(rustomium_layout::Point::new(x, y)))
    }

    /// Scrolls scroll container `node` to `(x, y)` (clamped); returns
    /// whether it moved (the browser's compositor scrolled it).
    pub(crate) fn scroll_element_to(&mut self, node: NodeId, x: f32, y: f32) -> bool {
        let Some((dom, document)) = self.dom() else {
            return false;
        };
        let moved = self
            .engine
            .borrow_mut()
            .scroll_element_to(&dom, document, node, x, y, None);
        drop(dom);
        if moved {
            self.dirty = true;
        }
        moved
    }

    /// Scrolls the innermost scroll container under the document point
    /// that contains `target` and can scroll by `(dx, dy)` (an
    /// `overflow: auto` box; not frames, see [`Document::scroll_frame_at`]).
    /// Returns the scrolled element (it gets a `scroll` event).
    pub(crate) fn scroll_box_at(
        &mut self,
        target: NodeId,
        x: f32,
        y: f32,
        dx: f32,
        dy: f32,
    ) -> Option<NodeId> {
        self.sync_frames();
        let (dom, document) = self.dom()?;
        let scrolled = self
            .engine
            .borrow_mut()
            .scroll_box_at(&dom, document, target, x, y, dx, dy);
        drop(dom);
        if scrolled.is_some() {
            self.dirty = true;
        }
        scrolled
    }

    /// Navigates the frame `frame` to `url` (a link inside it).
    /// The user followed the link at `node` (see
    /// [`rustomium_script::Page::follow_link`]): returns the URL to load in
    /// the tab, if any (`url` when the document has no script runtime).
    pub(crate) fn follow_link(
        &mut self,
        node: NodeId,
        frame: Option<NodeId>,
        url: &str,
    ) -> Option<String> {
        let out = self.with_page(|p| p.follow_link(node, frame));
        self.after_script();
        match out {
            Some(o) => o,
            None => Some(url.to_owned()),
        }
    }

    pub(crate) fn navigate_frame(&mut self, frame: NodeId, url: &str) {
        self.with_page(|p| p.navigate_frame(frame, url));
        self.after_script();
    }

    /// The frame named `name` (a link's `target`), if any.
    pub(crate) fn named_frame(&self, name: &str) -> Option<NodeId> {
        let (dom, _) = self.dom()?;
        self.frame_docs()
            .into_iter()
            .map(|(f, _)| f)
            .find(|&f| dom.get_attribute(f, "name") == Some(name))
    }

    /// Document coordinates of the top-level document turned into the
    /// coordinates of the document of `node` (page and client).
    pub(crate) fn local_point(&self, node: NodeId, x: f32, y: f32) -> ((f32, f32), (f32, f32)) {
        let Some((dom, document)) = self.dom() else {
            return ((x, y), (x, y));
        };
        let mut engine = self.engine.borrow_mut();
        let top_scroll = engine.scroll;
        if dom.contains(node) {
            let doc = dom.node_document(node);
            if doc != document
                && let Some((e, (ox, oy))) = engine.engine_for(doc)
            {
                let local = (x - ox, y - oy);
                return (local, (local.0 - e.scroll.0, local.1 - e.scroll.1));
            }
        }
        ((x, y), (x - top_scroll.0, y - top_scroll.1))
    }

    /// The link (`<a href>` / `<area href>`) containing `node`, resolved,
    /// with its `target`.
    pub(crate) fn link_for(&self, node: NodeId) -> Option<(String, String)> {
        let (dom, _) = self.dom()?;
        let dom = &*dom;
        if !dom.contains(node) {
            return None;
        }
        let link = std::iter::once(node)
            .chain(dom.ancestors(node))
            .find(|&n| {
                (is_html(dom, n, "a") || is_html(dom, n, "area")) && dom.has_attribute(n, "href")
            })?;
        let href = dom.get_attribute(link, "href")?;
        let target = dom.get_attribute(link, "target").unwrap_or("").to_owned();
        let url = self.base_of(dom, link).join(href.trim()).ok()?;
        if url.scheme().eq_ignore_ascii_case("javascript") {
            return None;
        }
        Some((url.href(), target))
    }

    /// Whether the link containing `node` runs a script (`javascript:`).
    pub(crate) fn is_script_link(&self, node: NodeId) -> bool {
        let Some((dom, _)) = self.dom() else {
            return false;
        };
        let dom = &*dom;
        dom.contains(node)
            && std::iter::once(node)
                .chain(dom.ancestors(node))
                .find(|&n| {
                    (is_html(dom, n, "a") || is_html(dom, n, "area"))
                        && dom.has_attribute(n, "href")
                })
                .and_then(|n| dom.get_attribute(n, "href"))
                .and_then(|href| Url::parse(href).ok())
                .is_some_and(|u| u.scheme() == "javascript")
    }

    /// The link (resolved `<a href>`/`<area href>`) at a document position.
    pub(crate) fn link_at(&self, x: f32, y: f32) -> Option<String> {
        let hit = {
            let (dom, _) = self.dom()?;
            let engine = self.engine.borrow();
            let tree = engine.last_layout()?;
            let hit = tree.hit_test(rustomium_layout::Point::new(x, y))?;
            if !dom.contains(hit.node) {
                return None;
            }
            hit.node
        };
        self.link_for(hit).map(|(url, _)| url)
    }

    /// The scroll position for the URL's fragment, if it names an element.
    pub(crate) fn fragment_offset(&self) -> Option<f32> {
        let fragment = self.url.fragment()?;
        let decoded = rustomium_url::percent::percent_decode(fragment.as_bytes());
        let name = String::from_utf8_lossy(&decoded).into_owned();
        let (dom, document) = self.dom()?;
        let dom = &*dom;
        let target = dom
            .descendants(document)
            .find(|&n| {
                dom.element(n)
                    .is_some_and(|e| e.attribute("id") == Some(name.as_str()))
            })
            .or_else(|| {
                dom.descendants(document).find(|&n| {
                    is_html(dom, n, "a") && dom.get_attribute(n, "name") == Some(name.as_str())
                })
            });
        match target {
            Some(n) => {
                let engine = self.engine.borrow();
                let tree = engine.last_layout()?;
                let y = tree.bounding_box(n)?.y;
                // The target's `scroll-margin` and the root's
                // `scroll-padding` (a fixed header) move the position
                // (CSS Scroll Snap 1 §4, §5).
                use rustomium_style::computed::StyleLookup;
                let styles = engine.styles();
                let margin = styles
                    .and_then(|s| s.element_styles(n))
                    .map_or(0.0, |s| s.primary.scroll.margin.top);
                let padding = dom
                    .document_element(document)
                    .and_then(|root| styles?.element_styles(root))
                    .map_or(0.0, |s| {
                        let (w, h) = (engine.viewport.width, engine.viewport.height);
                        s.primary.scroll.padding_px(w, h)[0]
                    });
                Some((y - margin - padding).max(0.0))
            }
            None if name.is_empty() || name.eq_ignore_ascii_case("top") => Some(0.0),
            None => None,
        }
    }
}

fn text_of_children(dom: &Dom, n: NodeId) -> String {
    dom.children(n)
        .filter_map(|c| match dom.data(c) {
            NodeData::Text(t) => Some(t.as_str()),
            _ => None,
        })
        .collect()
}

pub(crate) fn device(viewport: Viewport) -> Device {
    Device {
        viewport_width: viewport.width,
        viewport_height: viewport.height,
        device_pixel_ratio: viewport.scale,
        color_scheme: if viewport.dark {
            ColorScheme::Dark
        } else {
            ColorScheme::Light
        },
    }
}

/// Picks the image source of an `<img>` (its own `srcset`/`src`, or the
/// first matching `<source>` of a parent `<picture>`).
fn select_image(dom: &Dom, img: NodeId, media: &MediaContext) -> Option<srcset::Selected> {
    let dpr = media.device.device_pixel_ratio;
    if let Some(parent) = dom.parent_element(img)
        && is_html(dom, parent, "picture")
    {
        for source in dom.element_children(parent) {
            if source == img {
                break;
            }
            if !is_html(dom, source, "source") {
                continue;
            }
            let Some(set) = dom.get_attribute(source, "srcset") else {
                continue;
            };
            if let Some(t) = dom.get_attribute(source, "type")
                && !t.trim().is_empty()
                && !crate::image_decode::is_supported_mime_type(t)
            {
                continue;
            }
            if let Some(m) = dom.get_attribute(source, "media")
                && !MediaQueryList::parse_str(m).evaluate(media)
            {
                continue;
            }
            let candidates = srcset::parse_srcset(set);
            if candidates.is_empty() {
                continue;
            }
            let size = dom
                .get_attribute(source, "sizes")
                .map_or(media.device.viewport_width, |s| {
                    srcset::parse_sizes(s, media)
                });
            return srcset::select(&candidates, None, dpr, size);
        }
    }
    let candidates = dom
        .get_attribute(img, "srcset")
        .map(srcset::parse_srcset)
        .unwrap_or_default();
    let size = dom
        .get_attribute(img, "sizes")
        .map_or(media.device.viewport_width, |s| {
            srcset::parse_sizes(s, media)
        });
    srcset::select(&candidates, dom.get_attribute(img, "src"), dpr, size)
}

/// Frame documents' base URLs and resolved URLs during one discovery
/// pass (see [`Document::resolve_in_frame`]).
#[derive(Default)]
struct FrameUrls {
    bases: HashMap<NodeId, Url>,
    resolved: HashMap<NodeId, HashMap<String, Option<String>>>,
}

#[cfg(test)]
mod discovery_tests {
    use super::*;

    #[test]
    fn discovery_runs_only_for_changes_it_reads() {
        let mut dom = Dom::new();
        let document = rustomium_dom::parse_document(
            &mut dom,
            "<title>t</title><div id=a></div><img id=i src=x.png>",
            rustomium_dom::ParseOptions::default(),
        );
        let find = |dom: &Dom, id: &str| {
            dom.descendants(document)
                .find(|&n| {
                    dom.element(n)
                        .is_some_and(|e| e.attribute("id") == Some(id))
                })
                .expect("element")
        };
        let state = |dom: &Dom| (dom.version(), dom.html_image_count());
        let (a, img) = (find(&dom, "a"), find(&dom, "i"));
        // Styles and attributes of other elements, other elements inserted.
        let since = state(&dom);
        dom.set_attribute(a, "style", "transform: rotate(1deg)");
        let span = dom.create_html_element(document, "span");
        dom.append_child(a, span).expect("appended");
        assert!(!discovery_changes(&dom, since));
        // An image's style attribute alone (as the CSSOM writes it), or
        // set otherwise.
        let since = state(&dom);
        let e = dom.style_attribute_mut(img).expect("element");
        e.attributes
            .push(rustomium_dom::Attribute::new("style", "opacity: 0.5"));
        assert!(!discovery_changes(&dom, since));
        dom.set_attribute(img, "style", "opacity: 0.6");
        assert!(discovery_changes(&dom, since));
        // An image's source.
        let since = state(&dom);
        dom.set_attribute(img, "src", "y.png");
        assert!(discovery_changes(&dom, since));
        let since = state(&dom);
        let e = dom.style_attribute_mut(img).expect("element");
        if let Some(a) = e.attributes.iter_mut().find(|a| &*a.local_name == "style") {
            a.value = "opacity: 0.7".into();
        }
        dom.set_attribute(img, "src", "z.png");
        assert!(discovery_changes(&dom, since));
        // An image inside an inserted subtree, or created detached.
        let since = state(&dom);
        let div = dom.create_html_element(document, "div");
        let inner = dom.create_html_element(document, "img");
        dom.append_child(div, inner).expect("appended");
        dom.append_child(a, div).expect("appended");
        assert!(discovery_changes(&dom, since));
        let since = state(&dom);
        let _detached = dom.create_html_element(document, "img");
        assert!(discovery_changes(&dom, since));
        // The title's text.
        let since = state(&dom);
        let title = dom
            .descendants(document)
            .find(|&n| dom.is_html_element(n, "title"))
            .expect("title");
        let text = dom.first_child(title).expect("text");
        dom.replace_data(text, 0, 1, "new");
        assert!(discovery_changes(&dom, since));
        // An element removed that held nothing discovery reads.
        let since = state(&dom);
        dom.remove(span);
        assert!(!discovery_changes(&dom, since));
    }
}
