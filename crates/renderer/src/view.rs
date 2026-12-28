//! The renderer side of the script runtime's embedder interfaces: the
//! script fetch host ([`ScriptHost`]) and the layout / navigation /
//! network services ([`RendererView`]).
//!
//! Both are called synchronously from inside script execution, so they
//! never call back into the page: requests that need the renderer's loop
//! (fetches, navigations, scrolls) are queued in the [`Outbox`] and
//! processed after the script returns. Layout queries run on the shared
//! [`Engine`] right away (forcing a synchronous style + layout when stale).

use std::cell::RefCell;
use std::rc::Rc;
use std::time::{Duration, Instant};

use rustomium_dom::{Dom, NodeId};
use rustomium_net::NetClient;
use rustomium_script::{
    ElementMetrics, FetchId, FetchResponse, Host, NavigationRequest, NetRequest, NetResponse,
    ScriptOptions, ScrollSnap, ScrollStyle, ViewHost, ViewportInfo,
};
use rustomium_url::Url;

use crate::engine::Engine;

/// How long a user gesture allows `window.open`.
const ACTIVATION_DURATION: Duration = Duration::from_secs(5);

/// Requests from scripts, handled by the renderer after script execution.
#[derive(Debug, Default)]
pub(crate) struct Outbox {
    /// Script fetches (`<script src>`, module imports) with their CORS
    /// setting.
    pub(crate) scripts: Vec<ScriptFetch>,
    /// `fetch()` / XHR requests.
    pub(crate) net: Vec<(u64, NetRequest)>,
    /// Navigations, history traversals, popups and URL changes.
    pub(crate) navigations: Vec<NavigationRequest>,
    /// A scroll position set by the page (already applied to the engine).
    pub(crate) scroll: Option<(f32, f32)>,
    /// The page scrolled a scroll container (`element.scrollTop = …`):
    /// repaint.
    pub(crate) element_scrolled: bool,
    /// When the last user gesture (trusted click / key press) happened.
    pub(crate) activation: Option<Instant>,
    /// Validation messages to show (`reportValidity()`, blocked
    /// submissions).
    pub(crate) validity: Vec<(NodeId, String)>,
    /// A script registered a font (`FontFace`): restyle and relayout.
    pub(crate) fonts_changed: bool,
    /// `@font-face` rules a script wants loaded (their keys).
    pub(crate) font_loads: Vec<String>,
    /// Scripts' faces that load once text needs them (`None`: no more).
    pub(crate) font_watches: Vec<(u32, Option<rustomium_text::WebFontFace>)>,
    /// Frame documents to load (`<iframe src>`).
    pub(crate) frames: Vec<(FetchId, String, rustomium_script::FrameOptions)>,
    /// Text (and HTML) to put on the system clipboard.
    pub(crate) clipboard_write: Option<(String, Option<String>)>,
    /// `navigator.clipboard.write()` data for the browser.
    pub(crate) clipboard_items: Option<crate::protocol::ClipboardWrite>,
    /// `navigator.clipboard.readText()` requests.
    pub(crate) clipboard_reads: Vec<u64>,
    /// Calls through the host bridge (embedders).
    pub(crate) host_calls: Vec<rustomium_script::HostCall>,
    /// Console messages to forward to the embedder (`level`, text).
    pub(crate) console: Vec<(String, String)>,
    /// Requests for the browser (file chooser, permission prompts,
    /// fullscreen, printing, notifications).
    pub(crate) browser_requests: Vec<(u64, rustomium_bindings::browser::BrowserRequest)>,
    /// URLs the popup blocker stopped.
    pub(crate) popups_blocked: Vec<String>,
    /// Media elements' player commands (see `renderer/media.rs`).
    pub(crate) media: Vec<MediaOp>,
    /// The document has had a user gesture (sticky activation: the
    /// autoplay policy lets it play media with sound).
    pub(crate) sticky_activation: bool,
    /// Activation-triggering input events so far.
    pub(crate) activations: u64,
}

impl Outbox {
    /// Whether requests wait for the renderer's loader (scripts, frame
    /// documents, `fetch()` / XHR).
    pub(crate) fn has_fetches(&self) -> bool {
        !self.scripts.is_empty() || !self.net.is_empty() || !self.frames.is_empty()
    }
}

/// A script the page asked for.
#[derive(Debug)]
pub(crate) struct ScriptFetch {
    pub(crate) id: FetchId,
    pub(crate) url: String,
    /// The origin of the document that asks for it.
    pub(crate) origin: String,
    /// What it is.
    pub(crate) kind: rustomium_script::ModuleType,
    pub(crate) cors: rustomium_script::CorsSetting,
    /// Its integrity metadata (empty: none).
    pub(crate) integrity: String,
    /// What its redirects are checked against.
    pub(crate) csp: Option<Box<rustomium_bindings::csp::Guard>>,
}

