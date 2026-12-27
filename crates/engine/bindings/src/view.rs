//! Embedder services for scripts: layout queries (CSSOM View), scrolling,
//! navigation, networking (`fetch()` / `XMLHttpRequest`) and focus.
//!
//! The embedder (the renderer) implements [`ViewHost`] and installs it with
//! [`set_view_host`]. Most of the script-facing API surface is written in
//! JavaScript ([`PRELUDE`], run in every window realm when it is set up)
//! on top of a small object of native functions (`N` in the prelude) that
//! call the host. Without a host every query answers as for a 0×0 viewport
//! with nothing rendered, and network requests fail.
//!
//! The host is called with the DOM borrowed (`&Dom`); it must not call back
//! into the page.

use std::rc::Rc;

use oxide_js::vm::object::{ArrayBufferData, ObjectKind};
use oxide_js::vm::shape::attrs;
use oxide_js::vm::{CallCtx, JsResult, ObjRef, PropertyKey, Value, Vm};
use rustomium_dom::{Dom, NodeId};

use crate::state::env;

/// Size and scale of the viewport.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct ViewportInfo {
    /// Width in CSS px.
    pub width: f64,
    /// Height in CSS px.
    pub height: f64,
    /// Device pixels per CSS px.
    pub device_pixel_ratio: f64,
    /// Whether the user prefers a dark colour scheme.
    pub dark: bool,
}

/// The screen and the browser window (CSS px; desktop coordinates for
/// positions): `window.screen`, `outerWidth`, `screenX`, … (see
/// [`ViewHost::screen`]).
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct ScreenInfo {
    /// The screen's rectangle.
    pub screen: RectF,
    /// The work area (`availLeft`, `availTop`, `availWidth`, `availHeight`).
    pub avail: RectF,
    /// Bits per pixel.
    pub color_depth: u8,
    /// The browser window's outer rectangle.
    pub window: RectF,
    /// Simultaneous touch contacts the device supports (0: no touch).
    pub max_touch_points: u8,
}

/// A rectangle in CSS px.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct RectF {
    /// Left.
    pub x: f64,
    /// Top.
    pub y: f64,
    /// Width.
    pub width: f64,
    /// Height.
    pub height: f64,
}

/// Layout information about one element (document coordinates).
#[derive(Debug, Clone, PartialEq, Default)]
pub struct ElementMetrics {
    /// Border boxes of all its fragments, in document coordinates.
    pub border_boxes: Vec<RectF>,
    /// [`ElementMetrics::border_boxes`] with CSS transforms applied
    /// (bounding boxes, as `getBoundingClientRect()` and
    /// `getClientRects()` report them); `None` when not transformed.
    pub client_boxes: Option<Vec<RectF>>,
    /// Border widths of the first fragment: top, right, bottom, left.
    pub border_widths: [f64; 4],
    /// Padding box of the first fragment.
    pub padding_box: Option<RectF>,
    /// Size of the scrollable overflow measured from the padding box
    /// origin (at least the padding box size).
    pub scroll_size: (f64, f64),
    /// The scroll offset of a scroll container (`scrollLeft`, `scrollTop`).
    pub scroll_offset: (f64, f64),
    /// The `offsetParent` (CSSOM View), if any.
    pub offset_parent: Option<NodeId>,
    /// Whether the element is a `position: fixed` box placed in the
    /// viewport (its boxes are at the document scroll offset, like every
    /// other box's; `offsetTop` / `offsetLeft` are viewport-relative).
    pub fixed: bool,
    /// Whether the element generates inline boxes (no client area).
    pub inline: bool,
    /// The element's effective zoom (CSS Viewport §4; 0 means 1): the
    /// attributes other than the client rects are in its unzoomed CSS px.
    pub zoom: f64,
}

/// Where an element inside an inline `<svg>` is ([`ViewHost::svg_geometry`]).
#[derive(Debug, Clone, PartialEq, Default)]
pub struct SvgGeometry {
    /// Its object bounding box in its user space (x, y, width, height);
    /// `None` if it has none.
    pub bbox: Option<[f64; 4]>,
    /// The effective CSS zoom.
    pub zoom: f64,
    /// Its user space to the coordinate system of the nearest viewport
    /// element (`getCTM()`).
    pub to_viewport: [f64; 6],
    /// Its user space to document coordinates, CSS transforms applied.
    pub to_document: [f64; 6],
    /// The characters of a text content element.
    pub text: Option<Rc<SvgTextGeometry>>,
    /// Whether it is drawn there (else, the box is what it would be).
    pub rendered: bool,
}

impl SvgGeometry {
    /// The bounding box in document coordinates, as
    /// `getBoundingClientRect()` reports it.
    pub fn document_box(&self) -> Option<RectF> {
        let [x, y, w, h] = self.bbox?;
        let [a, b, c, d, e, f] = self.to_document;
        let xs = [(x, y), (x + w, y), (x, y + h), (x + w, y + h)]
            .map(|(x, y)| (a * x + c * y + e, b * x + d * y + f));
        let min = |g: fn(&(f64, f64)) -> f64| xs.iter().map(g).fold(f64::INFINITY, f64::min);
        let max = |g: fn(&(f64, f64)) -> f64| xs.iter().map(g).fold(f64::NEG_INFINITY, f64::max);
        let (x0, y0) = (min(|p| p.0), min(|p| p.1));
        Some(RectF {
            x: x0,
            y: y0,
            width: max(|p| p.0) - x0,
            height: max(|p| p.1) - y0,
        })
    }
}

/// The characters of an SVG text content element.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct SvgTextGeometry {
    /// Its computed text length.
    pub length: f64,
    /// Per UTF-16 code unit: the start and end positions (x, y, x, y),
    /// the width of its glyph cell, its top relative to the start, its
    /// height, its rotation in degrees, and its advance (0 for the second
    /// unit of a surrogate pair).
    pub chars: Vec<[f64; 9]>,
}

/// How a script's scroll snaps (CSS Scroll Snap 1 §6.2).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScrollSnap {
    /// Not at all (a step of a smooth scroll, whose end was snapped).
    None,
    /// To the snap position closest to the end (`scrollTo()`,
    /// `scrollTop = …`, `scrollIntoView()`).
    End,
    /// Past the start in the scroll's direction, stopping at
    /// `scroll-snap-stop: always` areas (`scrollBy()`).
    Directional,
}

impl ScrollSnap {
    /// The mode numbered `code` by the scripts (0, 1, 2).
    pub fn from_code(code: f64) -> ScrollSnap {
        match code as i32 {
            1 => ScrollSnap::End,
            2 => ScrollSnap::Directional,
            _ => ScrollSnap::None,
        }
    }
}

/// The scrolling values of an element (see [`ViewHost::scroll_style`]).
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct ScrollStyle {
    /// `scroll-padding` (top, right, bottom, left), in px.
    pub padding: [f64; 4],
    /// `scroll-margin` (top, right, bottom, left), in px.
    pub margin: [f64; 4],
    /// `scroll-behavior: smooth`.
    pub smooth: bool,
    /// Whether it is a scroll container.
    pub container: bool,
}

/// One piece of an element's geometry: what a CSSOM View attribute needs
/// from the layout, so that reading `offsetWidth` does not compute (and
/// hand to the script) everything [`ElementMetrics`] holds. See
/// [`ViewHost::element_geometry`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GeometryQuery {
    /// The bounding box of the client boxes (`getBoundingClientRect()`):
    /// x, y, width, height in document coordinates.
    ClientBounds,
    /// The bounding box of the border boxes (`offsetWidth`,
    /// `offsetHeight`): x, y, width, height.
    BorderBounds,
    /// The client area (`clientTop`, `clientLeft`, `clientWidth`,
    /// `clientHeight`): top and left border widths, width and height of
    /// the padding box. Nothing for inline boxes.
    ClientBox,
    /// The scrollable overflow (`scrollWidth`, `scrollHeight`): width and
    /// height. Nothing for inline boxes.
    ScrollSize,
    /// The scroll offset (`scrollLeft`, `scrollTop`): x and y. Nothing
    /// for inline boxes.
    ScrollOffset,
    /// The first border box's origin (x, y) with
    /// [`Geometry::offset_parent`] and [`Geometry::fixed`] (`offsetTop`,
    /// `offsetLeft`, `offsetParent`).
    Offset,
    /// The origin of the first box's padding box (x, y): where the
    /// `offsetTop` / `offsetLeft` of the boxes it is the `offsetParent`
    /// of are measured from.
    PaddingOrigin,
}

impl GeometryQuery {
    /// Every query, in the scripts' numbering.
    pub const ALL: [GeometryQuery; 7] = [
        GeometryQuery::ClientBounds,
        GeometryQuery::BorderBounds,
        GeometryQuery::ClientBox,
        GeometryQuery::ScrollSize,
        GeometryQuery::ScrollOffset,
        GeometryQuery::Offset,
        GeometryQuery::PaddingOrigin,
    ];

    /// The query numbered `code` (its index in [`GeometryQuery::ALL`]).
    pub fn from_code(code: u32) -> Option<GeometryQuery> {
        GeometryQuery::ALL.get(code as usize).copied()
    }
}

/// The answer to a [`GeometryQuery`].
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct Geometry {
    /// The numbers the query asks for, in its order (the rest are zero).
    pub values: [f64; 4],
    /// [`ElementMetrics::offset_parent`] ([`GeometryQuery::Offset`] only).
    pub offset_parent: Option<NodeId>,
    /// [`ElementMetrics::fixed`] ([`GeometryQuery::Offset`] only).
    pub fixed: bool,
}

impl Geometry {
    /// Makes the answer to `query`, measured in layout px, one in the
    /// unzoomed CSS px of an element of effective `zoom`: the sizes and
    /// offsets are divided by it, except the client rects (zoomed) and
    /// the box origins `offsetTop` / `offsetLeft` subtract from each other
    /// (for [`GeometryQuery::Offset`] the zoom goes in the third value).
    pub fn apply_zoom(&mut self, query: GeometryQuery, zoom: f64) {
        let zoom = if zoom > 0.0 && zoom.is_finite() {
            zoom
        } else {
            1.0
        };
        match query {
            GeometryQuery::ClientBounds | GeometryQuery::PaddingOrigin => {}
            GeometryQuery::Offset => self.values[2] = zoom,
            _ => {
                if zoom != 1.0 {
                    for v in &mut self.values {
                        *v /= zoom;
                    }
                }
            }
        }
    }
}

/// `Math.min` of two numbers (NaN if either is; -0 is less than +0).
fn js_min(a: f64, b: f64) -> f64 {
    if a.is_nan() || b.is_nan() {
        f64::NAN
    } else if a == b {
        if a.is_sign_negative() { a } else { b }
    } else if a < b {
        a
    } else {
        b
    }
}

/// `Math.max` of two numbers (NaN if either is; +0 is more than -0).
fn js_max(a: f64, b: f64) -> f64 {
    if a.is_nan() || b.is_nan() {
        f64::NAN
    } else if a == b {
        if a.is_sign_positive() { a } else { b }
    } else if a > b {
        a
    } else {
        b
    }
}

/// The bounding box of `boxes` (x, y, width, height), computed as the
/// scripts did (`Math.min` / `Math.max` over the edges, in doubles);
/// `None` without boxes.
pub fn bounding_box(boxes: impl IntoIterator<Item = RectF>) -> Option<[f64; 4]> {
    let (mut x0, mut y0) = (f64::INFINITY, f64::INFINITY);
    let (mut x1, mut y1) = (f64::NEG_INFINITY, f64::NEG_INFINITY);
    let mut any = false;
    for b in boxes {
        any = true;
        x0 = js_min(x0, b.x);
        y0 = js_min(y0, b.y);
        x1 = js_max(x1, b.x + b.width);
        y1 = js_max(y1, b.y + b.height);
    }
    any.then_some([x0, y0, x1 - x0, y1 - y0])
}

impl ElementMetrics {
    /// The answer to `query` from the whole metrics: what
    /// [`ViewHost::element_geometry`] answers by default, and what a
    /// host's own implementation must agree with.
    pub fn geometry(&self, query: GeometryQuery) -> Option<Geometry> {
        let mut g = self.geometry_unzoomed(query)?;
        g.apply_zoom(query, self.zoom);
        Some(g)
    }

    fn geometry_unzoomed(&self, query: GeometryQuery) -> Option<Geometry> {
        let values = match query {
            GeometryQuery::ClientBounds => {
                if self.border_boxes.is_empty() {
                    return None;
                }
                let boxes = self.client_boxes.as_ref().unwrap_or(&self.border_boxes);
                bounding_box(boxes.iter().copied())?
            }
            GeometryQuery::BorderBounds => bounding_box(self.border_boxes.iter().copied())?,
            GeometryQuery::ClientBox => {
                if self.inline {
                    return None;
                }
                let (w, h) = self.padding_box.map_or((0.0, 0.0), |p| (p.width, p.height));
                [self.border_widths[0], self.border_widths[3], w, h]
            }
            GeometryQuery::ScrollSize => {
                if self.inline {
                    return None;
                }
                [self.scroll_size.0, self.scroll_size.1, 0.0, 0.0]
            }
            GeometryQuery::ScrollOffset => {
                if self.inline {
                    return None;
                }
                [self.scroll_offset.0, self.scroll_offset.1, 0.0, 0.0]
            }
            GeometryQuery::Offset => {
                let b = self.border_boxes.first()?;
                return Some(Geometry {
                    values: [b.x, b.y, 0.0, 0.0],
                    offset_parent: self.offset_parent,
                    fixed: self.fixed,
                });
            }
            GeometryQuery::PaddingOrigin => {
                let b = self.border_boxes.first()?;
                [
                    b.x + self.border_widths[3],
                    b.y + self.border_widths[0],
                    0.0,
                    0.0,
                ]
            }
        };
        Some(Geometry {
            values,
            ..Geometry::default()
        })
    }
}

/// A `rootMargin` / `scrollMargin` side: CSS px, or a percentage of the
/// root's (scroll container's) width for left and right and height for
/// top and bottom.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct MarginLength {
    /// The number.
    pub value: f64,
    /// `value` is a percentage.
    pub percent: bool,
}

/// The intersection root of an `IntersectionObserver`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IntersectionRoot {
    /// The top-level browsing context's viewport (`root: null`).
    Implicit,
    /// A document's viewport (`root: document`).
    Document(NodeId),
    /// An element (`root: element`).
    Element(NodeId),
}

/// The targets of one `IntersectionObserver`, measured together (see
/// [`ViewHost::intersections`]).
#[derive(Debug, Clone, PartialEq)]
pub struct IntersectionQuery {
    /// The intersection root.
    pub root: IntersectionRoot,
    /// `rootMargin`: top, right, bottom, left.
    pub root_margin: [MarginLength; 4],
    /// `scrollMargin`: top, right, bottom, left.
    pub scroll_margin: [MarginLength; 4],
    /// The targets.
    pub targets: Vec<NodeId>,
    /// Per target: whether it is same origin-domain with the top-level
    /// document (otherwise, for the implicit root, `rootMargin` does not
    /// apply and `rootBounds` is `null`).
    pub same_origin: Vec<bool>,
}

/// One target's IntersectionObserver geometry (IntersectionObserver
/// "compute the intersection"), in CSS px.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct IntersectionGeometry {
    /// The target's bounding client rectangle (zero when not rendered).
    pub target: RectF,
    /// The intersection rectangle in the target document's viewport
    /// coordinates, or `None` when the target does not intersect the root
    /// (edge-adjacent rectangles intersect with zero area).
    pub intersection: Option<RectF>,
    /// The root intersection rectangle (in the root document's viewport
    /// coordinates), unless it must not be revealed.
    pub root_bounds: Option<RectF>,
}

/// What a piece of [`PaintedContent`] is, for Paint Timing and Largest
/// Contentful Paint.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PaintedContentKind {
    /// Text (contentful); the node is the element whose block holds it.
    Text,
    /// A loaded image: `<img>`, a `url()` background image, an `<svg>`
    /// `<image>`, a video poster (contentful, a Largest Contentful Paint
    /// candidate).
    Image,
    /// Other contentful content (a `<canvas>` with a context, an `<svg>`,
    /// a video frame).
    Contentful,
    /// Content that paints but is not contentful (backgrounds, borders,
    /// an image that has not loaded).
    Decoration,
}

/// Something a frame painted (see [`ViewHost::painted`]); document
/// coordinates.
#[derive(Debug, Clone, PartialEq)]
pub struct PaintedContent {
    /// The element.
    pub node: NodeId,
    /// What it is.
    pub kind: PaintedContentKind,
    /// The part of it that shows in the viewport (not empty).
    pub visible: RectF,
    /// Its whole (transformed) box.
    pub rect: RectF,
    /// Images: their natural size.
    pub natural: Option<(f64, f64)>,
    /// Images: the URL of a background image (`None` for an `<img>`,
    /// whose URL is its current source).
    pub url: Option<String>,
}

/// The layout box of an element in a painted frame (Layout Instability).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PaintedBox {
    /// The element.
    pub node: NodeId,
    /// Its border box, untransformed: its layout position (document
    /// coordinates).
    pub layout: RectF,
    /// Its border box as it shows (transformed, not clipped).
    pub visual: RectF,
    /// The part of it the overflow clips around it leave (may be empty;
    /// not clipped by the viewport).
    pub visible: RectF,
}

/// What the last frame of a document painted (see [`ViewHost::painted`]).
#[derive(Debug, Clone, PartialEq, Default)]
pub struct PaintedFrame {
    /// Identifies the frame's layout and, with its content, the scroll
    /// position and loaded images: the same key, the same frame.
    pub key: u64,
    /// The key is the one asked about: only the viewport is filled in.
    pub unchanged: bool,
    /// The viewport (document coordinates).
    pub viewport: RectF,
    /// `content` and `boxes` leave out what is as it was in the frame of
    /// the key asked about.
    pub partial: bool,
    /// The painted content, in painting order (when asked for).
    pub content: Vec<PaintedContent>,
    /// The elements' boxes.
    pub boxes: Vec<PaintedBox>,
    /// In a partial frame: elements that may have had a box in the frame
    /// before and have none now.
    pub gone: Vec<NodeId>,
}
/// One element's ResizeObserver box sizes, in CSS px.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct BoxSizes {
    /// The border box (width, height).
    pub border: (f64, f64),
    /// The content box: `x`/`y` are the left and top padding (`contentRect`).
    pub content: RectF,
    /// The content box size in device pixels (snapped).
    pub device_content: (f64, f64),
}

/// A navigation requested by a script.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NavigationRequest {
    /// `location.href = url`, `location.assign(url)` (`replace: false`) or
    /// `location.replace(url)` (`replace: true`).
    Navigate {
        /// The absolute URL.
        url: String,
        /// Replace the current session history entry.
        replace: bool,
    },
    /// `location.reload()`.
    Reload,
    /// `history.go(delta)` / `back()` / `forward()`.
    History(i32),
    /// `window.open(url)` with transient user activation.
    Open {
        /// The absolute URL.
        url: String,
        /// A form is submitted there.
        submission: Option<Box<crate::submission::Submission>>,
    },
    /// A form was submitted.
    Submit {
        /// The absolute action URL.
        url: String,
        /// Replace the current session history entry.
        replace: bool,
        /// What the request says.
        submission: Box<crate::submission::Submission>,
    },
    /// `history.pushState` / `replaceState` changed the document URL.
    UrlChanged {
        /// The new URL.
        url: String,
        /// `replaceState` (no new entry).
        replace: bool,
    },
    /// The document went to another of its own history entries.
    Traversed {
        /// The entry's URL.
        url: String,
        /// How far from the entry that was current.
        delta: i32,
        /// Whether to restore the entry's scroll position
        /// (`history.scrollRestoration`).
        restore_scroll: bool,
    },
    /// The current history entry (its key, state and so on, as JSON), for
    /// the next document of the tab.
    HistoryEntry(String),
}

/// A `fetch()` / `XMLHttpRequest` request.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct NetRequest {
    /// Method (upper-cased for the standard methods).
    pub method: String,
    /// Absolute URL.
    pub url: String,
    /// Author request headers.
    pub headers: Vec<(String, String)>,
    /// Body.
    pub body: Option<Vec<u8>>,
    /// Request mode: `cors`, `no-cors`, `same-origin`.
    pub mode: String,
    /// Credentials mode: `omit`, `same-origin`, `include`.
    pub credentials: String,
    /// Cache mode (Fetch `RequestCache`): `default`, `no-store`, `reload`,
    /// `no-cache`, `force-cache` or `only-if-cached` (empty: `default`).
    pub cache: String,
    /// The URL of the document whose realm made the request (empty when
    /// unknown): the request client, for service worker interception of
    /// nested documents.
    pub client: String,
    /// The origin of the realm that made the request (ASCII serialization,
    /// `null` for opaque), when it is not the origin of the client URL the
    /// embedder is given: a worker started from a `data:` URL has its
    /// creator's or an opaque origin. Empty: the client URL's origin.
    pub origin: String,
    /// The integrity metadata (empty: none). The network checks the
    /// signatures it asks for; the digests are checked by the caller.
    pub integrity: String,
    /// No service worker sees the request (a report on its way to an
    /// endpoint).
    pub skip_service_worker: bool,
    /// The request outlives the page (`keepalive`, `sendBeacon()`).
    pub keepalive: bool,
    /// What its redirects are checked against (Content Security Policy).
    pub csp: Option<Box<crate::csp::Guard>>,
}

/// A response to a [`NetRequest`].
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct NetResponse {
    /// HTTP status (0 for opaque responses).
    pub status: u16,
    /// Reason phrase.
    pub status_text: String,
    /// Final URL.
    pub url: String,
    /// Whether a redirect was followed.
    pub redirected: bool,
    /// Response type: `basic`, `cors` or `opaque`.
    pub kind: String,
    /// Headers visible to the script.
    pub headers: Vec<(String, String)>,
    /// Body bytes.
    pub body: Vec<u8>,
    /// The URL an opaque response was requested from, for the embedder: a
    /// service worker may answer a page with it. Scripts never see it.
    pub source: String,
    /// When the steps of the fetch happened (`None`: it was no fetch).
    pub timing: Option<Box<rustomium_base::load_timing::LoadTiming>>,
}