/// A media element's request for its player.
#[derive(Debug)]
pub(crate) enum MediaOp {
    /// A command (element id, command, load parameters).
    Command(
        u64,
        rustomium_bindings::media::MediaCommand,
        rustomium_bindings::media::MediaLoadParams,
    ),
    /// The element is gone.
    Destroy(u64),
    /// An `AudioContext` needs an output (request id, format).
    AudioOutput(u64, rustomium_media::ring::pcm::PcmFormat),
    /// An `AudioContext`'s output is no longer needed.
    AudioOutputClosed(u64),
    /// A `decodeAudioData` file (request id, bytes).
    DecodeAudio(u64, Vec<u8>),
    /// A media element's audio goes to the page's Web Audio graph.
    Capture(u64),
    /// A sender command for the media process (WebRTC v3).
    Send(rustomium_media::protocol::RendererToMedia),
}

thread_local! {
    /// The permission store's decisions for this renderer's site
    /// (`ToRenderer::Permissions`): (origin, name, state).
    static PERMISSIONS: RefCell<Vec<(String, String, String)>> = const { RefCell::new(Vec::new()) };
}

thread_local! {
    /// The screen and browser window (`ToRenderer::Screen`).
    static SCREEN: std::cell::Cell<Option<crate::protocol::ScreenInfo>> =
        const { std::cell::Cell::new(None) };
}

/// Sets the screen and window this renderer's documents are shown in.
/// Returns whether the screen's size changed (the `device-*` media
/// features).
pub(crate) fn set_screen(info: crate::protocol::ScreenInfo) -> bool {
    SCREEN.with(|s| s.set(Some(info)));
    rustomium_style::media::set_screen_size(Some((info.width, info.height)))
}

/// The screen and window for the bindings ([`ViewHost::screen`]).
fn screen_info() -> Option<rustomium_bindings::ScreenInfo> {
    let s = SCREEN.with(std::cell::Cell::get)?;
    let rect = |x: f32, y: f32, w: f32, h: f32| rustomium_bindings::RectF {
        x: f64::from(x),
        y: f64::from(y),
        width: f64::from(w),
        height: f64::from(h),
    };
    Some(rustomium_bindings::ScreenInfo {
        screen: rect(s.x, s.y, s.width, s.height),
        avail: rect(s.avail_x, s.avail_y, s.avail_width, s.avail_height),
        color_depth: s.color_depth,
        window: rect(s.window_x, s.window_y, s.window_width, s.window_height),
        max_touch_points: s.max_touch_points,
    })
}

/// Replaces the permission decisions this renderer knows.
pub(crate) fn set_permissions(list: Vec<(String, String, String)>) {
    PERMISSIONS.with(|p| *p.borrow_mut() = list);
}

/// Permissions the store decides (the rest are denied: not implemented).
/// `autoplay` is never prompted for: the user allows it in site settings.
const PROMPTABLE: &[&str] = &[
    "notifications",
    "popups",
    "autoplay",
    "camera",
    "microphone",
    "clipboard-read",
    "geolocation",
    "idle-detection",
];

/// The state of permission `name` for `origin` in this renderer.
pub(crate) fn permission_state(
    origin: &str,
    name: &str,
) -> rustomium_bindings::browser::PermissionState {
    use rustomium_bindings::browser::PermissionState;
    // Writing to the clipboard is granted (as in Chrome); the page still
    // needs the focus or transient activation.
    if name == "clipboard-write" {
        return PermissionState::Granted;
    }
    if !PROMPTABLE.contains(&name) {
        return PermissionState::Denied;
    }
    // Opaque origins (`null#…`, sandboxed documents, `data:`) cannot hold
    // permissions.
    if !(origin.starts_with("https://") || origin.starts_with("http://")) {
        return PermissionState::Denied;
    }
    PERMISSIONS.with(|p| {
        p.borrow()
            .iter()
            .find(|(o, n, _)| o == origin && n == name)
            .map_or(PermissionState::Prompt, |(_, _, s)| {
                PermissionState::parse(s)
            })
    })
}

pub(crate) type SharedOutbox = Rc<RefCell<Outbox>>;

/// Whether a document at `document` may load the script at `url`.
fn script_allowed(document: &Url, url: &Url) -> bool {
    match url.scheme() {
        "http" | "https" => !(document.scheme() == "https" && url.scheme() == "http"),
        "data" => true,
        "file" => document.scheme() == "file",
        // Embedder schemes (`app://`): only from documents of that scheme.
        s if rustomium_net::is_custom_scheme(s) => document.scheme() == s,
        _ => false,
    }
}