/// Services of the embedder (see the module docs). Every method has a
/// "nothing rendered / not supported" default.
pub trait ViewHost: std::fmt::Debug {
    /// The link to the GL service for WebGL contexts (`None`: no WebGL,
    /// e.g. no GPU). Called when a page creates its first context.
    fn webgl_transport(&self) -> Option<std::rc::Rc<dyn rustomium_webgl::context::Transport>> {
        None
    }
    /// The viewport.
    fn viewport(&self) -> ViewportInfo {
        ViewportInfo::default()
    }
    /// The screen and the browser window (`None`: unknown, the viewport
    /// stands in for both).
    fn screen(&self) -> Option<ScreenInfo> {
        None
    }
    /// The element under the pointer and the one being pressed (`:hover`
    /// and `:active` in `matches()` / `querySelector()`).
    fn pointer_state(&self) -> (Option<NodeId>, Option<NodeId>) {
        (None, None)
    }
    /// `navigator.maxTouchPoints`: the touch contacts the device supports
    /// (0: none; the `ontouch*` event handler attributes are exposed only
    /// otherwise, as in Chrome).
    fn max_touch_points(&self) -> u32 {
        self.screen().map_or(0, |s| u32::from(s.max_touch_points))
    }
    /// The document's scroll offset.
    fn scroll_offset(&self) -> (f64, f64) {
        (0.0, 0.0)
    }
    /// Scrolls the document (the host clamps to the scrollable area and
    /// snaps as `snap` says).
    fn scroll_to(&self, _dom: &Dom, _document: NodeId, _x: f64, _y: f64, _snap: ScrollSnap) {}
    /// Scrolls the scroll container `node` (`element.scrollTop = …`; the
    /// host clamps to its scrollable overflow and snaps as `snap` says; no
    /// effect on other boxes).
    fn scroll_element(
        &self,
        _dom: &Dom,
        _document: NodeId,
        _node: NodeId,
        _x: f64,
        _y: f64,
        _snap: ScrollSnap,
    ) {
    }
    /// Where a scroll of `node` (`None`: the document) to `(x, y)` would
    /// end: clamped and snapped as `snap` says (forces layout).
    fn snap_position(
        &self,
        _dom: &Dom,
        _document: NodeId,
        _node: Option<NodeId>,
        x: f64,
        y: f64,
        _snap: ScrollSnap,
    ) -> (f64, f64) {
        (x, y)
    }
    /// The scrolling values of `node` (forces style): its
    /// `scroll-padding` resolved against its scrollport (the viewport for
    /// the root element), `scroll-margin` and `scroll-behavior`.
    fn scroll_style(&self, _dom: &Dom, _document: NodeId, _node: NodeId) -> Option<ScrollStyle> {
        None
    }
    /// The scrollable size of the document (forces layout).
    fn document_size(&self, _dom: &Dom, _document: NodeId) -> (f64, f64) {
        let v = self.viewport();
        (v.width, v.height)
    }
    /// Layout information about `node` (forces layout); `None` if it is not
    /// rendered.
    fn element_metrics(
        &self,
        _dom: &Dom,
        _document: NodeId,
        _node: NodeId,
    ) -> Option<ElementMetrics> {
        None
    }
    /// One piece of the layout information about `node` (forces
    /// layout): [`ElementMetrics::geometry`] of
    /// [`ViewHost::element_metrics`], which a host can answer without
    /// computing the rest. `None` if `node` is not rendered or the query
    /// has no answer for its box.
    fn element_geometry(
        &self,
        dom: &Dom,
        document: NodeId,
        node: NodeId,
        query: GeometryQuery,
    ) -> Option<Geometry> {
        self.element_metrics(dom, document, node)?.geometry(query)
    }
    /// Where `node`, an element inside an inline `<svg>` (or the `<svg>`
    /// itself), is (forces layout); `None` if it is not rendered.
    fn svg_geometry(&self, _dom: &Dom, _document: NodeId, _node: NodeId) -> Option<SvgGeometry> {
        None
    }
    /// The node at a document position (forces layout).
    fn hit_test(&self, _dom: &Dom, _document: NodeId, _x: f64, _y: f64) -> Option<NodeId> {
        None
    }
    /// The IntersectionObserver geometry of each of the query's targets
    /// (forces layout if stale; the rendering steps call it right after
    /// one). The default renders nothing.
    fn intersections(
        &self,
        _dom: &Dom,
        _document: NodeId,
        query: &IntersectionQuery,
    ) -> Vec<IntersectionGeometry> {
        vec![IntersectionGeometry::default(); query.targets.len()]
    }
    /// Starts an intersection observation step that will ask
    /// [`ViewHost::intersections`] about (some of) `nodes`: the host may
    /// measure them all at once. The page's layout does not change until
    /// [`ViewHost::end_observation`].
    fn begin_observation(&self, _dom: &Dom, _document: NodeId, _nodes: &[NodeId]) {}
    /// Ends the step started by [`ViewHost::begin_observation`].
    fn end_observation(&self) {}
    /// The ResizeObserver box sizes of each node; `None` for nodes that
    /// are not rendered (forces layout if stale).
    fn box_sizes(&self, _dom: &Dom, _document: NodeId, nodes: &[NodeId]) -> Vec<Option<BoxSizes>> {
        vec![None; nodes.len()]
    }
    /// What the last frame of `document` painted, for the performance
    /// timeline (paint timing, largest contentful paint, layout shifts;
    /// see [`crate::timeline`]): the elements' boxes and, with `content`,
    /// what shows in the viewport. When `key` is the key of the current
    /// frame, only that is said ([`PaintedFrame::unchanged`]). A host that paints answers with the
    /// layout of its last paint (DOM changes since are the next frame's);
    /// one that does not lays out first if the layout is stale. `None`:
    /// nothing is rendered.
    fn painted(
        &self,
        _dom: &Dom,
        _document: NodeId,
        _key: u64,
        _content: bool,
    ) -> Option<PaintedFrame> {
        None
    }
    /// Computed values of `node` (or its `::before`/`::after`) as
    /// `(property, serialized value)` pairs.
    fn computed_style(
        &self,
        _dom: &Dom,
        _document: NodeId,
        _node: NodeId,
        _pseudo: Option<&str>,
    ) -> Vec<(String, String)> {
        Vec::new()
    }
    /// One property of [`ViewHost::computed_style`] (or of
    /// [`ViewHost::computed_style_without_layout`] when `layout` is false):
    /// `getPropertyValue()` on a computed style declaration. Hosts may
    /// answer from a cache instead of serializing every property.
    fn computed_style_property(
        &self,
        dom: &Dom,
        document: NodeId,
        node: NodeId,
        pseudo: Option<&str>,
        name: &str,
        layout: bool,
    ) -> Option<String> {
        let all = if layout {
            self.computed_style(dom, document, node, pseudo)
        } else {
            self.computed_style_without_layout(dom, document, node, pseudo)
        };
        all.into_iter().find(|(k, _)| k == name).map(|(_, v)| v)
    }
    /// Like [`ViewHost::computed_style`] for a caller that reads no
    /// layout-dependent value (`width`, `height`): the host may skip a
    /// pending layout and resolve only styles.
    fn computed_style_without_layout(
        &self,
        dom: &Dom,
        document: NodeId,
        node: NodeId,
        pseudo: Option<&str>,
    ) -> Vec<(String, String)> {
        self.computed_style(dom, document, node, pseudo)
    }
    /// The computed values of `node`, for `computedStyleMap()`: never
    /// those that layout used in their place.
    fn computed_values(&self, dom: &Dom, document: NodeId, node: NodeId) -> Vec<(String, String)> {
        self.computed_style_without_layout(dom, document, node, None)
    }
    /// A navigation requested by the page.
    fn navigate(&self, _request: NavigationRequest) {}
    /// Starts a network request; the response is delivered later with
    /// [`deliver_net_response`]. Returns `false` if requests are not
    /// supported (the request fails right away).
    fn net_request(&self, _id: u64, _request: NetRequest) -> bool {
        false
    }
    /// Runs a network request synchronously (synchronous XHR).
    fn net_request_sync(&self, _request: NetRequest) -> Result<NetResponse, String> {
        Err("network requests are not supported here".into())
    }
    /// Cancels a pending request.
    fn net_abort(&self, _id: u64) {}
    /// Starts a streamed request (see [`crate::netstream`]): its head,
    /// body chunks and end (or error) go to `sink` from any thread, with
    /// at most `options.credit` unacknowledged body bytes
    /// ([`crate::netstream::StreamHandle::consumed`]). The same request
    /// policy as [`ViewHost::net_request`] applies. `Err`: the request
    /// fails at once (an error event follows). `None` (the default): the
    /// host does not stream; the request runs with
    /// [`ViewHost::net_request`] and its response is delivered whole.
    fn net_stream(
        &self,
        _request: NetRequest,
        _options: crate::netstream::StreamOptions,
        _sink: crate::netstream::StreamSink,
    ) -> Option<Result<Box<dyn crate::netstream::StreamHandle>, String>> {
        None
    }
    /// Opens a WebSocket (`new WebSocket()`, see [`crate::websocket`]):
    /// its events go to `sink` from any thread. `Err`: the connection
    /// fails at once (an `error` and a `close` event follow).
    fn websocket_connect(
        &self,
        _request: crate::websocket::SocketRequest,
        _sink: crate::websocket::SocketSink,
    ) -> Result<Box<dyn crate::websocket::SocketHandle>, String> {
        Err("WebSockets are not available here".into())
    }
    /// Opens a WebRTC peer connection (or, with `certificate`, a slot for
    /// a generated certificate) on the embedder's transport (see
    /// [`crate::webrtc`]): its events go to `sink` from any thread. `Err`:
    /// none; the connection negotiates but never connects.
    fn rtc_open(
        &self,
        _certificate: bool,
        _sink: crate::webrtc::RtcSink,
    ) -> Result<Box<dyn crate::webrtc::RtcPort>, String> {
        Err("WebRTC is not available here".into())
    }
    /// Consumes the transient user activation (popups); `true` if the page
    /// had one.
    fn consume_user_activation(&self) -> bool {
        false
    }
    /// Whether the page has transient user activation (not consumed).
    fn has_user_activation(&self) -> bool {
        false
    }
    /// Whether the page ever had user activation (sticky activation).
    fn has_sticky_activation(&self) -> bool {
        false
    }
    /// How many activation-triggering input events the page has had (the
    /// close watcher manager notices new ones, HTML §6.4.3).
    fn user_activations(&self) -> u64 {
        0
    }
    /// The DOM position (node, UTF-16 offset) nearest to a document point
    /// (`document.caretPositionFromPoint`), forcing layout.
    fn caret_position(
        &self,
        _dom: &Dom,
        _document: NodeId,
        _x: f64,
        _y: f64,
    ) -> Option<(NodeId, u32)> {
        None
    }
    /// Border boxes (document coordinates) of the rendered parts of a
    /// range (`Range.getClientRects()`), forcing layout.
    fn range_rects(
        &self,
        _dom: &Dom,
        _document: NodeId,
        _range: &rustomium_dom::RangeBounds,
    ) -> Vec<RectF> {
        Vec::new()
    }
    /// The rendered text of the document's selection (for copying), if
    /// the host can compute it.
    fn selection_text(&self, _dom: &Dom, _document: NodeId) -> Option<String> {
        None
    }
    /// The rendered text of `node` (`innerText`: the HTML rendered text
    /// collection steps over its computed styles), restyling if needed;
    /// `None` if `node` is not being rendered or the host has no styles.
    fn inner_text(&self, _dom: &Dom, _document: NodeId, _node: NodeId) -> Option<String> {
        None
    }
    /// The page's (same-renderer) frames changed: (frame element, its
    /// document), so layout and style queries about a frame document that
    /// was just installed (its `load` listeners) reach the frame's layout.
    fn frames_changed(&self, _frames: Vec<(NodeId, NodeId)>) {}
    /// Writes to the system clipboard; `false` if unavailable.
    fn write_clipboard(&self, _text: &str, _html: Option<&str>) -> bool {
        false
    }
    /// Replaces the system clipboard's contents (`navigator.clipboard
    /// .write()`); `false` if unavailable.
    fn write_clipboard_items(&self, _data: crate::editing::ClipboardWrite) -> bool {
        false
    }
    /// Starts reading the clipboard's contents; the result is delivered
    /// with [`crate::editing::deliver_clipboard`]. `false` if unavailable.
    fn read_clipboard(&self, _id: u64) -> bool {
        false
    }
    /// Interactive validation: show `message` for the invalid `element`
    /// (`reportValidity()`, blocked form submission).
    fn report_validity(&self, _element: NodeId, _message: &str) {}
    /// The content box size of the frame element `frame` (the viewport of
    /// its nested browsing context), forcing layout.
    fn frame_size(&self, _dom: &Dom, _document: NodeId, _frame: NodeId) -> Option<(f64, f64)> {
        None
    }
    /// A script registered or removed a font in [`ViewHost::font_context`]
    /// (`document.fonts`).
    fn fonts_changed(&self) {}
    /// The `@font-face` rules of `document` that have a family and a source,
    /// in order.
    fn font_faces(
        &self,
        _dom: &Dom,
        _document: NodeId,
    ) -> Vec<rustomium_style::stylesheet::FontFaceRule> {
        Vec::new()
    }
    /// Loads the font of an `@font-face` rule of `document` (its key, see
    /// [`crate::fonts::rule_key`]) though no text needs it; `false` if the
    /// embedder does not load the fonts of this document.
    fn load_font_face(&self, _document: NodeId, _key: &str) -> bool {
        false
    }
    /// Calls the prelude hook `fontWanted` with `number` once text needs
    /// `face`, a script's that is not loaded; `None`: not any more.
    fn watch_font(&self, _number: u32, _face: Option<rustomium_text::WebFontFace>) {}
    /// The state of the image resource of the `<img>` element `node`:
    /// `None` while there is none or it is still loading,
    /// `Some((true, natural width, natural height))` once it is decoded
    /// (CSS pixels, density-corrected), `Some((false, 0, 0))` if it is
    /// broken (`naturalWidth`, `complete`, `decode()`).
    fn image_status(&self, _node: NodeId) -> Option<(bool, f64, f64)> {
        None
    }
    /// Whether the host may still load the image of the `<img>` element
    /// `node` and fire `load` or `error` at it (it has none yet, and was
    /// not given up on). Asked during garbage collections (the element is
    /// kept meanwhile): must not fail on state borrowed elsewhere, and
    /// answers `true` when unsure. The default (a host that loads no
    /// images) says no.
    fn image_loading(&self, _node: NodeId) -> bool {
        false
    }
    /// The DOM version up to which the host has seen the sources of
    /// images: [`ViewHost::image_loading`] knows nothing of an `<img>`
    /// element whose source changed later, which is still to be loaded.
    /// `None`: the host loads no images, or sees sources as they change.
    fn image_sources_seen(&self) -> Option<u64> {
        None
    }
    /// The decoded image of the `<img>` element `node` (device pixels),
    /// for drawing it into a canvas (`drawImage()`, patterns,
    /// `createImageBitmap()`).
    fn image_data(&self, _node: NodeId) -> Option<rustomium_canvas::Image> {
        None
    }
    /// The `src` (or, without one, `srcset`) attribute value the image of
    /// the `<img>` element `node` was loaded for, if the host tracks it.
    /// When the element's attribute no longer matches, its image is
    /// treated as unavailable until the host reloads it (HTML "update the
    /// image data" resets the image right away). `None`: not tracked.
    fn image_source(&self, _node: NodeId) -> Option<String> {
        None
    }
    /// Whether the image of the `<img>` element `node` is CORS-same-origin
    /// (a cross-origin image fetched without CORS taints a canvas it is
    /// drawn into: its origin-clean flag becomes false).
    fn image_origin_clean(&self, _node: NodeId) -> bool {
        true
    }
    /// The document's fonts (system and web fonts), for canvas text. Without
    /// one, canvases use the bundled font.
    fn font_context(&self) -> Option<Rc<std::cell::RefCell<rustomium_text::FontContext>>> {
        None
    }
    /// A call through the host bridge ([`crate::host_bridge`]); returns
    /// whether the embedder accepted it (the default refuses everything).
    fn host_call(&self, _call: crate::host_bridge::HostCall) -> bool {
        false
    }
    /// The cookies scripts of the document at `url` (an `http(s)` URL) may
    /// see, in `Cookie` header order (`document.cookie`, `cookieStore`).
    /// The privileged side (the network service) enforces the site lock,
    /// `HttpOnly` and `Secure`. The default has no cookies.
    fn cookies(&self, _url: &str) -> Vec<CookieInfo> {
        Vec::new()
    }
    /// Stores a cookie string written by a script of the document at `url`
    /// (parsed like `Set-Cookie`; `HttpOnly` refused by the jar).
    fn set_cookie(&self, _url: &str, _cookie: &str) {}
    /// Creates or updates an `element.animate()` animation on the
    /// document timeline (see [`crate::compat::ScriptAnimationSpec`]).
    fn set_script_animation(&self, _spec: crate::compat::ScriptAnimationSpec) {}
    /// Where a script's scroll or view timeline stands (`None`: it is
    /// inactive).
    fn timeline_progress(
        &self,
        _dom: &Dom,
        _document: NodeId,
        _timeline: rustomium_style::timeline::TimelineSource,
    ) -> Option<rustomium_style::scroll_timeline::Progress> {
        None
    }
    /// The scroll container `node` scrolls in (`None`: the document).
    fn nearest_scroller(&self, _dom: &Dom, _document: NodeId, _node: NodeId) -> Option<NodeId> {
        None
    }
    /// The CSS animations and transitions of the document.
    fn css_animations(
        &self,
        _dom: &Dom,
        _document: NodeId,
    ) -> Vec<crate::animations::CssAnimationInfo> {
        Vec::new()
    }
    /// Start and held time of CSS animation `uid`, and whether its style
    /// has it paused (`None`: it is gone).
    fn css_animation_times(
        &self,
        _dom: &Dom,
        _document: NodeId,
        _uid: u64,
    ) -> Option<(Option<f64>, Option<f64>, bool)> {
        None
    }
    /// The keyframes of CSS animation `uid`: offset (or place in a range),
    /// easing, and the names and computed values of its properties.
    fn css_keyframes(
        &self,
        _dom: &Dom,
        _document: NodeId,
        _uid: u64,
    ) -> Vec<crate::animations::CssKeyframeInfo> {
        Vec::new()
    }
    /// A script plays CSS animation `uid`, from `now` of its clock on
    /// (`silent`: cancelling it is no event).
    fn control_css_animation(
        &self,
        _dom: &Dom,
        _document: NodeId,
        _uid: u64,
        _control: rustomium_style::timeline::Control,
        _silent: bool,
    ) {
    }
    /// Removes a script animation from the document timeline.
    fn remove_script_animation(&self, _id: u64) {}
    /// A request to the browser (file chooser, permission prompt,
    /// fullscreen, printing; see [`crate::browser`]), answered later with
    /// [`crate::browser::deliver_browser_reply`] under `id` (id 0: no
    /// answer expected). Returns `false` if the embedder does not support
    /// it (the request fails right away).
    fn browser_request(&self, _id: u64, _request: crate::browser::BrowserRequest) -> bool {
        false
    }
    /// The state of permission `name` for documents of `origin` (the
    /// top-level document's; frames of other origins are denied by the
    /// caller). The default denies everything.
    fn permission_state(&self, _origin: &str, _name: &str) -> crate::browser::PermissionState {
        crate::browser::PermissionState::Denied
    }
    /// `window.open()` (or a `target=_blank` activation by a script) was
    /// blocked for lack of user activation (the popup blocker's report).
    fn popup_blocked(&self, _url: &str) {}
    /// A media element's command for its player (see [`crate::media`]);
    /// `element` is the renderer-wide element id. Returns whether it was
    /// taken (without media support, elements never load).
    fn media_command(
        &self,
        _element: u64,
        _command: rustomium_media::element::Command,
        _params: rustomium_media::client::LoadParams,
    ) -> bool {
        false
    }
    /// The media element `element` is gone: end its player.
    fn media_destroy(&self, _element: u64) {}
    /// A sender command for the renderer's media process (WebRTC v3:
    /// `RendererToMedia::Send`/`StopSend`). Returns whether it was taken.
    fn media_send(&self, _command: rustomium_media::protocol::RendererToMedia) -> bool {
        false
    }
    /// Asks element `element`'s player for its current video frame
    /// (`GrabFrame` with id `request`) and waits at most `timeout` for the
    /// answer: `(load, frame)`. `None`: no player, no media process, or no
    /// answer in time (a late answer arrives as an ordinary player event).
    fn media_grab_frame(
        &self,
        _element: u64,
        _request: u64,
        _timeout: std::time::Duration,
    ) -> Option<(u64, Option<rustomium_media::protocol::GrabbedFrame>)> {
        None
    }
    /// Whether media of the top-level document at `origin` may play with
    /// sound without a new user gesture (autoplay policy, D13): the page
    /// had a user gesture, or the user allowed the site.
    fn autoplay_allowed(&self, _origin: &str) -> bool {
        false
    }

    /// Whether the embedder tells which videos are on screen
    /// ([`crate::media::videos_visible`]).
    fn tells_visible_videos(&self) -> bool {
        false
    }
    /// An `AudioContext` needs an output: the embedder gets a PCM ring
    /// (`channels` interleaved at `sample_rate`) from the browser's audio
    /// service and hands it to `done` (from any thread). Returns an id for
    /// [`ViewHost::webaudio_output_closed`] (0: no output; the context
    /// renders silently).
    fn webaudio_output(
        &self,
        _sample_rate: u32,
        _channels: u32,
        _done: crate::webaudio::OutputDone,
    ) -> u64 {
        0
    }
    /// The context of output `id` closed or went away.
    fn webaudio_output_closed(&self, _id: u64) {}
    /// `createMediaElementSource()`: from now on media element `element`'s
    /// audio goes to `sink` (each PCM ring of its player, from any thread)
    /// instead of the speakers. The default captures nothing (the element
    /// keeps playing to the speakers).
    fn webaudio_capture(&self, _element: u64, _sink: crate::webaudio::CaptureSink) {}
    /// `decodeAudioData`: decodes the file `bytes` (in the media process,
    /// never in the renderer) and calls `done` with planar `f32` channels
    /// at the file's rate (from any thread). `Err(done)`: no decoder here.
    fn webaudio_decode(
        &self,
        _bytes: Vec<u8>,
        done: crate::webaudio::DecodeDone,
    ) -> Result<(), crate::webaudio::DecodeDone> {
        Err(done)
    }
    /// Media jobs (`MediaRecorder` recordings) in the media process (never
    /// in the renderer). The default has none.
    fn media_jobs(&self) -> Option<std::sync::Arc<dyn crate::mediajobs::MediaJobs>> {
        None
    }
}

/// A cookie as scripts see it (see [`ViewHost::cookies`]).
#[derive(Debug, Clone, PartialEq, Default)]
pub struct CookieInfo {
    /// Name (may be empty).
    pub name: String,
    /// Value.
    pub value: String,
    /// The `Domain` attribute; `None` for host-only cookies.
    pub domain: Option<String>,
    /// Path.
    pub path: String,
    /// Expiry in ms since the epoch; `None` for session cookies.
    pub expires_ms: Option<f64>,
    /// `Secure`.
    pub secure: bool,
    /// `strict`, `lax` or `none`.
    pub same_site: String,
    /// A `Partitioned` (CHIPS) cookie.
    pub partitioned: bool,
}

/// Installs the embedder's services.
pub fn set_view_host(env: &crate::Env, host: Option<Rc<dyn ViewHost>>) {
    *env.view.borrow_mut() = host;
}

pub(crate) fn host(vm: &Vm) -> Option<Rc<dyn ViewHost>> {
    env(vm).view.borrow().clone()
}

/// The embedder's services, if installed.
pub fn host_of(vm: &Vm) -> Option<Rc<dyn ViewHost>> {
    host(vm)
}

/// The script-facing implementation, in JavaScript.
pub const PRELUDE: &str = include_str!("prelude.js");

pub(crate) fn num(vm: &mut Vm, v: &Value) -> JsResult<f64> {
    let n = vm.to_number(v)?;
    Ok(if n.is_finite() { n } else { 0.0 })
}

fn string(vm: &mut Vm, v: &Value) -> JsResult<String> {
    Ok(vm.to_string(v)?.to_rust_string())
}

pub(crate) fn node_arg(vm: &Vm, v: &Value) -> Option<NodeId> {
    crate::rt::wrap::node_of_value(vm, v)
}

/// `N.isNode(v)`: whether `v` is a node wrapper, of this realm or of
/// another frame's (`instanceof Node` only sees this realm's).
fn n_is_node(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    Ok(Value::Bool(node_arg(vm, &c.arg(0)).is_some()))
}

static ITERATOR_CLASS: oxide_js::vm::object::HostClass = oxide_js::vm::object::HostClass {
    name: "NodeIteratorState",
    parent: None,
    exotic: None,
};

#[derive(Debug)]
struct IteratorPayload(rustomium_dom::LiveIterator);

impl oxide_js::vm::object::HostPayload for IteratorPayload {
    fn externals(&self, report: &mut dyn FnMut(u64)) {
        let it = &self.0;
        report(it.root().to_bits());
        report(it.pointer().reference.to_bits());
        if let Some(c) = it.candidate() {
            report(c.reference.to_bits());
        }
    }
    // The reference node moves behind a shared reference (see `rt::gc`).
    fn rescan_always(&self) -> bool {
        true
    }
}

fn live_iterator(vm: &Vm, v: &Value) -> Option<rustomium_dom::LiveIterator> {
    let Value::Object(o) = v else { return None };
    vm.host_data(*o)?
        .payload::<IteratorPayload>()
        .map(|p| p.0.clone())
}