/// The source of a `data:` script, decoded here: it needs no network, and
/// the network protocol caps URLs at 2 MiB, which the `data:` URL of a
/// large `Blob` (`URL.createObjectURL`) exceeds.
///
/// `None` also if it does not match its integrity metadata (if not empty).
fn data_script(url: &Url, integrity: &str) -> Option<String> {
    let d = rustomium_net::data_url::process(url)?;
    rustomium_bindings::integrity::matches(integrity, &d.body)
        .then(|| String::from_utf8_lossy(&d.body).into_owned())
}

/// The destination of a script, or of a JSON module.
pub(crate) fn script_destination(kind: rustomium_script::ModuleType) -> rustomium_net::Destination {
    match kind {
        rustomium_script::ModuleType::Json => rustomium_net::Destination::Json,
        rustomium_script::ModuleType::Text => rustomium_net::Destination::Text,
        rustomium_script::ModuleType::Script => rustomium_net::Destination::Script,
    }
}

/// Marks a step of a script fetch in the performance trace (requested by
/// the page, sent to the network, body received, delivered to the page).
pub(crate) fn script_trace(step: &'static str, id: FetchId, url: &str) {
    use rustomium_base::trace::{Arg, Category, instant, short};
    if rustomium_base::trace::enabled() {
        let mut args = vec![("id".into(), Arg::from(id.0))];
        if !url.is_empty() {
            args.push(("url".into(), Arg::from(short(url, 512))));
        }
        instant(Category::Loading, step, args);
    }
}

/// Fetches classic and module scripts through the renderer's loader.
#[derive(Debug)]
pub(crate) struct ScriptHost {
    pub(crate) outbox: SharedOutbox,
    pub(crate) document: Url,
    pub(crate) net: NetClient,
    /// See [`Host::take_timing`].
    pub(crate) timing: Option<Box<rustomium_base::load_timing::LoadTiming>>,
}

impl Host for ScriptHost {
    fn fetch(&mut self, url: &str, id: FetchId) -> FetchResponse {
        let origin = self.document.origin().ascii_serialization();
        self.fetch_script(
            url,
            id,
            ScriptOptions {
                origin: &origin,
                client: &self.document.href(),
                kind: rustomium_script::ModuleType::Script,
                cors: rustomium_script::CorsSetting::NoCors,
                integrity: "",
                csp: None,
            },
        )
    }

    fn fetch_script(
        &mut self,
        url: &str,
        id: FetchId,
        options: ScriptOptions<'_>,
    ) -> FetchResponse {
        let integrity = options.integrity;
        match Url::parse(url) {
            Ok(u) if u.scheme() == "data" => match data_script(&u, integrity) {
                Some(src) => FetchResponse::Ready(src),
                None => FetchResponse::Failed,
            },
            Ok(u) if script_allowed(&self.document, &u) => {
                script_trace("Script requested", id, &u.href());
                self.outbox.borrow_mut().scripts.push(ScriptFetch {
                    id,
                    url: u.href(),
                    origin: options.origin.to_owned(),
                    kind: options.kind,
                    cors: options.cors,
                    integrity: integrity.to_owned(),
                    csp: options.csp.map(|g| Box::new(g.clone())),
                });
                FetchResponse::Pending(id)
            }
            _ => FetchResponse::Failed,
        }
    }

    fn fetch_sync(&mut self, url: &str) -> Option<String> {
        let origin = self.document.origin().ascii_serialization();
        self.fetch_script_sync(
            url,
            ScriptOptions {
                origin: &origin,
                client: &self.document.href(),
                kind: rustomium_script::ModuleType::Script,
                cors: rustomium_script::CorsSetting::Anonymous,
                integrity: "",
                csp: None,
            },
        )
    }

    fn fetch_script_sync(&mut self, url: &str, options: ScriptOptions<'_>) -> Option<String> {
        let integrity = options.integrity;
        let u = Url::parse(url).ok()?;
        if u.scheme() == "data" {
            return data_script(&u, integrity);
        }
        if !script_allowed(&self.document, &u) {
            return None;
        }
        let request = match u.scheme() {
            "file" => crate::renderer::local_subresource_request(&self.document, &u)?,
            _ => {
                let mut r = rustomium_net::FetchRequest::get(u.href())
                    .with_destination(script_destination(options.kind));
                if matches!(self.document.scheme(), "http" | "https") {
                    r.origin = Some(options.origin.to_owned());
                }
                crate::document::with_cors(r, options.cors)
                    .with_integrity(integrity)
                    .with_csp(options.csp.map(|g| Box::new(g.clone())))
            }
        };
        let (url, started) = (request.url.clone(), rustomium_base::load_timing::unix_us());
        let mut fetched = crate::workers::fetch_sync(&self.net, options.client, request);
        self.timing = Some(crate::loader::timing_of(&url, started, &mut fetched));
        let response = fetched.ok()?;
        crate::loader::check_integrity(&response, integrity).ok()?;
        if options.kind == rustomium_script::ModuleType::Json && !crate::loader::is_json(&response)
        {
            return None;
        }
        // Module scripts are always UTF-8.
        response.ok().then(|| response.text())
    }

    fn take_timing(&mut self) -> Option<Box<rustomium_base::load_timing::LoadTiming>> {
        self.timing.take()
    }

    fn error_page(&self, url: &str) -> Option<String> {
        let why = rustomium_net::NetError::Blocked("the page's or the document's policy".into());
        Some(crate::pages::error_page(url, &why))
    }

    fn fetch_frame(&mut self, url: &str, id: FetchId) -> FetchResponse {
        self.fetch_frame_with(url, id, rustomium_script::FrameOptions::default())
    }

    fn fetch_frame_with(
        &mut self,
        url: &str,
        id: FetchId,
        options: rustomium_script::FrameOptions,
    ) -> FetchResponse {
        // Loaded asynchronously by the renderer's loader (see
        // `Loader::fetch_frame`); frames share this renderer for now.
        match Url::parse(url) {
            Ok(u) if script_allowed(&self.document, &u) => {
                self.outbox
                    .borrow_mut()
                    .frames
                    .push((id, u.href(), options));
                FetchResponse::Pending(id)
            }
            _ => FetchResponse::Failed,
        }
    }
}

/// Layout queries, scrolling, navigation and networking for scripts.
#[derive(Debug)]
pub(crate) struct RendererView {
    pub(crate) engine: Rc<RefCell<Engine>>,
    pub(crate) outbox: SharedOutbox,
    pub(crate) net: NetClient,
    pub(crate) document: Url,
}

impl RendererView {
    /// Whether scripts of a document at `url` (in this page) may use
    /// cookies: only documents of the top-level document's site; third-party
    /// frames get none, as their requests carry none (NET-004). The network
    /// service enforces the renderer's site lock on its side regardless.
    fn cookies_allowed(&self, url: &str) -> bool {
        let Ok(u) = Url::parse(url) else {
            return false;
        };
        matches!(u.scheme(), "http" | "https")
            && u.origin().site().is_some()
            && u.origin().site() == self.document.origin().site()
    }
}

impl ViewHost for RendererView {
    fn webgl_transport(&self) -> Option<std::rc::Rc<dyn rustomium_webgl::context::Transport>> {
        crate::webgl::transport()
    }

    // `document.cookie` reads are synchronous calls to the network service
    // (which owns the jar and enforces the site lock); writes are posted
    // and ordered before any later read or fetch on the same connection.
    fn cookies(&self, url: &str) -> Vec<rustomium_script::CookieInfo> {
        if !self.cookies_allowed(url) {
            return Vec::new();
        }
        self.net
            .script_cookies(url)
            .into_iter()
            .map(|c| rustomium_script::CookieInfo {
                name: c.name,
                value: c.value,
                domain: c.domain,
                path: c.path,
                expires_ms: c.expires_ms,
                secure: c.secure,
                same_site: c.same_site,
                partitioned: c.partitioned,
            })
            .collect()
    }

    fn set_cookie(&self, url: &str, cookie: &str) {
        if self.cookies_allowed(url) {
            self.net.set_script_cookie(url, cookie);
        }
    }

    fn host_call(&self, call: rustomium_script::HostCall) -> bool {
        // The renderer forwards; the embedder decides (by the document's
        // origin) and answers later.
        self.outbox.borrow_mut().host_calls.push(call);
        true
    }

    fn viewport(&self) -> ViewportInfo {
        let v = self.engine.borrow().viewport;
        ViewportInfo {
            width: f64::from(v.width),
            height: f64::from(v.height),
            device_pixel_ratio: f64::from(v.scale),
            dark: v.dark,
        }
    }

    fn screen(&self) -> Option<rustomium_bindings::ScreenInfo> {
        screen_info()
    }

    fn pointer_state(&self) -> (Option<NodeId>, Option<NodeId>) {
        let s = self.engine.borrow().element_state;
        (s.hover, s.active)
    }

    fn scroll_offset(&self) -> (f64, f64) {
        let (x, y) = self.engine.borrow().scroll;
        (f64::from(x), f64::from(y))
    }

    fn scroll_to(&self, dom: &Dom, document: NodeId, x: f64, y: f64, snap: ScrollSnap) {
        let mut engine = self.engine.borrow_mut();
        let pos = engine.document_scroll_target(dom, document, x as f32, y as f32, snap);
        if pos != engine.scroll {
            engine.scroll = pos;
            self.outbox.borrow_mut().scroll = Some(pos);
        }
    }

    fn scroll_element(
        &self,
        dom: &Dom,
        document: NodeId,
        node: NodeId,
        x: f64,
        y: f64,
        snap: ScrollSnap,
    ) {
        if self.engine.borrow_mut().scroll_element_to(
            dom,
            document,
            node,
            x as f32,
            y as f32,
            crate::snap::intent(snap),
        ) {
            self.outbox.borrow_mut().element_scrolled = true;
        }
    }