/// `N.iterNew(root)`: the state of a new `NodeIterator`, which the DOM
/// updates when nodes are removed.
fn n_iter_new(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let Some(root) = node_arg(vm, &c.arg(0)) else {
        return Err(vm.type_error("parameter 1 is not of type 'Node'."));
    };
    let it = crate::dom::node::with_dom_mut(vm, |d| d.create_live_iterator(root));
    let mut hd = oxide_js::vm::object::HostData::new(&ITERATOR_CLASS);
    hd.payload = Some(Box::new(IteratorPayload(it)));
    let proto = vm.current_realm().intrinsics.object_prototype;
    Ok(Value::Object(vm.new_object_with(
        Some(proto),
        ObjectKind::Host(Box::new(hd)),
    )))
}

/// `N.iterGet(state, candidate)`: `[reference, before]` (with `candidate`
/// true, the node under traversal, or null when none).
fn n_iter_get(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let Some(it) = live_iterator(vm, &c.arg(0)) else {
        return Err(vm.type_error("Illegal invocation"));
    };
    let p = if matches!(c.arg(1), Value::Bool(true)) {
        match it.candidate() {
            Some(p) => p,
            None => return Ok(Value::Null),
        }
    } else {
        it.pointer()
    };
    let node = crate::wrap(vm, p.reference);
    Ok(Value::Object(
        vm.new_array(vec![node, Value::Bool(p.before)]),
    ))
}

/// `N.iterSet(state, candidate, node, before)`: sets the reference (or,
/// with `candidate` true, the node under traversal; a null node clears it).
fn n_iter_set(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let Some(it) = live_iterator(vm, &c.arg(0)) else {
        return Err(vm.type_error("Illegal invocation"));
    };
    let candidate = matches!(c.arg(1), Value::Bool(true));
    let pointer = node_arg(vm, &c.arg(2)).map(|reference| rustomium_dom::IteratorPointer {
        reference,
        before: matches!(c.arg(3), Value::Bool(true)),
    });
    match (candidate, pointer) {
        (true, p) => it.set_candidate(p),
        (false, Some(p)) => it.set_pointer(p),
        (false, None) => return Err(vm.type_error("not a node")),
    }
    Ok(Value::Undefined)
}

pub(crate) fn numbers(vm: &mut Vm, values: &[f64]) -> Value {
    Value::Object(vm.new_array(values.iter().map(|&n| Value::Number(n)).collect()))
}

fn rect_array(vm: &mut Vm, r: RectF) -> Value {
    numbers(vm, &[r.x, r.y, r.width, r.height])
}

fn set(vm: &mut Vm, o: ObjRef, name: &'static str, v: Value) {
    vm.define_value(o, PropertyKey::from_static(name), v, attrs::WEC);
}

/// The main document (layout queries only apply to it).
pub(crate) fn document(vm: &Vm) -> Option<NodeId> {
    env(vm).document()
}

/// Whether `node` is in the page's document `doc` or in the document of
/// one of its (same-renderer) frames; the embedder answers layout and
/// style queries about frame documents with the frame's engine.
pub(crate) fn in_page(env: &crate::state::Env, dom: &Dom, node: NodeId, doc: NodeId) -> bool {
    let d = dom.node_document(node);
    d == doc || crate::frames::window_for_document(env, d).is_some_and(|w| w.frame.is_some())
}

fn n_viewport(vm: &mut Vm, _c: &CallCtx<'_>) -> JsResult<Value> {
    let mut v = host(vm).map(|h| h.viewport()).unwrap_or_default();
    // A nested browsing context's viewport is its frame's content box.
    let frame = crate::frames::current_window(vm).and_then(|w| w.frame);
    if let (Some(frame), Some(h), Some(doc)) = (frame, host(vm), document(vm)) {
        let env = env(vm);
        let size = h.frame_size(&env.dom.borrow(), doc, frame);
        let (w, hgt) = size.unwrap_or((300.0, 150.0));
        v.width = w;
        v.height = hgt;
    }
    let dpr = if v.device_pixel_ratio > 0.0 {
        v.device_pixel_ratio
    } else {
        1.0
    };
    Ok(numbers(
        vm,
        &[v.width, v.height, dpr, f64::from(u8::from(v.dark))],
    ))
}

/// `N.screen()`: `[x, y, width, height, availX, availY, availWidth,
/// availHeight, colorDepth, windowX, windowY, windowWidth, windowHeight]`
/// or `null` when the embedder tells nothing.
fn n_screen(vm: &mut Vm, _c: &CallCtx<'_>) -> JsResult<Value> {
    let Some(s) = host(vm).and_then(|h| h.screen()) else {
        return Ok(Value::Null);
    };
    let r = |r: RectF| [r.x, r.y, r.width, r.height];
    let mut v = Vec::with_capacity(13);
    v.extend(r(s.screen));
    v.extend(r(s.avail));
    v.push(f64::from(s.color_depth));
    v.extend(r(s.window));
    Ok(numbers(vm, &v))
}

/// `N.touchPoints()`: `navigator.maxTouchPoints`.
fn n_touch_points(vm: &mut Vm, _c: &CallCtx<'_>) -> JsResult<Value> {
    Ok(Value::Number(f64::from(
        host(vm).map_or(0, |h| h.max_touch_points()),
    )))
}

/// `N.setCustomStates(element, states)`: the custom states of `element`'s
/// `CustomStateSet` (matched by `:state()`).
fn n_set_custom_states(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let Some(el) = node_arg(vm, &c.arg(0)) else {
        return Ok(Value::Undefined);
    };
    let Value::Object(list) = c.arg(1) else {
        return Ok(Value::Undefined);
    };
    let this = Value::Object(list);
    let len = vm.get(list, &PropertyKey::from_static("length"), &this)?;
    let len = vm.to_number(&len)?;
    let len = if len.is_finite() { len as u32 } else { 0 };
    let mut states = Vec::new();
    for i in 0..len {
        let v = vm.get(list, &PropertyKey::from(i), &this)?;
        states.push(vm.to_string(&v)?.to_rust_string().into_boxed_str());
    }
    crate::dom::node::with_dom_mut(vm, |d| d.set_custom_states(el, states));
    Ok(Value::Undefined)
}

/// `N.setHighlights(list)`: the custom highlights of the current document
/// (`CSS.highlights`) in painting order, each `[name, ...ranges]`.
fn n_set_highlights(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let Value::Object(list) = c.arg(0) else {
        return Ok(Value::Undefined);
    };
    let doc = crate::dom::window::current_document(vm)?;
    let array = |vm: &mut Vm, o: ObjRef| -> JsResult<Vec<Value>> {
        let this = Value::Object(o);
        let len = vm.get(o, &PropertyKey::from_static("length"), &this)?;
        let len = vm.to_number(&len)?;
        let len = if len.is_finite() { len as u32 } else { 0 };
        let mut out = Vec::new();
        for i in 0..len {
            out.push(vm.get(o, &PropertyKey::from(i), &this)?);
        }
        Ok(out)
    };
    let mut entries = Vec::new();
    for item in array(vm, list)? {
        let Value::Object(item) = item else { continue };
        let values = array(vm, item)?;
        let Some((name, ranges)) = values.split_first() else {
            continue;
        };
        let name = vm.to_string(name)?.to_rust_string().into_boxed_str();
        let ranges = ranges
            .iter()
            .filter_map(|r| match r {
                Value::Object(o) => crate::dom::range::highlight_range(vm, *o),
                _ => None,
            })
            .collect();
        entries.push(rustomium_dom::HighlightEntry { name, ranges });
    }
    crate::dom::node::with_dom_mut(vm, |d| d.set_highlights(doc, entries));
    Ok(Value::Undefined)
}

/// `N.handlerGet(target, type)`: the event handler of an event target
/// (event handler IDL attributes the preludes define).
fn n_handler_get(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let Value::Object(o) = c.arg(0) else {
        return Ok(Value::Null);
    };
    if !crate::dom::events::is_event_target(vm, o) {
        return Err(vm.type_error("Illegal invocation"));
    }
    let event = string(vm, &c.arg(1))?;
    let o = crate::dom::events::forwarded_handler_target(vm, o, &event);
    Ok(crate::dom::events::get_event_handler(vm, o, &event))
}

/// `N.handlerSet(target, type, value)`: sets an event handler (non-objects
/// clear it).
fn n_handler_set(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let Value::Object(o) = c.arg(0) else {
        return Ok(Value::Undefined);
    };
    if !crate::dom::events::is_event_target(vm, o) {
        return Err(vm.type_error("Illegal invocation"));
    }
    let event = string(vm, &c.arg(1))?;
    let o = crate::dom::events::forwarded_handler_target(vm, o, &event);
    let v = c.arg(2);
    let handler = if v.is_object() { v } else { Value::Null };
    crate::dom::events::set_event_handler(vm, o, &event, handler);
    Ok(Value::Undefined)
}

pub(crate) fn n_scroll(vm: &mut Vm, _c: &CallCtx<'_>) -> JsResult<Value> {
    let (x, y) = host(vm).map_or((0.0, 0.0), |h| h.scroll_offset());
    Ok(numbers(vm, &[x, y]))
}

/// `N.scrollTo(x, y, snap)`: scrolls the document (`snap`: a
/// [`ScrollSnap`] code, absent: 1).
fn n_scroll_to(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let x = num(vm, &c.arg(0))?;
    let y = num(vm, &c.arg(1))?;
    let snap = snap_arg(vm, &c.arg(2))?;
    if let (Some(h), Some(doc)) = (host(vm), document(vm)) {
        let env = env(vm);
        let dom = env.dom.borrow();
        h.scroll_to(&dom, doc, x, y, snap);
        crate::observers::set_observations_due(&env);
    }
    Ok(Value::Undefined)
}

fn snap_arg(vm: &mut Vm, v: &Value) -> JsResult<ScrollSnap> {
    Ok(match v {
        Value::Undefined => ScrollSnap::End,
        v => ScrollSnap::from_code(num(vm, v)?),
    })
}

/// The element argument `v`, if it is an element of the window's
/// document that is connected.
fn own_element(vm: &mut Vm, v: &Value, doc: NodeId) -> Option<NodeId> {
    let node = node_arg(vm, v)?;
    let env = env(vm);
    let dom = env.dom.borrow();
    (dom.contains(node) && dom.is_connected(node) && dom.node_document(node) == doc).then_some(node)
}

/// `N.scrollElement(el, x, y, snap)`: scrolls a scroll container.
fn n_scroll_element(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let Some(node) = node_arg(vm, &c.arg(0)) else {
        return Ok(Value::Undefined);
    };
    let x = num(vm, &c.arg(1))?;
    let y = num(vm, &c.arg(2))?;
    let snap = snap_arg(vm, &c.arg(3))?;
    if let (Some(h), Some(doc)) = (host(vm), document(vm)) {
        let env = env(vm);
        let dom = env.dom.borrow();
        if dom.contains(node) && dom.is_connected(node) && dom.node_document(node) == doc {
            h.scroll_element(&dom, doc, node, x, y, snap);
            crate::observers::set_observations_due(&env);
        }
    }
    Ok(Value::Undefined)
}

/// `N.snapPosition(el, x, y, snap)`: `[x, y]` where a scroll of `el`
/// (`null`: the document) to `(x, y)` would end.
fn n_snap_position(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let x = num(vm, &c.arg(1))?;
    let y = num(vm, &c.arg(2))?;
    let snap = snap_arg(vm, &c.arg(3))?;
    let mut out = (x, y);
    if let (Some(h), Some(doc)) = (host(vm), document(vm)) {
        let node = match c.arg(0) {
            Value::Null | Value::Undefined => None,
            v => match own_element(vm, &v, doc) {
                Some(n) => Some(n),
                None => return Ok(numbers(vm, &[x, y])),
            },
        };
        let env = env(vm);
        let dom = env.dom.borrow();
        out = h.snap_position(&dom, doc, node, x, y, snap);
    }
    Ok(numbers(vm, &[out.0, out.1]))
}

/// `N.scrollStyle(el)`: `[padding top, right, bottom, left, margin top,
/// right, bottom, left, smooth, scroll container]` of an element (see
/// [`ViewHost::scroll_style`]), or `null`.
fn n_scroll_style(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let (Some(h), Some(doc)) = (host(vm), document(vm)) else {
        return Ok(Value::Null);
    };
    let Some(node) = own_element(vm, &c.arg(0), doc) else {
        return Ok(Value::Null);
    };
    let s = {
        let env = env(vm);
        let dom = env.dom.borrow();
        h.scroll_style(&dom, doc, node)
    };
    let Some(s) = s else {
        return Ok(Value::Null);
    };
    let mut v = Vec::with_capacity(10);
    v.extend(s.padding);
    v.extend(s.margin);
    v.push(f64::from(u8::from(s.smooth)));
    v.push(f64::from(u8::from(s.container)));
    Ok(numbers(vm, &v))
}

/// Marks the web API (argument `i`, else `default`) that forces the style
/// or layout work of a query, for traces.
fn forced(c: &CallCtx<'_>, i: usize, default: &'static str) -> rustomium_base::trace::ForcedBy {
    rustomium_base::trace::forced_by(|| match c.arg(i) {
        Value::String(s) => std::borrow::Cow::Owned(s.to_rust_string()),
        _ => std::borrow::Cow::Borrowed(default),
    })
}

fn n_document_size(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let _forced = forced(c, 0, "document size");
    let size = match (host(vm), document(vm)) {
        (Some(h), Some(doc)) => {
            let env = env(vm);
            let dom = env.dom.borrow();
            h.document_size(&dom, doc)
        }
        _ => (0.0, 0.0),
    };
    Ok(numbers(vm, &[size.0, size.1]))
}

fn n_metrics(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let Some(node) = node_arg(vm, &c.arg(0)) else {
        return Ok(Value::Null);
    };
    let _forced = forced(c, 1, "element metrics");
    let m = match (host(vm), document(vm)) {
        (Some(h), Some(doc)) => {
            let env = env(vm);
            let dom = env.dom.borrow();
            if dom.contains(node) && dom.is_connected(node) && in_page(&env, &dom, node, doc) {
                h.element_metrics(&dom, doc, node).or_else(|| {
                    let b = svg_box(&*h, &dom, doc, node)?;
                    Some(ElementMetrics {
                        border_boxes: vec![b],
                        ..ElementMetrics::default()
                    })
                })
            } else {
                None
            }
        }
        _ => None,
    };
    let Some(m) = m else {
        return Ok(Value::Null);
    };
    let o = vm.new_object();
    let boxes: Vec<Value> = m.border_boxes.iter().map(|&r| rect_array(vm, r)).collect();
    let boxes = Value::Object(vm.new_array(boxes));
    set(vm, o, "boxes", boxes.clone());
    let client = match &m.client_boxes {
        Some(c) => {
            let list: Vec<Value> = c.iter().map(|&r| rect_array(vm, r)).collect();
            Value::Object(vm.new_array(list))
        }
        None => boxes,
    };
    set(vm, o, "clientBoxes", client);
    let border = numbers(vm, &m.border_widths);
    set(vm, o, "border", border);
    let padding = match m.padding_box {
        Some(r) => rect_array(vm, r),
        None => Value::Null,
    };
    set(vm, o, "padding", padding);
    let scroll = numbers(vm, &[m.scroll_size.0, m.scroll_size.1]);
    set(vm, o, "scroll", scroll);
    let pos = numbers(vm, &[m.scroll_offset.0, m.scroll_offset.1]);
    set(vm, o, "scrollPos", pos);
    let parent = match m.offset_parent {
        Some(p) => crate::wrap(vm, p),
        None => Value::Null,
    };
    set(vm, o, "offsetParent", parent);
    set(vm, o, "fixed", Value::Bool(m.fixed));
    set(vm, o, "inline", Value::Bool(m.inline));
    Ok(Value::Object(o))
}