    fn snap_position(
        &self,
        dom: &Dom,
        document: NodeId,
        node: Option<NodeId>,
        x: f64,
        y: f64,
        snap: ScrollSnap,
    ) -> (f64, f64) {
        crate::snap::snap_position(&self.engine, dom, document, node, x, y, snap)
    }

    fn scroll_style(&self, dom: &Dom, document: NodeId, node: NodeId) -> Option<ScrollStyle> {
        self.engine.borrow_mut().scroll_style(dom, document, node)
    }

    fn document_size(&self, dom: &Dom, document: NodeId) -> (f64, f64) {
        let s = self.engine.borrow_mut().document_size(dom, document);
        (f64::from(s.width), f64::from(s.height))
    }

    fn css_animations(
        &self,
        dom: &Dom,
        document: NodeId,
    ) -> Vec<rustomium_bindings::animations::CssAnimationInfo> {
        self.engine.borrow_mut().css_animations(dom, document)
    }

    fn css_animation_times(
        &self,
        dom: &Dom,
        document: NodeId,
        uid: u64,
    ) -> Option<(Option<f64>, Option<f64>, bool)> {
        self.engine
            .borrow_mut()
            .css_animation_times(dom, document, uid)
    }

    fn css_keyframes(
        &self,
        dom: &Dom,
        document: NodeId,
        uid: u64,
    ) -> Vec<rustomium_bindings::animations::CssKeyframeInfo> {
        self.engine.borrow_mut().css_keyframes(dom, document, uid)
    }

    fn control_css_animation(
        &self,
        dom: &Dom,
        document: NodeId,
        uid: u64,
        control: rustomium_style::timeline::Control,
        silent: bool,
    ) {
        self.engine
            .borrow_mut()
            .control_css_animation(dom, document, uid, control, silent);
    }

    fn set_script_animation(&self, spec: rustomium_bindings::compat::ScriptAnimationSpec) {
        // The element's computed style changes now: a getComputedStyle()
        // right after animate() or setKeyframes() sees the effect.
        if let Ok(mut engine) = self.engine.try_borrow_mut() {
            let mut timeline = engine.timeline.borrow_mut();
            let anim = crate::animations::script_animation(&spec);
            timeline.set_script_animation(anim);
            drop(timeline);
            engine.restyle_elements([spec.target]);
        } else if let Ok(engine) = self.engine.try_borrow() {
            let mut timeline = engine.timeline.borrow_mut();
            let anim = crate::animations::script_animation(&spec);
            timeline.set_script_animation(anim);
        }
    }

    fn remove_script_animation(&self, id: u64) {
        if let Ok(mut engine) = self.engine.try_borrow_mut() {
            engine.timeline.borrow_mut().remove_script_animation(id);
            engine.invalidate_style();
        } else if let Ok(engine) = self.engine.try_borrow() {
            engine.timeline.borrow_mut().remove_script_animation(id);
        }
    }

    fn image_status(&self, node: NodeId) -> Option<(bool, f64, f64)> {
        let engine = self.engine.borrow();
        if let Some((_, size)) = engine.images.get(&node) {
            return Some((true, f64::from(size.width), f64::from(size.height)));
        }
        if engine.ratio_only.contains_key(&node) {
            return Some((true, 0.0, 0.0));
        }
        engine
            .broken_images
            .contains(&node)
            .then_some((false, 0.0, 0.0))
    }

    fn image_loading(&self, node: NodeId) -> bool {
        // (Asked during garbage collections: busy means unsure.)
        let Ok(engine) = self.engine.try_borrow() else {
            return true;
        };
        // (One whose source changed waits for its new image even while
        // the state of the earlier one is kept.)
        engine.fetching_images.contains(&node)
            || !(engine.images.contains_key(&node)
                || engine.ratio_only.contains_key(&node)
                || engine.broken_images.contains(&node)
                || engine.unloaded_images.contains(&node))
    }

    fn image_sources_seen(&self) -> Option<u64> {
        // (Busy: none for certain.)
        Some(self.engine.try_borrow().map_or(0, |e| e.sources_seen))
    }

    fn image_data(&self, node: NodeId) -> Option<rustomium_gfx::Image> {
        let engine = self.engine.try_borrow().ok()?;
        engine.images.get(&node).map(|(i, _)| i.clone())
    }

    fn image_origin_clean(&self, node: NodeId) -> bool {
        self.engine
            .try_borrow()
            .map_or(true, |e| !e.unclean_images.contains(&node))
    }

    fn font_context(&self) -> Option<Rc<RefCell<rustomium_text::FontContext>>> {
        let engine = self.engine.try_borrow().ok()?;
        Some(engine.fonts.clone())
    }

    fn element_metrics(&self, dom: &Dom, document: NodeId, node: NodeId) -> Option<ElementMetrics> {
        self.engine.borrow_mut().metrics(dom, document, node)
    }

    fn element_geometry(
        &self,
        dom: &Dom,
        document: NodeId,
        node: NodeId,
        query: rustomium_script::GeometryQuery,
    ) -> Option<rustomium_script::Geometry> {
        self.engine
            .borrow_mut()
            .geometry(dom, document, node, query)
    }

    fn svg_geometry(
        &self,
        dom: &Dom,
        document: NodeId,
        node: NodeId,
    ) -> Option<rustomium_script::SvgGeometry> {
        self.engine.borrow_mut().svg_geometry(dom, document, node)
    }

    fn intersections(
        &self,
        dom: &Dom,
        document: NodeId,
        query: &rustomium_bindings::view::IntersectionQuery,
    ) -> Vec<rustomium_bindings::view::IntersectionGeometry> {
        self.engine.borrow_mut().intersections(dom, document, query)
    }

    fn begin_observation(&self, dom: &Dom, document: NodeId, nodes: &[NodeId]) {
        self.engine
            .borrow_mut()
            .begin_observation(dom, document, nodes);
    }

    fn end_observation(&self) {
        self.engine.borrow_mut().end_observation();
    }

    fn box_sizes(
        &self,
        dom: &Dom,
        document: NodeId,
        nodes: &[NodeId],
    ) -> Vec<Option<rustomium_bindings::view::BoxSizes>> {
        self.engine.borrow_mut().box_sizes(dom, document, nodes)
    }

    fn painted(
        &self,
        dom: &Dom,
        document: NodeId,
        key: u64,
        content: bool,
    ) -> Option<rustomium_bindings::view::PaintedFrame> {
        self.engine
            .borrow_mut()
            .painted(dom, document, key, content, false)
    }

    fn hit_test(&self, dom: &Dom, document: NodeId, x: f64, y: f64) -> Option<NodeId> {
        self.engine
            .borrow_mut()
            .hit_test(dom, document, x as f32, y as f32)
    }

    fn computed_style(
        &self,
        dom: &Dom,
        document: NodeId,
        node: NodeId,
        pseudo: Option<&str>,
    ) -> Vec<(String, String)> {
        self.engine
            .borrow_mut()
            .computed_style(dom, document, node, pseudo)
    }

    fn computed_values(&self, dom: &Dom, document: NodeId, node: NodeId) -> Vec<(String, String)> {
        self.engine
            .borrow_mut()
            .computed_values(dom, document, node)
    }

    fn computed_style_without_layout(
        &self,
        dom: &Dom,
        document: NodeId,
        node: NodeId,
        pseudo: Option<&str>,
    ) -> Vec<(String, String)> {
        self.engine
            .borrow_mut()
            .computed_style_with(dom, document, node, pseudo, false, true)
    }

    fn computed_style_property(
        &self,
        dom: &Dom,
        document: NodeId,
        node: NodeId,
        pseudo: Option<&str>,
        name: &str,
        layout: bool,
    ) -> Option<String> {
        self.engine
            .borrow_mut()
            .computed_style_property(dom, document, node, pseudo, name, layout)
    }

    fn navigate(&self, request: NavigationRequest) {
        self.outbox.borrow_mut().navigations.push(request);
    }

    fn net_request(&self, id: u64, request: NetRequest) -> bool {
        self.outbox.borrow_mut().net.push((id, request));
        true
    }

    fn websocket_connect(
        &self,
        request: rustomium_bindings::websocket::SocketRequest,
        sink: rustomium_bindings::websocket::SocketSink,
    ) -> Result<Box<dyn rustomium_bindings::websocket::SocketHandle>, String> {
        crate::websocket::connect(&self.net, request, sink)
    }

    fn net_stream(
        &self,
        request: NetRequest,
        options: rustomium_bindings::netstream::StreamOptions,
        sink: rustomium_bindings::netstream::StreamSink,
    ) -> Option<Result<Box<dyn rustomium_bindings::netstream::StreamHandle>, String>> {
        // The page's request policy is that of its document, as for
        // `fetch()` (see `Renderer::flush_outbox`).
        Some(crate::netstream::start(
            &self.net,
            &self.document,
            &request,
            options,
            sink,
            true,
        ))
    }

    fn rtc_open(
        &self,
        certificate: bool,
        sink: rustomium_bindings::webrtc::RtcSink,
    ) -> Result<Box<dyn rustomium_bindings::webrtc::RtcPort>, String> {
        Ok(crate::webrtc::open(&self.net, certificate, sink))
    }

    fn net_request_sync(&self, request: NetRequest) -> Result<NetResponse, String> {
        let prepared = crate::netapi::prepare(&self.document, &request)?;
        if let Some(r) = crate::netapi::data_response(&prepared) {
            return r;
        }
        let response = self
            .net
            .fetch(prepared.request.clone())
            .map_err(|e| e.to_string())?;
        crate::netapi::finish(&prepared, response)
    }