/// The bounding box of an element inside an inline `<svg>`, which has no
/// CSS box: its object bounding box in document coordinates.
fn svg_box(h: &dyn ViewHost, dom: &Dom, doc: NodeId, node: NodeId) -> Option<RectF> {
    let e = dom.element(node)?;
    if e.namespace != Some(rustomium_dom::Namespace::Svg) || &*e.local_name == "svg" {
        return None;
    }
    h.svg_geometry(dom, doc, node)
        .filter(|g| g.rendered)?
        .document_box()
}

/// `N.svgGeometry(node, what)`: where an SVG element is, or `null` if it
/// is not rendered: its bounding box (0; empty without one), the matrix to
/// the nearest viewport (1) or to the document (2), or the characters of
/// text (3): the computed length, then 9 numbers per character
/// ([`SvgTextGeometry::chars`]); or its bounding box if it is drawn where it
/// is (4); its zoom (5); or, of its characters, how many there are (6), the
/// computed length (7), the numbers of the one at the next argument (8), or
/// the sum of the advances from the one at the next argument to before the
/// one at that after it (9).
pub(crate) fn n_svg_geometry(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let Some(node) = node_arg(vm, &c.arg(0)) else {
        return Ok(Value::Null);
    };
    let what = num(vm, &c.arg(1))?;
    let _forced = rustomium_base::trace::forced_by(|| "SVG geometry".into());
    let g = match (host(vm), document(vm)) {
        (Some(h), Some(doc)) => {
            let env = env(vm);
            let dom = env.dom.borrow();
            if dom.contains(node) && dom.is_connected(node) && in_page(&env, &dom, node, doc) {
                h.svg_geometry(&dom, doc, node)
            } else {
                None
            }
        }
        _ => None,
    };
    let Some(g) = g else {
        return Ok(Value::Null);
    };
    Ok(match what as u32 {
        0 => numbers(vm, &g.bbox.unwrap_or_default()),
        // (Only drawn characters have positions.)
        3 | 6..=9 if !g.rendered => return Ok(Value::Null),
        n @ 6..=9 => {
            let (from, to) = (num(vm, &c.arg(2))? as usize, num(vm, &c.arg(3))? as usize);
            let t = g.text.unwrap_or_default();
            match n {
                6 => Value::Number(t.chars.len() as f64),
                7 => Value::Number(t.length),
                8 => match t.chars.get(from) {
                    Some(ch) => numbers(vm, ch),
                    None => Value::Null,
                },
                _ => {
                    let part = t.chars.get(from..to.min(t.chars.len()));
                    Value::Number(part.unwrap_or_default().iter().map(|c| c[8]).sum())
                }
            }
        }
        4 => match g.bbox.filter(|_| g.rendered) {
            Some(b) => numbers(vm, &b),
            None => return Ok(Value::Null),
        },
        5 => return Ok(Value::Number(g.zoom)),
        1 => numbers(vm, &g.to_viewport),
        2 => numbers(vm, &g.to_document),
        _ => {
            let t = g.text.unwrap_or_default();
            let mut all = vec![t.length];
            all.extend(t.chars.iter().flatten());
            numbers(vm, &all)
        }
    })
}

/// `N.geometry(node, query, name)`: the numbers of one
/// [`GeometryQuery`] (by its code) as an array, or `null` when it has no
/// answer; `name` is the web API asking (for traces). For
/// [`GeometryQuery::Offset`]: `[x, y, fixed, offsetParent]`.
fn n_geometry(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let Some(node) = node_arg(vm, &c.arg(0)) else {
        return Ok(Value::Null);
    };
    let query = match c.arg(1) {
        Value::Number(n) if n >= 0.0 => GeometryQuery::from_code(n as u32),
        _ => None,
    };
    let Some(query) = query else {
        return Ok(Value::Null);
    };
    let _forced = forced(c, 2, "element geometry");
    let g = match (host(vm), document(vm)) {
        (Some(h), Some(doc)) => {
            let env = env(vm);
            let dom = env.dom.borrow();
            if dom.contains(node) && dom.is_connected(node) && in_page(&env, &dom, node, doc) {
                h.element_geometry(&dom, doc, node, query).or_else(|| {
                    if query != GeometryQuery::ClientBounds {
                        return None;
                    }
                    let b = svg_box(&*h, &dom, doc, node)?;
                    Some(Geometry {
                        values: [b.x, b.y, b.width, b.height],
                        ..Geometry::default()
                    })
                })
            } else {
                None
            }
        }
        _ => None,
    };
    let Some(g) = g else {
        return Ok(Value::Null);
    };
    let v = g.values;
    Ok(match query {
        GeometryQuery::ClientBounds | GeometryQuery::BorderBounds | GeometryQuery::ClientBox => {
            numbers(vm, &v)
        }
        GeometryQuery::ScrollSize | GeometryQuery::ScrollOffset | GeometryQuery::PaddingOrigin => {
            numbers(vm, &v[..2])
        }
        GeometryQuery::Offset => {
            let parent = match g.offset_parent {
                Some(p) => crate::wrap(vm, p),
                None => Value::Null,
            };
            Value::Object(vm.new_array(vec![
                Value::Number(v[0]),
                Value::Number(v[1]),
                Value::Bool(g.fixed),
                parent,
                Value::Number(if v[2] > 0.0 { v[2] } else { 1.0 }),
            ]))
        }
    })
}

fn n_hit(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let x = num(vm, &c.arg(0))?;
    let y = num(vm, &c.arg(1))?;
    let _forced = forced(c, 2, "hit test");
    let hit = match (host(vm), document(vm)) {
        (Some(h), Some(doc)) => {
            let env = env(vm);
            let dom = env.dom.borrow();
            // Inert nodes are not hit-testable: the point hits their nearest
            // non-inert ancestor.
            let mut hit = h.hit_test(&dom, doc, x, y).filter(|&n| dom.contains(n));
            while let Some(n) = hit.filter(|&n| dom.is_inert(n)) {
                hit = dom.parent(n);
            }
            hit
        }
        _ => None,
    };
    Ok(match hit {
        Some(n) => crate::wrap(vm, n),
        None => Value::Null,
    })
}

fn n_style(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let Some(node) = node_arg(vm, &c.arg(0)) else {
        return Ok(Value::Object(vm.new_array(Vec::new())));
    };
    let pseudo = match c.arg(1) {
        Value::String(s) => Some(s.to_rust_string()),
        _ => None,
    };
    // Third argument `false`: no layout-dependent value is needed; `null`:
    // the computed values, whatever layout made of them.
    let layout = !matches!(c.arg(2), Value::Bool(false));
    let _forced = rustomium_base::trace::forced_by(|| "getComputedStyle".into());
    let pairs = match (host(vm), document(vm)) {
        (Some(h), Some(doc)) => {
            let env = env(vm);
            let dom = env.dom.borrow();
            if dom.contains(node) && dom.is_connected(node) && in_page(&env, &dom, node, doc) {
                if matches!(c.arg(2), Value::Null) {
                    h.computed_values(&dom, doc, node)
                } else if layout {
                    h.computed_style(&dom, doc, node, pseudo.as_deref())
                } else {
                    h.computed_style_without_layout(&dom, doc, node, pseudo.as_deref())
                }
            } else {
                Vec::new()
            }
        }
        _ => Vec::new(),
    };
    // (The shorthands come after a `null`.)
    let (pairs, shorthands): (Vec<_>, Vec<_>) = pairs
        .into_iter()
        .partition(|(k, _)| rustomium_style::properties::ShorthandId::from_name(k).is_none());
    let mut flat = Vec::with_capacity((pairs.len() + shorthands.len()) * 2 + 1);
    for (k, v) in pairs {
        flat.push(Value::str(&k));
        flat.push(Value::str(&v));
    }
    if !shorthands.is_empty() {
        flat.push(Value::Null);
        for (k, v) in shorthands {
            flat.push(Value::str(&k));
            flat.push(Value::str(&v));
        }
    }
    Ok(Value::Object(vm.new_array(flat)))
}

/// `innerText` of `node`: the host's rendered text, or the text content
/// when `node` is not being rendered (or nothing is rendered at all).
pub(crate) fn inner_text(vm: &Vm, node: NodeId) -> String {
    if let (Some(h), Some(doc)) = (host(vm), document(vm)) {
        let _forced = rustomium_base::trace::forced_by(|| "innerText".into());
        let env = env(vm);
        let dom = env.dom.borrow();
        if dom.contains(node)
            && dom.is_connected(node)
            && in_page(&env, &dom, node, doc)
            && let Some(text) = h.inner_text(&dom, doc, node)
        {
            return text;
        }
        return dom.text_content(node).unwrap_or_default();
    }
    crate::dom::node::with_dom(vm, |d| d.text_content(node).unwrap_or_default())
}

/// `styleProp(node, pseudo, layout, name)`: one computed value, or
/// `undefined` (see [`ViewHost::computed_style_property`]).
fn n_style_prop(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let Some(node) = node_arg(vm, &c.arg(0)) else {
        return Ok(Value::Undefined);
    };
    let pseudo = match c.arg(1) {
        Value::String(s) => Some(s.to_rust_string()),
        _ => None,
    };
    let layout = !matches!(c.arg(2), Value::Bool(false));
    let name = string(vm, &c.arg(3))?;
    let name = rustomium_style::properties::alias(&name).to_owned();
    let _forced = rustomium_base::trace::forced_by(|| format!("getComputedStyle: {name}").into());
    let value = match (host(vm), document(vm)) {
        (Some(h), Some(doc)) => {
            let env = env(vm);
            let dom = env.dom.borrow();
            if dom.contains(node) && dom.is_connected(node) && in_page(&env, &dom, node, doc) {
                h.computed_style_property(&dom, doc, node, pseudo.as_deref(), &name, layout)
            } else {
                None
            }
        }
        _ => None,
    };
    Ok(value.map_or(Value::Undefined, |v| Value::str(&v)))
}

fn n_media(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    use rustomium_style::computed::{ColorScheme, Device};
    use rustomium_style::media::{MediaContext, MediaQueryList};
    let q = string(vm, &c.arg(0))?;
    let h = host(vm);
    let v = h.as_ref().map(|h| h.viewport()).unwrap_or_default();
    // `device-*` features: the screen (the viewport when unknown).
    let screen = h
        .and_then(|h| h.screen())
        .map(|s| (s.screen.width as f32, s.screen.height as f32));
    let media = MediaContext {
        device: Device {
            viewport_width: v.width as f32,
            viewport_height: v.height as f32,
            device_pixel_ratio: if v.device_pixel_ratio > 0.0 {
                v.device_pixel_ratio as f32
            } else {
                1.0
            },
            color_scheme: if v.dark {
                ColorScheme::Dark
            } else {
                ColorScheme::Light
            },
        },
        scripting: true,
        screen,
        print: rustomium_style::media::print_media(),
    };
    Ok(Value::Bool(MediaQueryList::parse_str(&q).evaluate(&media)))
}

/// `N.cssSupports(property, value)`: `CSS.supports()` with two arguments,
/// by the style crate's parser.
fn n_css_supports(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let property = string(vm, &c.arg(0))?;
    let value = string(vm, &c.arg(1))?;
    Ok(Value::Bool(
        rustomium_style::stylesheet::supports_property_value(&property, &value),
    ))
}

/// `N.cssRegisterProperty(document, name, syntax, inherits, initialValue)`:
/// `CSS.registerProperty()` (`initialValue` `null` when absent). Returns 0
/// when registered, 1 for an invalid registration (`SyntaxError`), 2 when
/// the name is already registered (`InvalidModificationError`).
fn n_css_register_property(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let Some(doc) = node_arg(vm, &c.arg(0)) else {
        return Ok(Value::Number(1.0));
    };
    let name = string(vm, &c.arg(1))?;
    let syntax = string(vm, &c.arg(2))?;
    let inherits = c.arg(3).to_boolean();
    let initial = match c.arg(4) {
        Value::Null | Value::Undefined => None,
        v => Some(string(vm, &v)?),
    };
    if rustomium_style::registry::PropertyRegistration::new(
        &name,
        &syntax,
        inherits,
        initial.as_deref(),
    )
    .is_err()
    {
        return Ok(Value::Number(1.0));
    }
    let added = crate::dom::node::with_dom_mut(vm, |d| {
        d.register_property(
            doc,
            rustomium_dom::PropertyRegistrationText {
                name,
                syntax,
                inherits,
                initial_value: initial,
            },
        )
    });
    Ok(Value::Number(if added { 0.0 } else { 2.0 }))
}

/// `N.cssPropertyRule(text)`: the descriptors of a valid `@property` rule
/// as `[name, syntax, inherits, initialValue | null]`, or `null` when the
/// rule is invalid (and dropped by the parser).
pub(crate) fn n_css_property_rule(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    use rustomium_style::stylesheet::{CssRule, Origin, Stylesheet};
    let text = string(vm, &c.arg(0))?;
    let sheet = Stylesheet::parse(&text, Origin::Author, None);
    let Some(CssRule::Property(r)) = sheet.rules.first() else {
        return Ok(Value::Null);
    };
    let initial = match &r.initial_text {
        Some(t) => Value::str(t),
        None => Value::Null,
    };
    let items = vec![
        Value::str(&r.name),
        Value::str(&r.syntax_text),
        Value::Bool(r.inherits),
        initial,
    ];
    Ok(Value::Object(vm.new_array(items)))
}

/// `N.cssSupportsCondition(text)`: `CSS.supports(conditionText)`.
fn n_css_supports_condition(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let text = string(vm, &c.arg(0))?;
    Ok(Value::Bool(
        rustomium_style::stylesheet::supports_condition_text(&text),
    ))
}

/// `N.cssAttributeNames()`: the attributes of `CSSStyleDeclaration` as a
/// flat array of `[property, attribute]` pairs, in definition order: for
/// every property the style crate parses, its camel-cased name (`-moz-x` →
/// `MozX`), for `-webkit-x` also `webkitX`, and for a name with a dash the
/// name itself.
fn n_css_attribute_names(vm: &mut Vm, _c: &CallCtx<'_>) -> JsResult<Value> {
    let mut out = Vec::new();
    for prop in rustomium_style::properties::property_names() {
        let p = Value::str(prop);
        out.push(p.clone());
        out.push(Value::str(&css_camel(prop)));
        if let Some(rest) = prop.strip_prefix('-')
            && rest.starts_with("webkit-")
        {
            out.push(p.clone());
            out.push(Value::str(&css_camel(rest)));
        }
        if prop.contains('-') {
            out.push(p.clone());
            out.push(p);
        }
    }
    Ok(Value::Object(vm.new_array(out)))
}

/// `name.replace(/-([a-z])/g, (_, c) => c.toUpperCase())`.
fn css_camel(name: &str) -> String {
    let mut out = String::with_capacity(name.len());
    let mut chars = name.chars().peekable();
    while let Some(c) = chars.next() {
        match chars.peek() {
            Some(&n) if c == '-' && n.is_ascii_lowercase() => {
                out.push(n.to_ascii_uppercase());
                chars.next();
            }
            _ => out.push(c),
        }
    }
    out
}

fn n_resolve(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let input = string(vm, &c.arg(0))?;
    let base = match c.arg(1) {
        Value::String(s) => s.to_rust_string(),
        _ => document_base(vm),
    };
    let resolved = rustomium_url::Url::parse(&base)
        .ok()
        .and_then(|b| b.join(input.trim()).ok())
        .or_else(|| rustomium_url::Url::parse(input.trim()).ok());
    Ok(match resolved {
        Some(u) => Value::str(&u.href()),
        None => Value::Null,
    })
}

fn url_parts(vm: &mut Vm, u: &rustomium_url::Url) -> Value {
    let parts = [
        u.href(),
        u.protocol(),
        u.username().to_owned(),
        u.password().to_owned(),
        u.host_with_port(),
        u.hostname(),
        u.port_string(),
        u.pathname(),
        u.search(),
        u.hash(),
        u.origin().ascii_serialization(),
    ];
    let values = parts.iter().map(|s| Value::str(s)).collect();
    Value::Object(vm.new_array(values))
}

/// Parses a URL into its components for the prelude's `URL` class:
/// `[href, protocol, username, password, host, hostname, port, pathname,
/// search, hash, origin]`, or `null` if it is invalid.
fn n_parse_url(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let input = string(vm, &c.arg(0))?;
    let parsed = match c.arg(1) {
        Value::Undefined | Value::Null => rustomium_url::Url::parse(&input).ok(),
        b => {
            let base = string(vm, &b)?;
            rustomium_url::Url::parse(&base)
                .ok()
                .and_then(|b| b.join(&input).ok())
        }
    };
    Ok(match parsed {
        Some(u) => url_parts(vm, &u),
        None => Value::Null,
    })
}

/// `N.setUrlPart(href, part, value)`: the components after a URL setter.
fn n_set_url_part(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let href = string(vm, &c.arg(0))?;
    let part = string(vm, &c.arg(1))?;
    let value = string(vm, &c.arg(2))?;
    let Ok(mut u) = rustomium_url::Url::parse(&href) else {
        return Ok(Value::Null);
    };
    match part.as_str() {
        "href" => {
            if u.set_href(&value).is_err() {
                return Ok(Value::Null);
            }
        }
        "protocol" => u.set_protocol(&value),
        "username" => u.set_username(&value),
        "password" => u.set_password(&value),
        "host" => u.set_host(&value),
        "hostname" => u.set_hostname(&value),
        "port" => u.set_port(&value),
        "pathname" => u.set_pathname(&value),
        "search" => u.set_search(&value),
        "hash" => u.set_hash(&value),
        _ => {}
    }
    Ok(url_parts(vm, &u))
}

/// `N.formParse(string)`: `application/x-www-form-urlencoded` pairs,
/// flattened.
fn n_form_parse(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let input = string(vm, &c.arg(0))?;
    let mut flat = Vec::new();
    for (k, v) in rustomium_url::form_urlencoded::parse(input.as_bytes()) {
        flat.push(Value::str(&k));
        flat.push(Value::str(&v));
    }
    Ok(Value::Object(vm.new_array(flat)))
}

/// `N.formSerialize(flatPairs)`.
fn n_form_serialize(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let pairs = headers_of(vm, &c.arg(0))?;
    let s = rustomium_url::form_urlencoded::serialize(
        pairs.iter().map(|(k, v)| (k.as_str(), v.as_str())),
    );
    Ok(Value::str(&s))
}

/// The `base` element with an `href` that sets a document's base URL, by
/// document, with the DOM version it was found at.
#[derive(Debug)]
pub(crate) struct BaseCache {
    document: NodeId,
    version: u64,
    base: Option<NodeId>,
}

fn is_base(dom: &rustomium_dom::Dom, n: NodeId) -> bool {
    dom.contains(n) && dom.is_html_element(n, "base") && dom.has_attribute(n, "href")
}

/// The first `base` element with an `href` in `doc` (scripts resolve URLs
/// all the time; finding it walks the whole document). The answer is kept
/// across DOM changes that cannot change it: no inserted subtree holds a
/// `base` element and no `base` element changed; a removed `base` element
/// is noticed when the cached answer is checked.
fn base_element(
    cache: &mut Vec<BaseCache>,
    dom: &rustomium_dom::Dom,
    doc: NodeId,
) -> Option<NodeId> {
    let find = || {
        dom.descendants(doc)
            .find(|&n| dom.is_html_element(n, "base") && dom.has_attribute(n, "href"))
    };
    let version = dom.version();
    let known = cache.iter().position(|c| c.document == doc);
    let reuse = known.is_some_and(|i| {
        let c = &cache[i];
        if c.version != version {
            let Some(changes) = dom.changes_since(c.version) else {
                return false;
            };
            let base_tag = |n: NodeId| dom.contains(n) && dom.is_html_element(n, "base");
            let unaffected = changes.len() <= 1024
                && changes.iter().all(|(_, ch)| match *ch {
                    rustomium_dom::DomChange::Data(n) => c.base != Some(n) && !base_tag(n),
                    rustomium_dom::DomChange::Children(_)
                    | rustomium_dom::DomChange::Removed { .. } => true,
                    rustomium_dom::DomChange::Inserted(n) => {
                        !dom.contains(n) || !dom.descendants(n).any(&base_tag)
                    }
                });
            if !unaffected {
                return false;
            }
        }
        c.base.is_none_or(|b| is_base(dom, b) && dom.root(b) == doc)
    });
    if reuse {
        let c = &mut cache[known?];
        c.version = version;
        return c.base;
    }
    let base = find();
    let found = BaseCache {
        document: doc,
        version,
        base,
    };
    match known {
        Some(i) => cache[i] = found,
        None => {
            // (A page and its frames.)
            cache.truncate(15);
            cache.insert(0, found);
        }
    }
    base
}

/// The document's base URL (`<base href>` aware).
pub(crate) fn document_base(vm: &Vm) -> String {
    let env = env(vm);
    // A frame's scripts resolve URLs (fetch, XMLHttpRequest, ...) against
    // their own document, not the page's.
    if let Some(w) = crate::frames::current_window(vm)
        && w.frame.is_some()
        && let Some(doc) = w.document.get()
    {
        return crate::dom::document::document_base_url(vm, doc);
    }
    let url = env.url.borrow().clone();
    let Some(doc) = env.document() else {
        return url;
    };
    if !env.dom.borrow().contains(doc) {
        return url;
    }
    base_element_url(vm, doc, &url).unwrap_or(url)
}

/// The base URL the `base` element of `doc` sets, parsed against
/// `fallback`: `None` without one, and if it is refused.
pub(crate) fn base_element_url(vm: &Vm, doc: NodeId, fallback: &str) -> Option<String> {
    let env = env(vm);
    let (element, href) = {
        let dom = env.dom.borrow();
        let element = base_element(&mut env.lookups.base.borrow_mut(), &dom, doc)?;
        (element, dom.get_attribute(element, "href")?.to_owned())
    };
    let url = rustomium_url::Url::parse(fallback).ok()?;
    let url = url.join(href.trim()).ok()?;
    let refused = matches!(url.scheme(), "data" | "javascript")
        || crate::csp::from_script(vm, |env| crate::csp::base_refused(env, element, &url));
    (!refused).then(|| url.href())
}

pub(crate) fn bytes_of(vm: &mut Vm, v: &Value) -> JsResult<Option<Vec<u8>>> {
    match v {
        Value::Undefined | Value::Null => Ok(None),
        Value::Object(o) => {
            let o = *o;
            match &vm.obj_for_kind(o).kind {
                ObjectKind::ArrayBuffer(b) => {
                    Ok(Some(b.bytes.get().map(<[u8]>::to_vec).unwrap_or_default()))
                }
                _ => {
                    let s = string(vm, v)?;
                    Ok(Some(s.into_bytes()))
                }
            }
        }
        other => Ok(Some(string(vm, other)?.into_bytes())),
    }
}

fn headers_of(vm: &mut Vm, v: &Value) -> JsResult<Vec<(String, String)>> {
    let mut out = Vec::new();
    if let Value::Object(o) = v {
        let o = *o;
        let len = vm.get(o, &PropertyKey::from_static("length"), v)?;
        let len = vm.to_number(&len)?;
        let len = if len.is_finite() { len as usize } else { 0 };
        let mut i = 0;
        while i + 1 < len {
            let k = vm.get(o, &PropertyKey::from(i as u32), v)?;
            let val = vm.get(o, &PropertyKey::from((i + 1) as u32), v)?;
            out.push((string(vm, &k)?, string(vm, &val)?));
            i += 2;
        }
    }
    Ok(out)
}

/// Reads the request arguments; the cache mode is argument `cache_arg`.
pub(crate) fn net_request_from_args(
    vm: &mut Vm,
    c: &CallCtx<'_>,
    cache_arg: usize,
) -> JsResult<NetRequest> {
    let method = string(vm, &c.arg(0))?;
    let url = string(vm, &c.arg(1))?;
    let headers = headers_of(vm, &c.arg(2))?;
    let body = bytes_of(vm, &c.arg(3))?;
    let mode = match c.arg(4) {
        Value::String(s) => s.to_rust_string(),
        _ => "cors".into(),
    };
    let credentials = match c.arg(5) {
        Value::String(s) => s.to_rust_string(),
        _ => "same-origin".into(),
    };
    let cache = match c.arg(cache_arg) {
        Value::String(s) => s.to_rust_string(),
        _ => "default".into(),
    };
    let client = crate::frames::current_window(vm)
        .and_then(|w| w.document.get())
        .and_then(|d| {
            env(vm)
                .dom
                .borrow()
                .document_data(d)
                .and_then(|dd| dd.url.as_ref().map(|u| u.to_string()))
        })
        .unwrap_or_default();
    Ok(NetRequest {
        method,
        url,
        headers,
        body,
        mode,
        credentials,
        cache,
        client,
        ..NetRequest::default()
    })
}

/// `N.net(method, url, headers, body, mode, credentials, callback,
/// cache)`: starts a request; returns its id. `callback(error, response)`
/// is called from a task later (`deliver_net_response`).
fn n_net(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let mut request = net_request_from_args(vm, c, 7)?;
    let refused = crate::csp::connect(vm, &mut request.url, &mut request.csp);
    let callback = c.arg(6);
    let env = env(vm);
    let id = {
        let mut st = env.state.borrow_mut();
        st.next_net_id += 1;
        let id = st.next_net_id;
        st.net_callbacks.push((id, callback));
        id
    };
    let begun = crate::loadtiming::Started::now(vm, &request.url, "xmlhttprequest");
    if refused {
        env.state
            .borrow_mut()
            .net_failures
            .push((id, crate::csp::CONNECTION_REFUSED.into()));
        return Ok(Value::Number(id as f64));
    }
    let started = host(vm).is_some_and(|h| h.net_request(id, request));
    if started {
        env.state.borrow_mut().net_starts.insert(id, begun);
    } else {
        // Fail asynchronously, like a network error.
        env.state
            .borrow_mut()
            .net_failures
            .push((id, "network requests are not available".into()));
    }
    Ok(Value::Number(id as f64))
}

/// `N.netSync(method, url, headers, body, mode, credentials, cache)`: a
/// blocking request; returns a response object or throws a string.
fn n_net_sync(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let mut request = net_request_from_args(vm, c, 6)?;
    if crate::csp::connect(vm, &mut request.url, &mut request.csp) {
        return Ok(Value::str(crate::csp::CONNECTION_REFUSED));
    }
    let begun = crate::loadtiming::Started::now(vm, &request.url, "xmlhttprequest");
    let mut result = match host(vm) {
        Some(h) => h.net_request_sync(request),
        None => Err("network requests are not available".into()),
    };
    match &mut result {
        Ok(r) => begun.answered(&env(vm), r),
        Err(_) => begun.ended(&env(vm), None),
    }
    match result {
        Ok(r) => Ok(response_object(vm, r)),
        Err(e) => Ok(Value::str(&e)),
    }
}

fn n_net_abort(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let id = num(vm, &c.arg(0))? as u64;
    let env = env(vm);
    env.state
        .borrow_mut()
        .net_callbacks
        .retain(|(i, _)| *i != id);
    let begun = env.state.borrow_mut().net_starts.remove(&id);
    if let Some(begun) = begun {
        begun.ended(&env, None);
    }
    if let Some(h) = host(vm) {
        h.net_abort(id);
    }
    Ok(Value::Undefined)
}

fn array_buffer(vm: &mut Vm, bytes: Vec<u8>) -> Value {
    let proto = vm.current_realm().intrinsics.array_buffer_prototype;
    Value::Object(vm.new_object_with(
        Some(proto),
        ObjectKind::ArrayBuffer(Box::new(ArrayBufferData {
            bytes: Some(bytes).into(),
            max_len: None,
            shared: false,
            detach_key: Value::Undefined,
        })),
    ))
}

fn response_object(vm: &mut Vm, r: NetResponse) -> Value {
    let o = vm.new_object();
    vm.root(&Value::Object(o));
    set(vm, o, "status", Value::Number(f64::from(r.status)));
    set(vm, o, "statusText", Value::str(&r.status_text));
    set(vm, o, "url", Value::str(&r.url));
    set(vm, o, "redirected", Value::Bool(r.redirected));
    set(vm, o, "type", Value::str(&r.kind));
    let mut flat = Vec::with_capacity(r.headers.len() * 2);
    for (k, v) in &r.headers {
        flat.push(Value::str(k));
        flat.push(Value::str(v));
    }
    let headers = Value::Object(vm.new_array(flat));
    set(vm, o, "headers", headers);
    let text = String::from_utf8_lossy(&r.body).into_owned();
    set(vm, o, "text", Value::str(&text));
    let buffer = array_buffer(vm, r.body);
    set(vm, o, "buffer", buffer);
    Value::Object(o)
}

/// Delivers the response (or network error) of request `id` to its
/// callback. Call at a quiescent point (as a task); exceptions are reported.
pub fn deliver_net_response(
    vm: &mut Vm,
    id: u64,
    result: Result<NetResponse, String>,
) -> JsResult<()> {
    let mut result = Some(result);
    if crate::netstream::deliver_fallback(vm, id, &mut result) {
        return Ok(());
    }
    let Some(result) = result else {
        return Ok(());
    };
    let env = env(vm);
    let cb = {
        let mut st = env.state.borrow_mut();
        let i = st.net_callbacks.iter().position(|(i, _)| *i == id);
        i.map(|i| st.net_callbacks.remove(i).1)
    };
    let begun = env.state.borrow_mut().net_starts.remove(&id);
    let Some(cb) = cb else {
        return Ok(());
    };
    vm.root(&cb);
    let mut result = result;
    if let Some(begun) = begun {
        match &mut result {
            Ok(r) => begun.answered(&env, r),
            Err(_) => begun.ended(&env, None),
        }
    }
    let args = match result {
        Ok(r) => vec![Value::Null, response_object(vm, r)],
        Err(e) => vec![Value::str(&e), Value::Undefined],
    };
    if let Err(t) = vm.call(&cb, Value::Undefined, &args) {
        crate::dom::events::report_exception(vm, t)?;
    }
    Ok(())
}

/// Delivers requests that failed without reaching the host. Returns
/// whether any was delivered.
pub fn deliver_net_failures(vm: &mut Vm) -> JsResult<bool> {
    let failures = std::mem::take(&mut env(vm).state.borrow_mut().net_failures);
    let any = !failures.is_empty();
    for (id, reason) in failures {
        deliver_net_response(vm, id, Err(reason))?;
    }
    Ok(any)
}

fn n_navigate(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let url = string(vm, &c.arg(0))?;
    let replace = c.arg(1).to_boolean();
    navigate(vm, &url, replace);
    Ok(Value::Undefined)
}

/// Navigates the top-level window to `url` (from a nested browsing
/// context's cross-origin `location` setter).
pub fn navigate_top(vm: &mut Vm, url: &str) {
    let saved = vm.realm;
    if let Some(w) = env(vm).windows.borrow().first() {
        vm.realm = w.realm;
    }
    navigate(vm, url, false);
    vm.realm = saved;
}

/// Navigates the window to `url` (relative to the document base). Fragment
/// changes stay in the document.
pub fn navigate(vm: &mut Vm, url: &str, replace: bool) {
    let params = crate::navigation::NavParams {
        handling: if replace { "replace" } else { "auto" },
        ..Default::default()
    };
    navigate_with(vm, url, &params);
}