    fn consume_user_activation(&self) -> bool {
        let mut outbox = self.outbox.borrow_mut();
        let active = outbox
            .activation
            .is_some_and(|t| t.elapsed() < ACTIVATION_DURATION);
        outbox.activation = None;
        active
    }

    fn has_sticky_activation(&self) -> bool {
        self.outbox.borrow().sticky_activation
    }

    fn user_activations(&self) -> u64 {
        self.outbox.borrow().activations
    }

    fn has_user_activation(&self) -> bool {
        self.outbox
            .borrow()
            .activation
            .is_some_and(|t| t.elapsed() < ACTIVATION_DURATION)
    }

    fn caret_position(&self, dom: &Dom, document: NodeId, x: f64, y: f64) -> Option<(NodeId, u32)> {
        let p = self
            .engine
            .borrow_mut()
            .caret_position(dom, document, x as f32, y as f32)?;
        Some((p.node, p.offset))
    }

    fn range_rects(
        &self,
        dom: &Dom,
        document: NodeId,
        range: &rustomium_dom::RangeBounds,
    ) -> Vec<rustomium_script::RectF> {
        self.engine
            .borrow_mut()
            .range_rects(dom, document, range)
            .into_iter()
            .map(|r| rustomium_script::RectF {
                x: f64::from(r.x),
                y: f64::from(r.y),
                width: f64::from(r.width),
                height: f64::from(r.height),
            })
            .collect()
    }

    fn inner_text(&self, dom: &Dom, document: NodeId, node: NodeId) -> Option<String> {
        self.engine.borrow_mut().inner_text(dom, document, node)
    }

    fn timeline_progress(
        &self,
        dom: &Dom,
        document: NodeId,
        timeline: rustomium_style::timeline::TimelineSource,
    ) -> Option<rustomium_style::scroll_timeline::Progress> {
        self.engine
            .borrow_mut()
            .timeline_progress(dom, document, timeline)
    }

    fn nearest_scroller(&self, dom: &Dom, document: NodeId, node: NodeId) -> Option<NodeId> {
        self.engine
            .borrow_mut()
            .nearest_scroller(dom, document, node)
    }

    fn selection_text(&self, dom: &Dom, document: NodeId) -> Option<String> {
        self.engine.borrow_mut().selection_text(dom, document)
    }

    fn frames_changed(&self, frames: Vec<(NodeId, NodeId)>) {
        let mut engine = self.engine.borrow_mut();
        if engine.frame_docs != frames {
            engine.frame_docs = frames;
            // Frame documents are laid out (and styled) by their own
            // engines; this document only relays out.
            engine.invalidate_frames();
        }
    }

    fn write_clipboard(&self, text: &str, html: Option<&str>) -> bool {
        if text.len() > crate::protocol::MAX_CLIPBOARD_LEN {
            return false;
        }
        let mut out = self.outbox.borrow_mut();
        out.clipboard_items = None;
        out.clipboard_write = Some((text.to_owned(), html.map(str::to_owned)));
        true
    }

    fn write_clipboard_items(&self, data: rustomium_bindings::editing::ClipboardWrite) -> bool {
        let w = crate::protocol::ClipboardWrite {
            text: data.text,
            html: data.html,
            image: data
                .image
                .map(|(width, height, rgba)| crate::protocol::ClipboardImage {
                    width,
                    height,
                    rgba,
                }),
            custom: data.custom,
        };
        // Checked like the browser will (sizes, custom format names).
        if w.check().is_err() {
            return false;
        }
        let mut out = self.outbox.borrow_mut();
        // A newer write replaces a copy not yet sent, and the other way.
        out.clipboard_write = None;
        out.clipboard_items = Some(w);
        true
    }

    fn read_clipboard(&self, id: u64) -> bool {
        self.outbox.borrow_mut().clipboard_reads.push(id);
        true
    }

    fn browser_request(
        &self,
        id: u64,
        request: rustomium_bindings::browser::BrowserRequest,
    ) -> bool {
        self.outbox
            .borrow_mut()
            .browser_requests
            .push((id, request));
        true
    }

    fn permission_state(
        &self,
        origin: &str,
        name: &str,
    ) -> rustomium_bindings::browser::PermissionState {
        permission_state(origin, name)
    }

    fn media_command(
        &self,
        element: u64,
        command: rustomium_bindings::media::MediaCommand,
        params: rustomium_bindings::media::MediaLoadParams,
    ) -> bool {
        self.outbox
            .borrow_mut()
            .media
            .push(MediaOp::Command(element, command, params));
        true
    }

    fn media_destroy(&self, element: u64) {
        self.outbox
            .borrow_mut()
            .media
            .push(MediaOp::Destroy(element));
    }