/// [`navigate`] with the navigation's history handling and initiator:
/// unless `params.hook` is false, the window's Navigation API sees the
/// navigation first (it handles same-document navigations itself and may
/// cancel or intercept the others).
pub fn navigate_with(vm: &mut Vm, url: &str, params: &crate::navigation::NavParams) {
    let base = document_base(vm);
    let Some(target) = rustomium_url::Url::parse(&base)
        .ok()
        .and_then(|b| b.join(url.trim()).ok())
    else {
        crate::dom::window::console_message(vm, "error", &format!("Invalid URL: {url}"));
        return;
    };
    let href = target.href();
    if crate::javascript_url::is_one(&href) {
        crate::javascript_url::navigate(vm, None, &href, params, false);
        return;
    }
    if params.hook {
        let realm = env(vm).windows.borrow().first().map(|w| w.realm);
        if let Some(realm) = realm
            && !crate::navigation::nav_hook(vm, realm, &href, params)
        {
            return;
        }
    }
    let replace = params.handling == "replace";
    if params.handling == "reload" {
        if let Some(h) = host(vm) {
            h.navigate(NavigationRequest::Reload);
        }
        return;
    }
    let current = env(vm).url.borrow().clone();
    let strip = |u: &str| u.split('#').next().unwrap_or(u).to_owned();
    let reloads = params.cross_document || params.posts();
    if !reloads && href.contains('#') && strip(&href) == strip(&current) {
        crate::dom::window::navigate_fragment(vm, &href, replace);
        if let Some(h) = host(vm) {
            h.navigate(NavigationRequest::UrlChanged { url: href, replace });
        }
        return;
    }
    if params.form.is_none() {
        crate::submission::superseded(&env(vm), crate::submission::Target::Top);
    }
    if let Some(h) = host(vm) {
        h.navigate(match &params.form {
            Some(form) => NavigationRequest::Submit {
                url: href,
                replace,
                submission: form.exported(),
            },
            None => NavigationRequest::Navigate { url: href, replace },
        });
    }
}

fn n_reload(vm: &mut Vm, _c: &CallCtx<'_>) -> JsResult<Value> {
    if let Some(h) = host(vm) {
        h.navigate(NavigationRequest::Reload);
    }
    Ok(Value::Undefined)
}

fn n_go(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let delta = num(vm, &c.arg(0))? as i32;
    if let Some(h) = host(vm) {
        if delta == 0 {
            h.navigate(NavigationRequest::Reload);
        } else {
            h.navigate(NavigationRequest::History(delta));
        }
    }
    Ok(Value::Undefined)
}

/// `N.setUrl(url, replace)` for `pushState` / `replaceState` (the URL is
/// already resolved and checked to be same-origin).
fn n_set_url(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let url = string(vm, &c.arg(0))?;
    let replace = c.arg(1).to_boolean();
    *env(vm).url.borrow_mut() = url.clone();
    if let Some(h) = host(vm) {
        h.navigate(NavigationRequest::UrlChanged { url, replace });
    }
    Ok(Value::Undefined)
}

/// `window.open(url)`: opens a new tab when the page has transient user
/// activation; returns whether it did.
pub fn open_window(vm: &mut Vm, url: &str) -> bool {
    let base = document_base(vm);
    let target = if url.trim().is_empty() {
        "about:blank".to_owned()
    } else {
        match rustomium_url::Url::parse(&base)
            .ok()
            .and_then(|b| b.join(url.trim()).ok())
        {
            Some(u) => u.href(),
            None => return false,
        }
    };
    if !may_open(vm, &target) {
        return false;
    }
    if let Some(h) = host(vm) {
        let submission = None;
        h.navigate(NavigationRequest::Open {
            url: target,
            submission,
        });
    }
    true
}

/// Whether the page may open a window for the URL `target` now; its user
/// activation is used up.
pub(crate) fn may_open(vm: &mut Vm, target: &str) -> bool {
    let Some(h) = host(vm) else {
        return false;
    };
    if target.to_ascii_lowercase().starts_with("javascript:") {
        return false;
    }
    // Sites the user allowed popups for skip the activation check.
    let allowed = h.permission_state(
        &env(vm)
            .windows
            .borrow()
            .first()
            .map(|w| w.origin.borrow().clone())
            .unwrap_or_default(),
        "popups",
    ) == crate::browser::PermissionState::Granted;
    if !allowed && !h.consume_user_activation() {
        h.popup_blocked(target);
        crate::dom::window::console_message(
            vm,
            "warn",
            &format!("Blocked opening '{target}' in a new window: no user gesture."),
        );
        return false;
    }
    true
}

pub(crate) fn n_trusted(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    if let Value::Object(o) = c.arg(0)
        && let Some(d) = vm
            .host_data_mut(o)
            .and_then(|h| h.payload_mut::<crate::dom::events::EventData>())
    {
        d.is_trusted = true;
    }
    Ok(Value::Undefined)
}

/// `N.dispatch(target, event)`: dispatches an event as the user agent
/// does (keeping `isTrusted`); returns whether it was not canceled.
pub(crate) fn n_dispatch(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let (Value::Object(t), Value::Object(e)) = (c.arg(0), c.arg(1)) else {
        return Ok(Value::Bool(true));
    };
    if !crate::dom::events::is_event_target(vm, t) {
        return Ok(Value::Bool(true));
    }
    let ready = vm
        .host_data(e)
        .and_then(|h| h.payload::<crate::dom::events::EventData>())
        .is_some_and(|d| d.initialized && !d.dispatching);
    if !ready {
        return Ok(Value::Bool(true));
    }
    crate::dom::events::dispatch(vm, t, e).map(Value::Bool)
}

/// `N.field(event, name)`: an event's stored init field.
fn n_field(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let name = string(vm, &c.arg(1))?;
    if let Value::Object(o) = c.arg(0)
        && let Some(d) = vm
            .host_data(o)
            .and_then(|h| h.payload::<crate::dom::events::EventData>())
    {
        return Ok(d
            .fields
            .iter()
            .find(|(n, _)| *n == name)
            .map_or(Value::Undefined, |(_, v)| v.clone()));
    }
    Ok(Value::Undefined)
}

fn n_focused(vm: &mut Vm, _c: &CallCtx<'_>) -> JsResult<Value> {
    Ok(match focused(vm) {
        Some(n) => crate::wrap(vm, n),
        None => Value::Null,
    })
}

/// The focused element of the main document, if it is still connected
/// and not inert (the focus fixup rule: an element that became inert, or
/// is outside a modal dialog shown since, loses the focus).
/// The host's `:hover` and `:active` elements.
pub fn pointer_state(vm: &Vm) -> (Option<NodeId>, Option<NodeId>) {
    host(vm).map_or((None, None), |h| h.pointer_state())
}

pub fn focused(vm: &Vm) -> Option<NodeId> {
    let env = env(vm);
    let f = env.state.borrow().focused?;
    let dom = env.dom.borrow();
    (dom.contains(f) && dom.is_connected(f) && !dom.is_inert(f)).then_some(f)
}

fn n_set_focused(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let n = node_arg(vm, &c.arg(0));
    env(vm).state.borrow_mut().focused = n;
    Ok(Value::Undefined)
}

fn n_version(vm: &mut Vm, _c: &CallCtx<'_>) -> JsResult<Value> {
    let env = env(vm);
    let v = env.dom.borrow().version();
    let g = env.state.borrow().layout_generation;
    Ok(Value::Number((v.wrapping_add(g) % (1 << 52)) as f64))
}

fn n_log(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let level = match string(vm, &c.arg(0))?.as_str() {
        "error" => "error",
        "warn" => "warn",
        "info" => "info",
        _ => "log",
    };
    let msg = string(vm, &c.arg(1))?;
    crate::dom::window::console_message(vm, level, &msg);
    Ok(Value::Undefined)
}

/// `N.setHook(name, fn)`: registers a prelude function the embedder calls
/// (`dispatchInput`, `viewportChanged`, `scrolled`). Only the main window's
/// registration is kept.
pub(crate) fn n_set_hook(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let env = env(vm);
    let main = env
        .windows
        .borrow()
        .first()
        .is_none_or(|w| w.realm == vm.realm);
    if !main {
        return Ok(Value::Undefined);
    }
    let name = string(vm, &c.arg(0))?;
    let f = c.arg(1);
    let mut st = env.state.borrow_mut();
    st.prelude_hooks.retain(|(n, _)| *n != name);
    st.prelude_hooks.push((name, f));
    Ok(Value::Undefined)
}

/// Calls a prelude hook registered with `N.setHook`; `None` if missing.
/// The page became hidden (`true`) or visible: queues a task (on the
/// user interaction task source) that runs HTML's "update the visibility
/// state" for the page's documents (the top-level document, then its
/// nested documents in this runtime): sets their visibility state and
/// fires `visibilitychange` at each one whose state changed.
pub fn set_page_hidden(vm: &mut Vm, hidden: bool) {
    let f = vm.new_native_with_slots(
        "updateVisibilityState",
        0,
        |vm: &mut Vm, c: &CallCtx<'_>| {
            let hidden = vm
                .native_slots(c.callee)
                .first()
                .is_some_and(Value::to_boolean);
            update_visibility_state(vm, hidden)?;
            Ok(Value::Undefined)
        },
        false,
        vec![Value::Bool(hidden)],
    );
    crate::dom::window::add_timer(vm, Value::Object(f), Vec::new(), 0.0, false);
}

/// HTML "update the visibility state" for every document of the page.
fn update_visibility_state(vm: &mut Vm, hidden: bool) -> JsResult<()> {
    let env = env(vm);
    {
        let mut st = env.state.borrow_mut();
        if st.hidden == hidden {
            return Ok(());
        }
        st.hidden = hidden;
    }
    let documents: Vec<NodeId> = env
        .windows
        .borrow()
        .iter()
        .filter_map(|w| w.document.get())
        .collect();
    drop(env);
    for doc in documents {
        if !env_contains(vm, doc) {
            continue;
        }
        let target = crate::rt::wrap_node(vm, doc);
        crate::dom::events::fire_event(vm, target, "visibilitychange", true, false)?;
    }
    Ok(())
}

fn env_contains(vm: &Vm, n: NodeId) -> bool {
    env(vm).dom.borrow().contains(n)
}

pub fn call_hook(vm: &mut Vm, name: &str, args: &[Value]) -> JsResult<Option<Value>> {
    let f = env(vm)
        .state
        .borrow()
        .prelude_hooks
        .iter()
        .find(|(n, _)| n == name)
        .map(|(_, f)| f.clone());
    let Some(f) = f else {
        return Ok(None);
    };
    match vm.call(&f, Value::Undefined, args) {
        Ok(v) => Ok(Some(v)),
        Err(oxide_js::vm::Throw::Halt(h)) => Err(oxide_js::vm::Throw::Halt(h)),
        Err(t) => {
            crate::dom::events::report_exception(vm, t)?;
            Ok(None)
        }
    }
}

/// The natives of `getComputedStyle()` (for `typedom.js`).
pub(crate) const STYLE_NATIVES: &[(&str, u32, oxide_js::vm::NativeFn)] =
    &[("style", 2, n_style), ("styleProp", 4, n_style_prop)];

const NATIVES: &[(&str, u32, oxide_js::vm::NativeFn)] = &[
    ("viewport", 0, n_viewport),
    ("screen", 0, n_screen),
    ("scroll", 0, n_scroll),
    ("touchPoints", 0, n_touch_points),
    ("setCustomStates", 2, n_set_custom_states),
    ("setHighlights", 1, n_set_highlights),
    ("handlerGet", 2, n_handler_get),
    ("handlerSet", 3, n_handler_set),
    ("scrollTo", 3, n_scroll_to),
    ("snapPosition", 4, n_snap_position),
    ("scrollStyle", 1, n_scroll_style),
    ("scrollElement", 4, n_scroll_element),
    ("docSize", 0, n_document_size),
    ("metrics", 1, n_metrics),
    ("geometry", 2, n_geometry),
    ("hit", 2, n_hit),
    ("style", 2, n_style),
    ("styleProp", 4, n_style_prop),
    ("media", 1, n_media),
    ("cssSupports", 2, n_css_supports),
    ("cssSupportsCondition", 1, n_css_supports_condition),
    ("cssRegisterProperty", 5, n_css_register_property),
    ("cssPropertyRule", 1, n_css_property_rule),
    ("cssAttributeNames", 0, n_css_attribute_names),
    ("lazyGlobal", 3, n_lazy_global),
    ("styleGet", 3, crate::cssom_style::n_style_get),
    ("styleSet", 4, crate::cssom_style::n_style_set),
    ("styleText", 1, crate::cssom_style::n_style_text),
    ("styleSetText", 2, crate::cssom_style::n_style_set_text),
    ("styleNames", 1, crate::cssom_style::n_style_names),
    ("resolve", 2, n_resolve),
    ("parseUrl", 2, n_parse_url),
    ("setUrlPart", 3, n_set_url_part),
    ("formParse", 1, n_form_parse),
    ("formSerialize", 1, n_form_serialize),
    ("net", 7, n_net),
    ("netSync", 6, n_net_sync),
    ("netAbort", 1, n_net_abort),
    ("integrityError", 3, crate::integrity::n_integrity_error),
    ("netStream", 13, crate::netstream::n_net_stream),
    ("isBeacon", 0, crate::loadtiming::n_is_beacon),
    ("netStreamAck", 2, crate::netstream::n_net_stream_ack),
    ("netStreamAbort", 1, crate::netstream::n_net_stream_abort),
    ("navigate", 2, n_navigate),
    ("reload", 0, n_reload),
    ("go", 1, n_go),
    ("setUrl", 2, n_set_url),
    ("trusted", 1, n_trusted),
    ("isNode", 1, n_is_node),
    ("iterNew", 1, n_iter_new),
    ("iterGet", 2, n_iter_get),
    ("iterSet", 4, n_iter_set),
    ("dispatch", 2, n_dispatch),
    ("field", 2, n_field),
    ("focused", 0, n_focused),
    ("setFocused", 1, n_set_focused),
    ("version", 0, n_version),
    ("log", 2, n_log),
    ("setHook", 2, n_set_hook),
    ("observerTargets", 3, crate::observers::n_observer_targets),
    ("observerTarget", 4, crate::observers::n_observer_target),
    ("observers", 1, crate::observers::n_observers),
    ("observerHook", 1, crate::observers::n_observer_hook),
    ("observationsDue", 0, crate::observers::n_observations_due),
    ("intersections", 5, crate::observers::n_intersections),
    ("boxSizes", 1, crate::observers::n_box_sizes),
    ("beginObservation", 1, crate::observers::n_begin_observation),
    ("endObservation", 0, crate::observers::n_end_observation),
    ("observerLoopError", 1, crate::observers::n_loop_error),
    ("queueTask", 1, crate::storage::n_queue_task),
    ("microtasks", 0, crate::storage::n_microtasks),
    ("adoptSheets", 2, crate::dom::shadow::n_adopt_sheets),
    ("inert", 1, crate::editing::n_inert),
];

/// Runs [`PRELUDE`] and the other window preludes in the current realm.
pub(crate) fn install_prelude(vm: &mut Vm) {
    run_main_prelude(vm);
    crate::dom::forms::install_forms_prelude(vm);
    crate::workers::lazy::install(vm, crate::workers::lazy::Lazy::Crypto);
    crate::fonts::install_fonts_prelude(vm);
    crate::frames::install_frames_prelude(vm);
    crate::editing::install_editing_prelude(vm);
    crate::compat::install_compat_prelude(vm);
    crate::media::install_media_prelude(vm);
    crate::browser::install_browser_prelude(vm);
    crate::cookies::install_cookies_prelude(vm);
    crate::streams::install_streams_prelude(vm);
    crate::scheduler::install_scheduler_prelude(vm);
    crate::timeline::install_performance_prelude(vm, false);
    crate::locks::install_locks_prelude(vm);
    crate::mediasession::install_mediasession_prelude(vm);
    crate::wakelock::install_wakelock_prelude(vm);
    crate::gamepad::install_gamepad_prelude(vm);
    crate::geolocation::install_geolocation_prelude(vm);
    crate::share::install_share_prelude(vm);
    crate::workers::lazy::install(vm, crate::workers::lazy::Lazy::WindowStorage);
    crate::workers::lazy::install(vm, crate::workers::lazy::Lazy::Fs);
    crate::workers::lazy::install(vm, crate::workers::lazy::Lazy::Credentials);
    crate::workers::install_workers_prelude(vm);
    crate::workers::lazy::install(vm, crate::workers::lazy::Lazy::Canvas);
    crate::workers::lazy::install(vm, crate::workers::lazy::Lazy::WebSocket);
    crate::workers::lazy::install(vm, crate::workers::lazy::Lazy::EventSource);
    crate::workers::lazy::install(vm, crate::workers::lazy::Lazy::Reporting);
    crate::workers::lazy::install(vm, crate::workers::lazy::Lazy::TrustedTypes);
    crate::workers::lazy::install(vm, crate::workers::lazy::Lazy::WebAudio);
    crate::workers::lazy::install(vm, crate::workers::lazy::Lazy::WebRtc);
    crate::workers::lazy::install(vm, crate::workers::lazy::Lazy::Capture);
    crate::workers::lazy::install(vm, crate::workers::lazy::Lazy::WebCodecs);
    crate::workers::lazy::install(vm, crate::workers::lazy::Lazy::Animations);
    crate::workers::lazy::install(vm, crate::workers::lazy::Lazy::TypedOm);
    crate::workers::lazy::install(vm, crate::workers::lazy::Lazy::Observable);
    crate::workers::lazy::install(vm, crate::workers::lazy::Lazy::Geometry);
    crate::workers::lazy::install(vm, crate::workers::lazy::Lazy::XPath);
    crate::workers::lazy::install(vm, crate::workers::lazy::Lazy::Aria);
    crate::speech::offer(vm);
    crate::desktop::offer(vm);
}

/// Runs [`PRELUDE`] alone in the current realm (worker realms run it with
/// a subset of the other preludes, see `workers::scope`).
pub(crate) fn run_main_prelude(vm: &mut Vm) {
    let natives = vm.new_object();
    vm.root(&Value::Object(natives));
    share(vm, natives);
    for &(name, len, f) in NATIVES
        .iter()
        .chain(crate::encoding::NATIVES)
        .chain(crate::urlpattern::NATIVES)
        .chain(crate::navigation::NATIVES)
    {
        let func = vm.new_native(PropertyKey::from_static(name), len, f, false);
        vm.define_value(
            natives,
            PropertyKey::from_static(name),
            Value::Object(func),
            attrs::WEC,
        );
    }
    let mut span = rustomium_base::trace::span(rustomium_base::trace::Category::Js, "Prelude");
    if span.is_recording() {
        span.arg("path", "rustomium:prelude");
    }
    let saved_path = std::mem::replace(&mut vm.script_path, "rustomium:prelude".into());
    let realm = vm.realm;
    let global = vm.realms[realm as usize].global;
    let before = vm.ordinary_string_key_count(global);
    let f = crate::images::eval(vm, PRELUDE, realm);
    vm.script_path = saved_path;
    match f {
        Ok(f) => {
            if let Err(t) = vm.call(&f, Value::Undefined, &[Value::Object(natives)]) {
                let msg = match t {
                    oxide_js::vm::Throw::Value(v) => crate::dom::events::describe(vm, &v),
                    oxide_js::vm::Throw::Halt(h) => format!("{h:?}"),
                };
                crate::dom::window::console_message(vm, "error", &format!("prelude failed: {msg}"));
            }
        }
        Err(e) => {
            let msg = match e {
                oxide_js::vm::eval::ScriptError::Syntax(m) => m,
                oxide_js::vm::eval::ScriptError::Throw(_) => "exception".into(),
            };
            crate::dom::window::console_message(vm, "error", &format!("prelude failed: {msg}"));
        }
    }
    enumerable_members(vm, global, before);
}

/// `N.shared.def(o, name, desc)`: `Object.defineProperty`, for the members
/// of interfaces: enumerable and configurable unless `desc` says otherwise,
/// and functions without a name of their own (`desc` is an object literal:
/// `get() {}`, `value: () => {}`) get the one WebIDL gives them (`get x`,
/// `set x`, `x`). Returns `o`.
fn n_def(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let Value::Object(o) = c.arg(0) else {
        return Err(vm.type_error("not an object"));
    };
    let key = vm.to_property_key(&c.arg(1))?;
    let mut desc = vm.to_property_descriptor(&c.arg(2))?;
    desc.enumerable.get_or_insert(true);
    desc.configurable.get_or_insert(true);
    for (f, prefix) in [
        (&desc.get, Some("get")),
        (&desc.set, Some("set")),
        (&desc.value, None),
    ] {
        let Some(Value::Object(f)) = f else { continue };
        let name = vm.ordinary_get_own(*f, &PropertyKey::from_static("name"));
        let literal = match name.and_then(|d| d.value) {
            Some(Value::String(n)) => {
                let n = n.to_rust_string();
                n.is_empty() || n == prefix.unwrap_or("value")
            }
            _ => false,
        };
        if literal && vm.is_callable(&Value::Object(*f)) {
            vm.set_function_name(*f, &key, prefix);
        }
    }
    vm.define_property_or_throw(o, key, desc)?;
    Ok(Value::Object(o))
}

/// The intrinsic that holds a realm's `N.shared`.
const SHARED: &str = "%rustomium.shared%";

/// `N.shared.realmOf(object)`: the `N.shared` of the realm whose interface
/// `object` is of (by its constructor), or `undefined`.
fn n_realm_of(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let Value::Object(o) = c.arg(0) else {
        return Ok(Value::Undefined);
    };
    let Value::Object(ctor) = vm.get_prop(o, "constructor")? else {
        return Ok(Value::Undefined);
    };
    let realm = vm.get_function_realm(ctor)?;
    let saved = std::mem::replace(&mut vm.realm, realm);
    let shared = vm.intrinsic(SHARED);
    vm.realm = saved;
    Ok(shared.map_or(Value::Undefined, Value::Object))
}

/// Defines `N.shared` on a prelude's natives `n`: one object per realm
/// that the preludes hand each other functions through (pages cannot reach
/// it, unlike a global property).
fn share(vm: &mut Vm, n: ObjRef) {
    const KEY: &str = SHARED;
    let shared = match vm.intrinsic(KEY) {
        Some(o) => o,
        None => {
            let o = vm.new_object();
            vm.intrinsics_mut().extra.insert(KEY, o);
            let def = vm.new_native(PropertyKey::from_static("def"), 3, n_def, false);
            vm.define_value(
                o,
                PropertyKey::from_static("def"),
                Value::Object(def),
                attrs::WEC,
            );
            let of = vm.new_native(PropertyKey::from_static("realmOf"), 1, n_realm_of, false);
            vm.define_value(
                o,
                PropertyKey::from_static("realmOf"),
                Value::Object(of),
                attrs::WEC,
            );
            o
        }
    };
    vm.define_value(
        n,
        PropertyKey::from_static("shared"),
        Value::Object(shared),
        attrs::WEC,
    );
}

/// Runs a prelude module (`(function (N) { ... })`) with its natives in
/// the current realm; failures are reported to the console.
pub(crate) fn run_prelude_module(
    vm: &mut Vm,
    path: &str,
    source: &str,
    natives: &[(&'static str, u32, oxide_js::vm::NativeFn)],
) {
    let obj = vm.new_object();
    vm.root(&Value::Object(obj));
    share(vm, obj);
    for &(name, len, f) in natives {
        let func = vm.new_native(PropertyKey::from_static(name), len, f, false);
        vm.define_value(
            obj,
            PropertyKey::from_static(name),
            Value::Object(func),
            attrs::WEC,
        );
    }
    let mut span = rustomium_base::trace::span(rustomium_base::trace::Category::Js, "Prelude");
    if span.is_recording() {
        span.arg("path", path.to_owned());
    }
    let saved_path = std::mem::replace(&mut vm.script_path, path.into());
    let realm = vm.realm;
    let global = vm.realms[realm as usize].global;
    let before = vm.ordinary_string_key_count(global);
    let f = crate::images::eval(vm, source, realm);
    vm.script_path = saved_path;
    let failure = match f {
        Ok(f) => match vm.call(&f, Value::Undefined, &[Value::Object(obj)]) {
            Ok(_) => None,
            Err(oxide_js::vm::Throw::Value(v)) => Some(crate::dom::events::describe(vm, &v)),
            Err(oxide_js::vm::Throw::Halt(h)) => Some(format!("{h:?}")),
        },
        Err(oxide_js::vm::eval::ScriptError::Syntax(m)) => Some(m),
        Err(oxide_js::vm::eval::ScriptError::Throw(_)) => Some("exception".into()),
    };
    if let Some(msg) = failure {
        crate::dom::window::console_message(vm, "error", &format!("{path} failed: {msg}"));
    }
    enumerable_members(vm, global, before);
}

/// The string-keyed own properties of `o`, in insertion order.
pub(crate) fn string_keys(vm: &Vm, o: ObjRef) -> impl Iterator<Item = PropertyKey> {
    vm.ordinary_own_keys(o)
        .into_iter()
        .filter(|k| matches!(k, PropertyKey::String(_)))
}

/// WebIDL makes the attributes and operations of an interface enumerable
/// (<https://webidl.spec.whatwg.org/#es-attributes>), but `class` members
/// are not: the interfaces a prelude added to the global object (its
/// global properties after the first `before`, such as `MessageEvent`)
/// get enumerable members, so `for (k in event)` sees `data` and `origin`
/// as in other browsers (gigya.js copies message events that way; without
/// `data` its SSO replies were dropped: "SSO Communication Timeout").
/// `constructor`, symbols and `_`-prefixed internals stay as they are.
pub(crate) fn enumerable_members(vm: &mut Vm, global: ObjRef, before: usize) {
    let added: Vec<PropertyKey> = string_keys(vm, global).skip(before).collect();
    for key in added {
        // (Globals defined on first use get theirs then: `n_lazy_global`.)
        if let Some(Value::Object(c)) = vm.ordinary_get_own(global, &key).and_then(|d| d.value) {
            members_enumerable(vm, c);
        }
    }
}

/// The part of [`enumerable_members`] for one global value `c`: if it is
/// a class (callable, with a non-writable `prototype` object), its
/// prototype's and static members become enumerable, and its prototype gets
/// the `@@toStringTag` of an interface if it has none.
pub(crate) fn members_enumerable(vm: &mut Vm, c: ObjRef) {
    if !vm.is_callable(&Value::Object(c)) {
        return;
    }
    let prototype = PropertyKey::from_static("prototype");
    let Some(d) = vm.ordinary_get_own(c, &prototype) else {
        return;
    };
    let (Some(Value::Object(p)), Some(false)) = (d.value, d.writable) else {
        return;
    };
    // In one pass, keeping a shaped prototype shaped.
    let member = |k: &PropertyKey, own: &[&str]| match k {
        PropertyKey::String(name) => {
            !own.iter().any(|n| name.eq_str(n)) && name.units().first() != Some(&u16::from(b'_'))
        }
        _ => false,
    };
    vm.make_enumerable(p, |k, _| member(k, &["constructor"]));
    vm.make_enumerable(c, |k, _| member(k, &["name", "length", "prototype"]));
    let tag = PropertyKey::Symbol(vm.symbols.to_string_tag.clone());
    if vm.ordinary_get_own(p, &tag).is_none()
        && let Some(name @ Value::String(_)) = vm
            .ordinary_get_own(c, &PropertyKey::from_static("name"))
            .and_then(|d| d.value)
    {
        vm.define_value(p, tag, name, attrs::CONFIGURABLE);
    }
}

// Slots of the natives of `N.lazyGlobal`: the global's name, its value,
// the function that completes it, the global object, and (setter) the
// getter.
const LAZY_NAME: usize = 0;
const LAZY_VALUE: usize = 1;
const LAZY_INIT: usize = 2;
const LAZY_GLOBAL: usize = 3;
const LAZY_GETTER: usize = 4;

/// `N.lazyGlobal(name, value, init)`: global `name` of a prelude whose
/// setup can wait until it is used. Until then it is an accessor whose
/// getter is marked as that of a property defined on first use
/// (`NativeSpecial::LazyProperty`, so its descriptor is already the data
/// property's); the first get, set, descriptor lookup or redefinition
/// defines it as `global(name, value)` would have (writable, configurable,
/// not enumerable, in the same place), calls `init()` and makes the
/// members of `value` enumerable ([`enumerable_members`]).
pub(crate) fn n_lazy_global(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let name = vm.to_string(&c.arg(0))?;
    let global = vm.current_realm().global;
    let mut slots = vec![
        Value::String(name.clone()),
        c.arg(1),
        c.arg(2),
        Value::Object(global),
    ];
    let key = PropertyKey::String(name);
    let get = vm.new_native_with_slots(key.clone(), 0, lazy_global_get, false, slots.clone());
    vm.set_native_special(get, oxide_js::vm::object::NativeSpecial::LazyProperty);
    slots.push(Value::Object(get));
    let set = vm.new_native_with_slots(key.clone(), 1, lazy_global_set, false, slots);
    vm.define_accessor(global, key, Some(get), Some(set), attrs::CONFIGURABLE);
    Ok(Value::Undefined)
}

/// Defines the global of an `N.lazyGlobal` stub (if its getter is still
/// in place); returns the global object and the key.
fn lazy_global_define(vm: &mut Vm, callee: ObjRef) -> Option<(ObjRef, PropertyKey)> {
    let slots = match &vm.obj_for_kind(callee).kind {
        oxide_js::vm::object::ObjectKind::Native(n) => n.slots.clone(),
        _ => return None,
    };
    let (Some(Value::String(name)), Some(Value::Object(global))) =
        (slots.get(LAZY_NAME), slots.get(LAZY_GLOBAL))
    else {
        return None;
    };
    let key = PropertyKey::String(name.clone());
    let getter = match slots.get(LAZY_GETTER) {
        Some(Value::Object(g)) => *g,
        _ => callee,
    };
    let current = vm.ordinary_get_own(*global, &key);
    if matches!(current.and_then(|d| d.get), Some(Value::Object(g)) if g == getter) {
        // Once (the definition below must not find a lazy getter).
        vm.set_native_special(getter, oxide_js::vm::object::NativeSpecial::None);
        let value = slots.get(LAZY_VALUE).cloned().unwrap_or_default();
        vm.define_value(*global, key.clone(), value.clone(), attrs::WC);
        if let Some(init) = slots.get(LAZY_INIT).filter(|f| vm.is_callable(f)) {
            let init = init.clone();
            if let Err(t) = vm.call(&init, Value::Undefined, &[]) {
                let msg = match t {
                    oxide_js::vm::Throw::Value(v) => crate::dom::events::describe(vm, &v),
                    oxide_js::vm::Throw::Halt(h) => format!("{h:?}"),
                };
                crate::dom::window::console_message(vm, "error", &format!("prelude failed: {msg}"));
            }
        }
        if let Value::Object(c) = value {
            members_enumerable(vm, c);
        }
    }
    Some((*global, key))
}

fn lazy_global_get(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    match lazy_global_define(vm, c.callee) {
        Some((global, key)) => vm.get_v(&Value::Object(global), &key),
        None => Ok(Value::Undefined),
    }
}

fn lazy_global_set(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    if let Some((global, key)) = lazy_global_define(vm, c.callee) {
        vm.define_value(global, key, c.arg(0), attrs::WC);
    }
    Ok(Value::Undefined)
}

/// The source attribute an `<img>` element's image is selected from: `src`,
/// else the first candidate of `srcset` (see [`ViewHost::image_source`]).
fn image_source_attribute(vm: &Vm, node: NodeId) -> Option<String> {
    let env = env(vm);
    let dom = env.dom.borrow();
    let e = dom.element(node)?;
    if let Some(src) = e.attribute("src") {
        return Some(src.to_owned());
    }
    e.attribute("srcset")?
        .split(',')
        .next()?
        .split_whitespace()
        .next()
        .map(str::to_owned)
}

/// [`ViewHost::image_status`] of an `<img>` element, `None` while its
/// source attribute changed since the image was loaded (or there is none).
pub(crate) fn image_status_now(
    vm: &Vm,
    host: &dyn ViewHost,
    node: NodeId,
) -> Option<(bool, f64, f64)> {
    if let Some(loaded) = host.image_source(node) {
        let current = image_source_attribute(vm, node);
        if current
            .as_deref()
            .is_none_or(|c| c.trim().is_empty() || c != loaded)
        {
            return None;
        }
    }
    host.image_status(node)
}

/// [`ViewHost::image_data`] with the check of [`image_status_now`].
pub(crate) fn image_data_now(
    vm: &Vm,
    host: &dyn ViewHost,
    node: NodeId,
) -> Option<rustomium_canvas::Image> {
    image_status_now(vm, host, node)?;
    host.image_data(node)
}