    fn media_send(&self, command: rustomium_media::protocol::RendererToMedia) -> bool {
        self.outbox.borrow_mut().media.push(MediaOp::Send(command));
        true
    }

    fn media_grab_frame(
        &self,
        element: u64,
        request: u64,
        timeout: std::time::Duration,
    ) -> Option<(u64, Option<rustomium_media::protocol::GrabbedFrame>)> {
        crate::renderer::grab_frame_blocking(element, request, timeout)
    }

    fn webaudio_output(
        &self,
        sample_rate: u32,
        channels: u32,
        done: rustomium_bindings::webaudio::OutputDone,
    ) -> u64 {
        let request = crate::renderer::register_audio_output(done);
        let format = rustomium_media::ring::pcm::PcmFormat {
            sample_rate,
            channels,
        };
        self.outbox
            .borrow_mut()
            .media
            .push(MediaOp::AudioOutput(request, format));
        request
    }

    fn webaudio_capture(&self, element: u64, sink: rustomium_bindings::webaudio::CaptureSink) {
        crate::renderer::register_capture(element, sink);
        self.outbox
            .borrow_mut()
            .media
            .push(MediaOp::Capture(element));
    }

    fn webaudio_output_closed(&self, id: u64) {
        self.outbox
            .borrow_mut()
            .media
            .push(MediaOp::AudioOutputClosed(id));
    }

    fn webaudio_decode(
        &self,
        bytes: Vec<u8>,
        done: rustomium_bindings::webaudio::DecodeDone,
    ) -> Result<(), rustomium_bindings::webaudio::DecodeDone> {
        let request = crate::renderer::register_decode(done)?;
        self.outbox
            .borrow_mut()
            .media
            .push(MediaOp::DecodeAudio(request, bytes));
        Ok(())
    }

    fn media_jobs(&self) -> Option<std::sync::Arc<dyn rustomium_bindings::mediajobs::MediaJobs>> {
        let jobs: std::sync::Arc<dyn rustomium_bindings::mediajobs::MediaJobs> =
            crate::renderer::job_broker()?;
        Some(jobs)
    }

    fn autoplay_allowed(&self, origin: &str) -> bool {
        crate::renderer::autoplay_unrestricted()
            || self.outbox.borrow().sticky_activation
            || permission_state(origin, "autoplay")
                == rustomium_bindings::browser::PermissionState::Granted
    }

    fn tells_visible_videos(&self) -> bool {
        true
    }

    fn popup_blocked(&self, url: &str) {
        let mut outbox = self.outbox.borrow_mut();
        // A page looping over `window.open()` reports a few.
        if outbox.popups_blocked.len() < 8 {
            outbox.popups_blocked.push(url.to_owned());
        }
    }

    fn report_validity(&self, element: NodeId, message: &str) {
        self.outbox
            .borrow_mut()
            .validity
            .push((element, message.to_owned()));
    }

    fn frame_size(&self, dom: &Dom, document: NodeId, frame: NodeId) -> Option<(f64, f64)> {
        let r = self
            .engine
            .borrow_mut()
            .frame_content_box(dom, document, frame)?;
        Some((f64::from(r.width), f64::from(r.height)))
    }

    fn fonts_changed(&self) {
        // Computed values do not depend on font metrics; layout does.
        self.engine.borrow_mut().invalidate_fonts();
        self.outbox.borrow_mut().fonts_changed = true;
    }

    fn font_faces(
        &self,
        dom: &Dom,
        document: NodeId,
    ) -> Vec<rustomium_style::stylesheet::FontFaceRule> {
        self.engine.borrow_mut().font_faces(dom, document)
    }

    fn load_font_face(&self, document: NodeId, key: &str) -> bool {
        // (Only the page's own rules are loaded here, not its frames'.)
        if self
            .engine
            .borrow()
            .frame_docs
            .iter()
            .any(|&(_, d)| d == document)
        {
            return false;
        }
        self.outbox.borrow_mut().font_loads.push(key.to_owned());
        true
    }

    fn watch_font(&self, number: u32, face: Option<rustomium_text::WebFontFace>) {
        self.outbox.borrow_mut().font_watches.push((number, face));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn data_scripts_longer_than_the_ipc_url_limit_decode_locally() {
        let body = format!("var x = 1; /*{}*/", "a".repeat(3 << 20));
        let url = format!("data:text/javascript,{body}");
        assert!(url.len() > rustomium_net::protocol::MAX_URL_LENGTH);
        let u = Url::parse(&url).expect("parses");
        assert_eq!(data_script(&u, "").as_deref(), Some(body.as_str()));
        let b64 = Url::parse("data:text/javascript;base64,dmFyIHkgPSAyOw==").expect("parses");
        assert_eq!(data_script(&b64, "").as_deref(), Some("var y = 2;"));
    }
}
