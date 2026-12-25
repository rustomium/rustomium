//! The style → layout → paint state of a document, shared (through
//! `Rc<RefCell<…>>`) between the renderer and the scripts' layout queries
//! ([`crate::view::RendererView`]).
//!
//! Layout is cached by its inputs: the DOM version, a style generation
//! (bumped when stylesheets or images arrive) and the viewport. A query or a
//! frame whose inputs did not change reuses the last fragment tree, so a
//! frame is only relaid out when something changed, and a script reading
//! `offsetTop` after a DOM change forces a synchronous restyle + relayout.

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::rc::Rc;
use std::sync::Arc;

use rustomium_base::trace::{self, Category};
use rustomium_dom::{Dom, NodeId, NodeMap, NodeSet};
use rustomium_gfx::{Color, DisplayList, Image};
use rustomium_layout::{
    BoxFragment, BoxFragmentKind, Fragment, FragmentTree, IntrinsicSizes, LayoutOptions,
    NaturalDimensions, Point, Rect, Size,
};
use rustomium_paint::{ImageProvider, PaintOptions};
use rustomium_script::{ElementMetrics, Geometry, GeometryQuery, RectF};
use rustomium_style::ComputedStyles;
use rustomium_style::computed::{
    ComputedValues, Display, DisplayInside, DisplayOutside, FontFamily, FontStyle,
    LengthPercentage, LengthPercentageAuto, LineHeight, MaxSize, Position, Rgba, Size as CssSize,
    StyleLookup,
};
use rustomium_style::{ResolveOptions, Stylist};
use rustomium_text::FontContext;

use crate::element_state::ElementState;
use crate::protocol::Viewport;

/// The result of [`Engine::paint`].
#[derive(Debug)]
pub(crate) struct Rendered {
    pub(crate) list: Arc<DisplayList>,
    pub(crate) width: f32,
    pub(crate) height: f32,
    pub(crate) background: Color,
    /// The canvas colour as painted (`None`: transparent), for frames.
    pub(crate) canvas: Option<Color>,
    /// Content boxes of scrollable frames (document coordinates): wheel
    /// input there scrolls the frame, not the page.
    pub(crate) scroll_regions: Vec<Rect>,
    /// The user-scrollable `overflow` scrollers, outermost first (their
    /// main-thread reasons from layout; listeners are added later).
    pub(crate) scrollers: Vec<rustomium_gfx::ScrollNode>,
    /// The scrollers' elements (as `scrollers`).
    pub(crate) scroller_nodes: Vec<NodeId>,
}

/// `RUSTOMIUM_TRACE_RENDERER`: report style and layout times.
/// `RUSTOMIUM_FULL_RESTYLE=1` turns incremental restyles off (debugging).
fn incremental_styles() -> bool {
    static ON: std::sync::LazyLock<bool> =
        std::sync::LazyLock::new(|| std::env::var_os("RUSTOMIUM_FULL_RESTYLE").is_none());
    *ON
}

/// `RUSTOMIUM_NO_STYLE_SHARING=1` turns the style sharing cache off
/// (debugging, measurements): every element is matched against the rules.
fn no_style_sharing() -> bool {
    static OFF: std::sync::LazyLock<bool> =
        std::sync::LazyLock::new(|| std::env::var_os("RUSTOMIUM_NO_STYLE_SHARING").is_some());
    *OFF
}

/// `RUSTOMIUM_VERIFY_STYLE=1`: restyles are checked against full ones
/// (see [`crate::style_check`]).
fn verify_styles() -> bool {
    crate::style_check::style_enabled()
}

/// `RUSTOMIUM_FULL_LAYOUT=1` relays out everything after every DOM change
/// (debugging): no kept layouts, no incremental relayout.
fn reuse_layouts() -> bool {
    static ON: std::sync::LazyLock<bool> =
        std::sync::LazyLock::new(|| std::env::var_os("RUSTOMIUM_FULL_LAYOUT").is_none());
    *ON
}

/// `RUSTOMIUM_FULL_BOX_TREE=1`: an incremental relayout builds all boxes
/// and matches them against the previous ones, instead of building only
/// the boxes of what changed (for bisecting; see
/// `rustomium_layout::LayoutCache::set_partial_builds`).
fn partial_box_trees() -> bool {
    static ON: std::sync::LazyLock<bool> =
        std::sync::LazyLock::new(|| std::env::var_os("RUSTOMIUM_FULL_BOX_TREE").is_none());
    *ON
}

/// `RUSTOMIUM_PAINT_CACHE=0`: every paint builds the whole display list
/// (no display items of stacking contexts kept between paints, see
/// [`rustomium_paint::PaintCache`]).
fn paint_cache_enabled() -> bool {
    static ON: std::sync::LazyLock<bool> = std::sync::LazyLock::new(|| {
        std::env::var_os("RUSTOMIUM_PAINT_CACHE").is_none_or(|v| v != "0")
    });
    *ON
}

/// `RUSTOMIUM_VERIFY_LAYOUT=1`: kept and incremental layouts are compared
/// with full ones, and the box trees of partial builds with full builds.
fn verify_layouts() -> bool {
    crate::style_check::layout_enabled()
}

fn trace_enabled() -> bool {
    static TRACE: std::sync::LazyLock<bool> =
        std::sync::LazyLock::new(|| std::env::var_os("RUSTOMIUM_TRACE_RENDERER").is_some());
    *TRACE
}

/// The inputs of a document's styles and layout. Two keys are equal when
/// nothing the document's styles or layout depend on changed in between.
#[derive(Debug, Clone, Copy)]
struct LayoutKey {
    /// The arena's version when the key was taken: where the change log is
    /// read from for the next incremental restyle or layout check. Not
    /// compared: nodes of other documents of the arena (a frame's, its
    /// embedder's) change it too.
    dom_version: u64,
    /// The document styled and laid out.
    document: NodeId,
    /// Its own version ([`Dom::document_version`]): changes only when one
    /// of its nodes does.
    doc_version: u64,
    style_generation: u64,
    /// Bumped when author stylesheets changed (see
    /// [`Engine::invalidate_rules`]).
    rules_generation: u64,
    /// Bumped when something only layout depends on changed (image sizes).
    layout_generation: u64,
    /// Bumped when animation effects started or stopped applying to some
    /// elements (see [`Engine::restyle_elements`]).
    anim_generation: u64,
    viewport: Viewport,
}

impl PartialEq for LayoutKey {
    fn eq(&self, other: &LayoutKey) -> bool {
        self.same_styles(other) && self.layout_generation == other.layout_generation
    }
}

impl LayoutKey {
    /// Whether the document's DOM is the same for both keys.
    fn same_dom(&self, other: &LayoutKey) -> bool {
        self.document == other.document && self.doc_version == other.doc_version
    }

    /// Whether styles resolved for `self` are valid for `other`.
    fn same_styles(&self, other: &LayoutKey) -> bool {
        self.same_dom(other)
            && self.style_generation == other.style_generation
            && self.rules_generation == other.rules_generation
            && self.anim_generation == other.anim_generation
            && self.viewport == other.viewport
    }
}

/// See [`Engine::retire`].
pub(crate) struct RetiredEngine {
    _styles: [Option<ComputedStyles>; 3],
    _layout: Option<FragmentTree>,
    _layout_cache: rustomium_layout::LayoutCache,
    _paint_cache: rustomium_paint::PaintCache,
}

/// Styles that include unrendered elements (see [`Engine::hidden_styles`]).
struct HiddenStyles {
    /// The key and the container sizes (their generation) they were
    /// resolved with.
    key: LayoutKey,
    containers: u64,
    styles: ComputedStyles,
    /// Of every `display: none` subtree (else of one).
    all: bool,
}

/// Style, layout and paint state of one document.
pub(crate) struct Engine {
    pub(crate) stylist: Stylist,
    pub(crate) images: HashMap<NodeId, (Image, Size)>,
    /// The current pictures of `<canvas>` elements with a bitmap (shared
    /// with the engines of nested documents; see
    /// `Document::sync_canvases`).
    pub(crate) canvas_images: Rc<RefCell<HashMap<NodeId, Image>>>,
    /// `<canvas>` elements with a WebGL context: surface key and drawing
    /// buffer size (painted as video items the compositor fills).
    pub(crate) webgl_surfaces:
        Rc<RefCell<HashMap<NodeId, rustomium_bindings::webgl::WebGlSurface>>>,
    /// Images with a natural aspect ratio but no natural size (SVG with
    /// only a `viewBox`).
    pub(crate) ratio_only: HashMap<NodeId, f32>,
    /// `<img>` elements whose image failed to load or decode (for
    /// `complete` / `error` events; see [`crate::view`]).
    pub(crate) broken_images: std::collections::HashSet<NodeId>,
    /// `<img>` elements whose image is not loaded at all (over the limit
    /// of images per document, or no request for its URL): no `load` or
    /// `error` will fire at them (see [`crate::view`]).
    pub(crate) unloaded_images: std::collections::HashSet<NodeId>,
    /// `<img>` elements waiting for an image being fetched (a new source:
    /// the state of an earlier image may still be in `images`). They are
    /// still loading for the collector (see [`crate::view`]): `load` or
    /// `error` will fire at them.
    pub(crate) fetching_images: std::collections::HashSet<NodeId>,
    /// The DOM version up to which the sources of images were looked at
    /// (see [`crate::document::Document::mark_discovered`]).
    pub(crate) sources_seen: u64,
    /// `<img>` elements whose image is not CORS-same-origin (they taint
    /// canvases; see [`crate::view`]).
    pub(crate) unclean_images: std::collections::HashSet<NodeId>,
    /// Decoded CSS images by computed URL (see [`crate::css_images`]).
    pub(crate) css_images: HashMap<Arc<str>, Image>,
    /// CSS image URLs used by the last layout.
    pub(crate) wanted_css_images: Vec<Arc<str>>,
    /// The `<image>` hrefs of inline SVG last found (see
    /// [`crate::svg::image_hrefs_cached`]).
    pub(crate) svg_image_hrefs: crate::svg::SvgImageHrefs,
    /// `:hover` / `:active` state (see [`crate::element_state`]).
    pub(crate) element_state: ElementState,
    /// The URLs this page's frames navigated to: the links `:visited`
    /// matches. Only this page's own navigations count (visited links are
    /// partitioned by page, as in Chrome), so styles reveal nothing about
    /// the browsing history.
    pub(crate) visited_links: std::collections::HashSet<String>,
    /// Form interaction state (see [`crate::forms`]).
    pub(crate) forms: crate::forms::UiState,
    pub(crate) fonts: Rc<RefCell<FontContext>>,
    pub(crate) viewport: Viewport,
    /// The document scroll offset (synchronized with the browser).
    pub(crate) scroll: (f32, f32),
    /// Scroll offsets of scroll containers (`overflow: auto` boxes and
    /// the like), by element; applied to each layout (see
    /// [`rustomium_layout::apply_scroll_offsets`]).
    pub(crate) element_scroll: HashMap<NodeId, (f32, f32)>,
    /// Bumped when `element_scroll` changes.
    element_scroll_epoch: u64,
    /// The layout (`layout_count`) and `element_scroll_epoch` the offsets
    /// were last applied to.
    element_scroll_applied: Option<(u64, u64)>,
    /// Whether that pass left a box scrolled (offsets were listed).
    element_scroll_left: bool,
    /// The layout, `element_scroll_epoch` and document scroll offset the
    /// sticky offsets were last computed for (see
    /// [`rustomium_layout::apply_sticky_offsets`]).
    sticky_applied: Option<(u64, u64, (f32, f32))>,
    /// The same when the progress timelines were sampled (see
    /// `crate::scroll_timelines`).
    pub(crate) timelines_sampled: Option<(u64, u64, (f32, f32))>,
    pub(crate) timeline_names: crate::scroll_timelines::Names,
    /// The layout they were last sampled after.
    timelines_checked: Option<u64>,
    /// The areas each snap container (`None`: the viewport) is snapped
    /// to (see [`crate::snap`]).
    pub(crate) snap_targets: HashMap<Option<NodeId>, crate::snap::SnapTargets>,
    /// The layout (`layout_count`) the snap containers last re-snapped
    /// after.
    snap_checked: Option<u64>,
    /// A document scroll offset a re-snap moved to, for the browser.
    pub(crate) root_snapped: Option<(f32, f32)>,
    /// A layout (`layout_count`) without sticky boxes.
    no_sticky_layout: Option<u64>,
    style_generation: u64,
    rules_generation: u64,
    layout_generation: u64,
    /// Bumped with `layout_generation` except when only the natural sizes
    /// of replaced elements changed (see
    /// [`Engine::invalidate_replaced_sizes`]): a change rebuilds all boxes.
    structure_generation: u64,
    anim_generation: u64,
    /// Elements the next restyle visits as if their attributes changed
    /// (their animations started or stopped applying; see
    /// [`Engine::restyle_elements`]).
    anim_restyle: Vec<NodeId>,
    styles: Option<ComputedStyles>,
    /// Styles resolved for a query without a layout (see
    /// [`Engine::ensure_styles`]), with their inputs.
    style_only: Option<(LayoutKey, ComputedStyles)>,
    layout: Option<FragmentTree>,
    /// The characters of the SVG text scripts measured last in `layout`.
    svg_texts: crate::svg::TextCache,
    /// Where each node's fragments are in `layout` (built on the first
    /// element-geometry query after a layout; see [`MetricsIndex`]).
    metrics_index: Option<MetricsIndex>,
    /// A query was answered by walking the current layout (the index is
    /// built on the second query of a layout: scripts often read one
    /// element's geometry between DOM changes).
    metrics_walked: bool,
    /// The scrollable overflow of boxes in `layout`, by node, as queries
    /// measured it (see [`Engine::scroll_size`]).
    scroll_sizes: RefCell<HashMap<NodeId, (f32, f32)>>,
    key: Option<LayoutKey>,
    /// Number of layouts run (for tests: no relayout without changes).
    pub(crate) layout_count: u64,
    /// Animation ticks wait for this while nothing they change can be
    /// seen (see [`crate::animations`]).
    pub(crate) anim_throttle: Option<crate::animations::Throttle>,
    /// Number of restyles run and of layouts checked for reuse (for
    /// tests: a query does no more work than its changes ask for).
    pub(crate) restyle_count: u64,
    pub(crate) reuse_check_count: u64,
    /// All nested browsing contexts of the page: (frame element, its
    /// document), set by the document before rendering.
    pub(crate) frame_docs: Vec<(NodeId, NodeId)>,
    /// Frame documents not rendered yet: their render-blocking
    /// stylesheets are loading (set by the document before rendering).
    pub(crate) blocked_frames: HashSet<NodeId>,
    /// The observed boxes of an intersection observation step in progress
    /// (see [`crate::observers`]): one walk for all its observers.
    pub(crate) observation: Option<crate::observers::Observed>,
    /// For the top-level document of an out-of-process iframe: the part of
    /// its viewport that shows in the tab's viewport, in document
    /// coordinates (`Some(None)`: nothing shows), as the browser reports it
    /// (`ToRenderer::FrameVisibility`); IntersectionObserver's implicit
    /// root is the tab's viewport, so it clips by this. `None`: not such a
    /// frame, or not known yet.
    pub(crate) frame_visibility: Option<Option<Rect>>,
    /// The page's out-of-process frames: frame element → window id (they
    /// paint a placeholder the browser fills, see docs/design-oopif.md).
    pub(crate) remote_frames: HashMap<NodeId, u64>,
    /// The PDF viewer state when the document is a PDF (`crate::pdf`).
    pub(crate) pdf: Option<Rc<crate::pdf::PdfView>>,
    /// The PDF viewers in the page's frames (shared with the frames'
    /// engines; see [`crate::pdf::PdfFrames`]).
    pub(crate) pdf_frames: Rc<RefCell<crate::pdf::PdfFrames>>,
    /// Engines of the frames whose element is in this engine's document.
    pub(crate) children: HashMap<NodeId, crate::frames::ChildFrame>,
    /// Text selection, caret and find-in-page state (see
    /// [`crate::selection`]).
    pub(crate) selection: crate::selection::EngineSelection,
    /// The document timeline (CSS animations and transitions, script
    /// animations; see [`crate::animations`]).
    pub(crate) timeline: RefCell<rustomium_style::timeline::Timeline>,
    /// Content-box sizes of the size containers in the last layout (for
    /// `@container` queries).
    container_sizes: HashMap<NodeId, (f32, f32)>,
    /// Bumped when `container_sizes` changes.
    container_generation: u64,
    /// Layouts of unchanged subtrees kept for the next layout (incremental
    /// relayout, see [`rustomium_layout::layout_incremental`]).
    layout_cache: RefCell<rustomium_layout::LayoutCache>,
    /// The widget sizes of the last incremental layout pass.
    widget_cache: RefCell<crate::forms::WidgetCache>,
    /// What the kept box tree was built from besides the DOM and the
    /// styles (see [`crate::box_inputs`]).
    box_tree_inputs: RefCell<crate::box_inputs::BoxTreeInputs>,
    /// Incremental layout passes build only the boxes of what changed
    /// (see `rustomium_layout::LayoutCache::set_partial_builds`).
    pub(crate) partial_box_trees: bool,
    /// Serialized computed values for `getComputedStyle()` property reads,
    /// valid for one set of layout inputs (see
    /// [`Engine::computed_style_property`]).
    computed_cache: ComputedCache,
    /// See [`Engine::hidden_styles`].
    hidden_cache: Option<HiddenStyles>,
    /// Resolves done by [`Engine::hidden_styles`] (for tests).
    pub(crate) hidden_resolves: u64,
    /// Display items of stacking contexts kept between paints.
    pub(crate) paint_cache: rustomium_paint::PaintCache,
    /// The last frame looked at for the performance timeline: its key, what
    /// the content in it depended on, its blocks (see
    /// [`Engine::painted`]).
    pub(crate) scanned: (u64, Option<u64>, rustomium_layout::ScanMemo),
    /// Vector content (SVG) kept between paints.
    vectors: RefCell<crate::svg::VectorCache>,
    /// Inside [`Engine::paint`] (layouts there are not forced by scripts).
    painting: bool,
    /// Restyle / relayout verification bookkeeping (see
    /// [`crate::style_check`]; empty unless enabled).
    check: crate::style_check::Journal,
}

/// Serialized computed styles by (element, pseudo-element, laid out), for
/// the layout inputs in `key`.
#[derive(Default)]
struct ComputedCache {
    /// The engine's key and the arena's version: the page's engine keeps
    /// the values of its frames' elements too, which its own key (its
    /// document's version) says nothing about.
    key: Option<(LayoutKey, u64)>,
    /// Serialized values by (node, pseudo, laid out), and whether they
    /// include the custom properties (serialized only once a `--*` name is
    /// asked for: design systems define hundreds).
    entries: HashMap<(NodeId, u8, bool), ComputedEntry>,
}

/// Serialized computed values and whether custom properties are included.
type ComputedEntry = (HashMap<String, String>, bool);

/// Most style + layout passes per layout for container queries.
const MAX_CONTAINER_PASSES: u32 = 4;

impl std::fmt::Debug for Engine {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Engine")
            .field("viewport", &self.viewport)
            .field("scroll", &self.scroll)
            .field("layout_count", &self.layout_count)
            .finish_non_exhaustive()
    }
}

impl Engine {
    /// Adds this engine's decoded images (and its frames') to the tallies
    /// (`<img>`/canvas pictures, CSS images).
    pub(crate) fn tally_images(
        &self,
        images: &mut crate::memstats::ImageTally,
        css: &mut crate::memstats::ImageTally,
    ) {
        for (image, _) in self.images.values() {
            images.add(image);
        }
        for image in self.canvas_images.borrow().values() {
            images.add(image);
        }
        for image in self.css_images.values() {
            css.add(image);
        }
        for child in self.children.values() {
            child.engine.tally_images(images, css);
        }
    }

    /// Sizes of the caches of this engine and of its frames' engines
    /// (estimates, see [`crate::memstats`]).
    pub(crate) fn mem_json(&self, o: &mut crate::memstats::JsonOut) {
        let (shape_entries, shape_bytes) = self.fonts.borrow().shape_cache_size();
        o.count("shape_cache", shape_entries, shape_bytes);
        let (word_entries, word_bytes) = self.fonts.borrow().word_cache_size();
        o.count("shape_cache_words", word_entries, word_bytes);
        let mut kept = rustomium_layout::KeptSize::default();
        let mut journal = 0;
        let mut styled = 0;
        self.add_kept(&mut kept, &mut journal, &mut styled);
        o.num("styled_elements", styled);
        o.num("style_journal_bytes", journal);
        o.count("boxes", kept.boxes, kept.box_bytes);
        o.count("box_memos", kept.memos, kept.memo_bytes);
        o.num("kept_fc_layouts", kept.fc);
        o.num("kept_block_layouts", kept.block);
        o.num("kept_intrinsic", kept.intrinsic);
    }

    fn add_kept(
        &self,
        kept: &mut rustomium_layout::KeptSize,
        journal: &mut usize,
        styled: &mut usize,
    ) {
        let k = self.layout_cache.borrow().kept_size();
        kept.boxes += k.boxes;
        kept.box_bytes += k.box_bytes;
        kept.memos += k.memos;
        kept.memo_bytes += k.memo_bytes;
        kept.fc += k.fc;
        kept.block += k.block;
        kept.intrinsic += k.intrinsic;
        if let Some(s) = &self.styles {
            *journal += s.journal_bytes();
            *styled += s.styled_elements;
        }
        for child in self.children.values() {
            child.engine.add_kept(kept, journal, styled);
        }
    }

    /// The renderer's memory trim (see `Document::trim_memory`): empties
    /// the shaped-line cache and forgets the box trees' memos (the next
    /// layout shapes its text again and builds every box, leaving memos
    /// again). Returns the estimated bytes released.
    pub(crate) fn trim_memory(&mut self) -> usize {
        let mut released = {
            let mut fonts = self.fonts.borrow_mut();
            let (_, bytes) = fonts.shape_cache_size();
            fonts.clear_shape_cache();
            bytes
        };
        self.for_each_engine(&mut |e| {
            let mut cache = e.layout_cache.borrow_mut();
            released += cache.kept_size().memo_bytes;
            cache.drop_memos();
            drop(cache);
            e.paint_cache.clear();
            e.vectors = RefCell::default();
            e.scanned = Default::default();
        });
        released
    }

    /// Drops the engine's caches and layout state one at a time, and
    /// reports the heap bytes each step freed (the allocator's count of
    /// bytes in use, so only with rustomium-alloc as the global
    /// allocator). Destructive: for the last breakdown of a renderer that
    /// shuts down (see [`crate::memstats`]).
    pub(crate) fn mem_probe(&mut self, o: &mut crate::memstats::JsonOut) {
        fn in_use() -> usize {
            let s = rustomium_alloc::stats();
            s.in_use.iter().sum::<usize>() + s.huge_live
        }
        let mut last = in_use();
        let mut step = |o: &mut crate::memstats::JsonOut, name: &str| {
            let now = in_use();
            o.num(name, last.saturating_sub(now));
            last = now;
        };
        self.fonts.borrow_mut().clear_shape_cache();
        step(o, "shape_cache");
        self.for_each_engine(&mut |e| e.layout_cache.borrow_mut().drop_memos());
        step(o, "box_memos");
        self.for_each_engine(&mut |e| e.layout_cache.borrow_mut().clear());
        step(o, "layout_cache");
        self.for_each_engine(&mut |e| {
            e.computed_cache = ComputedCache::default();
            e.hidden_cache = None;
            e.style_only = None;
            e.scroll_sizes.borrow_mut().clear();
        });
        step(o, "query_caches");
        self.for_each_engine(&mut |e| {
            e.reset_metrics();
            e.layout = None;
        });
        step(o, "fragments");
        self.for_each_engine(&mut |e| e.styles = None);
        step(o, "styles");
        self.for_each_engine(&mut |e| e.stylist = Stylist::new());
        step(o, "stylist");
    }

    fn for_each_engine(&mut self, f: &mut dyn FnMut(&mut Engine)) {
        f(self);
        for child in self.children.values_mut() {
            child.engine.for_each_engine(f);
        }
    }

    /// The CSS images used by the last layouts of this engine and of its
    /// frame engines (nested at any depth), taken: frame documents' CSS
    /// images load through the page's document like its own.
    /// Each comes with the frame document that uses it (`None`: the
    /// page's own).
    pub(crate) fn take_wanted_css_images(&mut self) -> Vec<(Option<NodeId>, Arc<str>)> {
        let mut out: Vec<_> = std::mem::take(&mut self.wanted_css_images)
            .into_iter()
            .map(|url| (None, url))
            .collect();
        for child in self.children.values_mut() {
            let document = child.document;
            out.extend(
                child
                    .engine
                    .take_wanted_css_images()
                    .into_iter()
                    .map(|(d, url)| (d.or(Some(document)), url)),
            );
        }
        out
    }

    /// A loaded CSS image, for this engine and its frame engines.
    pub(crate) fn insert_css_image(&mut self, url: Arc<str>, image: Image) {
        for child in self.children.values_mut() {
            child.engine.insert_css_image(url.clone(), image.clone());
        }
        self.css_images.insert(url, image);
    }

    pub(crate) fn new(fonts: Rc<RefCell<FontContext>>, viewport: Viewport) -> Engine {
        Engine {
            stylist: Stylist::new(),
            images: HashMap::new(),
            canvas_images: Rc::default(),
            webgl_surfaces: Rc::default(),
            ratio_only: HashMap::new(),
            broken_images: std::collections::HashSet::new(),
            unloaded_images: std::collections::HashSet::new(),
            fetching_images: std::collections::HashSet::new(),
            sources_seen: 0,
            unclean_images: std::collections::HashSet::new(),
            css_images: HashMap::new(),
            wanted_css_images: Vec::new(),
            svg_image_hrefs: Default::default(),
            element_state: ElementState::default(),
            visited_links: std::collections::HashSet::new(),
            forms: crate::forms::UiState::default(),
            fonts,
            viewport,
            scroll: (0.0, 0.0),
            element_scroll: HashMap::new(),
            element_scroll_epoch: 0,
            element_scroll_applied: None,
            element_scroll_left: false,
            sticky_applied: None,
            timelines_sampled: None,
            timeline_names: Default::default(),
            timelines_checked: None,
            no_sticky_layout: None,
            snap_targets: HashMap::new(),
            snap_checked: None,
            root_snapped: None,
            style_generation: 0,
            rules_generation: 0,
            layout_generation: 0,
            structure_generation: 0,
            anim_generation: 0,
            anim_restyle: Vec::new(),
            styles: None,
            style_only: None,
            layout: None,
            svg_texts: crate::svg::TextCache::default(),
            metrics_index: None,
            metrics_walked: false,
            scroll_sizes: RefCell::default(),
            key: None,
            layout_count: 0,
            anim_throttle: None,
            restyle_count: 0,
            reuse_check_count: 0,
            frame_docs: Vec::new(),
            blocked_frames: HashSet::new(),
            observation: None,
            frame_visibility: None,
            remote_frames: HashMap::new(),
            pdf: None,
            pdf_frames: Rc::default(),
            children: HashMap::new(),
            selection: crate::selection::EngineSelection::default(),
            timeline: RefCell::new(rustomium_style::timeline::Timeline::new()),
            container_sizes: HashMap::new(),
            container_generation: 0,
            layout_cache: RefCell::new(rustomium_layout::LayoutCache::new()),
            widget_cache: RefCell::default(),
            box_tree_inputs: RefCell::default(),
            partial_box_trees: partial_box_trees(),
            computed_cache: ComputedCache::default(),
            hidden_cache: None,
            hidden_resolves: 0,
            paint_cache: rustomium_paint::PaintCache::new(),
            scanned: Default::default(),
            vectors: RefCell::default(),
            painting: false,
            check: crate::style_check::Journal::default(),
        }
    }

    /// What a focus change can restyle with the current styles' rule maps
    /// (see [`rustomium_style::FocusReach`]).
    pub(crate) fn focus_reach(&self) -> rustomium_style::FocusReach {
        self.styles
            .as_ref()
            .map_or(rustomium_style::FocusReach::EVERYTHING, |s| s.focus_reach())
    }

    /// Stylesheets or image sizes changed: the next layout restyles.
    #[track_caller]
    pub(crate) fn invalidate_style(&mut self) {
        if trace::enabled() {
            let at = std::panic::Location::caller();
            trace::instant(
                Category::Style,
                "Styles invalidated",
                rustomium_base::trace_args![("at", format!("{}:{}", at.file(), at.line()))],
            );
        }
        self.style_generation += 1;
        self.check
            .note(|| "styles invalidated (stylesheets, state or images)".into());
    }

    /// Author stylesheets were added, replaced or removed: the next layout
    /// restyles, incrementally where the stylist can tell what the changed
    /// rules match (it diffs the rule maps; see `rustomium_style::Stylist::resolve_incremental`).
    pub(crate) fn invalidate_rules(&mut self) {
        self.rules_generation += 1;
        self.check.note(|| "author stylesheets changed".into());
    }

    /// The next layout restyles `elements` (with their descendants where
    /// their values change) as if their attributes changed: their
    /// animations started or stopped applying, or animate layout. An
    /// incremental restyle then visits only them instead of the whole
    /// document.
    pub(crate) fn restyle_elements(&mut self, elements: impl IntoIterator<Item = NodeId>) {
        let before = self.anim_restyle.len();
        self.anim_restyle.extend(elements);
        if self.anim_restyle.len() != before {
            self.anim_generation += 1;
        }
    }

    /// Something layout depends on but styles do not changed (image sizes
    /// arrived): the next layout relays out with the current styles.
    pub(crate) fn invalidate_layout(&mut self) {
        self.layout_generation += 1;
        self.structure_generation += 1;
    }

    /// The `@font-face` rules of `document` that name a family and a source.
    pub(crate) fn font_faces(
        &mut self,
        dom: &Dom,
        document: NodeId,
    ) -> Vec<rustomium_style::stylesheet::FontFaceRule> {
        let device = crate::document::device(self.viewport);
        let mut rules = self.stylist.font_faces(dom, document, &device);
        rules.retain(crate::webfonts::usable);
        rules
    }

    /// Web fonts were registered: the next layout relays out with the
    /// current styles. The box tree does not depend on fonts (an
    /// incremental layout keeps it, and the layouts of the boxes whose
    /// fonts did not change: see `rustomium_layout::layout_incremental`).
    pub(crate) fn invalidate_fonts(&mut self) {
        self.layout_generation += 1;
    }

    /// What was computed for the document (styles, boxes, layout, kept
    /// display items), to be dropped when there is time: only memory, that
    /// takes a few milliseconds to free on a large page.
    pub(crate) fn retire(&mut self) -> RetiredEngine {
        self.reset_metrics();
        self.key = None;
        RetiredEngine {
            _styles: [
                self.styles.take(),
                self.style_only.take().map(|s| s.1),
                self.hidden_cache.take().map(|h| h.styles),
            ],
            _layout: self.layout.take(),
            _layout_cache: self.layout_cache.take(),
            _paint_cache: std::mem::take(&mut self.paint_cache),
        }
    }

    /// The frame elements that show a document changed
    /// ([`Engine::frame_docs`]): the next layout relays out, building the
    /// boxes of those that changed (see [`crate::box_inputs`]).
    pub(crate) fn invalidate_frames(&mut self) {
        self.layout_generation += 1;
    }

    /// Only the natural sizes of replaced elements changed (an image
    /// decoded, failed, or was found already decoded): the next layout
    /// relays out with the current styles, and an incremental one keeps
    /// the box tree, asking the replaced boxes for their sizes again (the
    /// hook's epochs change; which elements are replaced does not depend
    /// on these sizes).
    pub(crate) fn invalidate_replaced_sizes(&mut self) {
        self.layout_generation += 1;
    }

    fn key(&self, dom: &Dom, document: NodeId) -> LayoutKey {
        // Every node of a tree has the node document of its root (nodes
        // are adopted when inserted; shadow trees belong to their host's).
        let doc_version = if dom.contains(document) {
            dom.document_version(dom.node_document(document))
        } else {
            dom.version()
        };
        LayoutKey {
            dom_version: dom.version(),
            document,
            doc_version,
            style_generation: self.style_generation,
            rules_generation: self.rules_generation,
            layout_generation: self.layout_generation,
            anim_generation: self.anim_generation,
            viewport: self.viewport,
        }
    }

    /// The styles of the last layout.
    pub(crate) fn styles(&self) -> Option<&ComputedStyles> {
        self.styles.as_ref()
    }

    /// Bumped by every change that restyles the whole document.
    #[cfg(test)]
    pub(crate) fn style_generation(&self) -> u64 {
        self.style_generation
    }

    /// Counters of the last incremental layout pass.
    #[cfg(test)]
    pub(crate) fn layout_stats(&self) -> rustomium_layout::IncrementalStats {
        self.layout_cache.borrow().stats
    }

    /// The last layout, possibly stale (for hover / link lookups).
    pub(crate) fn last_layout(&self) -> Option<&FragmentTree> {
        self.layout.as_ref()
    }

    /// Hashes the inputs the last layout (or the paint-only patch of it
    /// that kept it) was made for: the DOM and style versions.
    pub(crate) fn hash_layout_inputs(&self, h: &mut impl std::hash::Hasher) {
        use std::hash::Hash;
        if let Some(k) = &self.key {
            k.document.hash(h);
            k.doc_version.hash(h);
            k.style_generation.hash(h);
            k.rules_generation.hash(h);
            k.layout_generation.hash(h);
            k.anim_generation.hash(h);
        }
    }

    /// Whether no node of `document` changed since the last layout (its
    /// boxes are then all of connected nodes).
    pub(crate) fn layout_dom_current(&self, dom: &Dom, document: NodeId) -> bool {
        self.key.is_some_and(|k| {
            k.document == document
                && dom.contains(document)
                && k.doc_version == dom.document_version(dom.node_document(document))
        })
    }

    /// Resolves the document's styles for the current inputs: only what
    /// the DOM changes since the last resolve can affect when possible
    /// (see [`Stylist::resolve_incremental`]), else everything.
    fn resolve_styles(&mut self, dom: &Dom, document: NodeId) -> ComputedStyles {
        let mut span = trace::span(Category::Style, "Restyle");
        let t = std::time::Instant::now();
        self.restyle_count += 1;
        let (styles, incremental) = self.resolve_styles_inner(dom, document);
        span.arg("incremental", incremental)
            .arg("forced", !self.painting);
        if let Some(by) = trace::forcing() {
            span.arg("forced_by", by.into_owned());
        }
        crate::stats::add_engine(crate::stats::Kind::Style, !self.painting, t.elapsed());
        crate::stats::count_restyle(incremental);
        styles
    }

    fn resolve_styles_inner(&mut self, dom: &Dom, document: NodeId) -> (ComputedStyles, bool) {
        self.check.restyled = true;
        self.check.begin_restyle(dom, document);
        let key = self.key(dom, document);
        let same_inputs = |k: &LayoutKey| {
            k.style_generation == key.style_generation && k.viewport == key.viewport
        };
        // The newest styles resolved with the same stylesheets and viewport.
        let previous = match (&self.style_only, self.key, &self.styles) {
            (Some((k, s)), _, _) if same_inputs(k) => Some((k.dom_version, s)),
            (_, Some(k), Some(s)) if same_inputs(&k) => Some((k.dom_version, s)),
            _ => None,
        };
        // Elements the timeline asked to restyle: the restyle below covers
        // them (a full one too).
        let extra = std::mem::take(&mut self.anim_restyle);
        if let Some((since, previous)) = previous.filter(|_| incremental_styles()) {
            let device = crate::document::device(self.viewport);
            let incremental = self.stylist.resolve_incremental_with(
                dom,
                document,
                &device,
                ResolveOptions {
                    state: &crate::forms::FormElementState {
                        base: &self.element_state,
                        dom,
                        ui: &self.forms,
                        visited: &self.visited_links,
                    },
                    timeline: Some(&self.timeline),
                    container_sizes: Some(&self.container_sizes),
                    no_style_sharing: no_style_sharing(),
                    ..ResolveOptions::default()
                },
                previous,
                since,
                &extra,
            );
            if let Some(styles) = incremental {
                if verify_styles() {
                    self.verify_styles("incremental restyle", dom, document, &styles);
                }
                return (styles, true);
            }
        }
        let styles = self.resolve_all_styles(dom, document);
        if verify_styles() {
            self.verify_styles("full restyle", dom, document, &styles);
        }
        (styles, false)
    }

    /// Restyles inside the size containers `changed` (their sizes changed
    /// in the last layout), starting from `previous` (see
    /// [`Stylist::restyle_containers`]).
    fn restyle_containers(
        &mut self,
        dom: &Dom,
        document: NodeId,
        previous: &ComputedStyles,
        changed: &[NodeId],
    ) -> Option<ComputedStyles> {
        if !incremental_styles() {
            return None;
        }
        let device = crate::document::device(self.viewport);
        self.stylist.restyle_containers(
            dom,
            document,
            &device,
            ResolveOptions {
                state: &crate::forms::FormElementState {
                    base: &self.element_state,
                    dom,
                    ui: &self.forms,
                    visited: &self.visited_links,
                },
                timeline: Some(&self.timeline),
                container_sizes: Some(&self.container_sizes),
                no_style_sharing: no_style_sharing(),
                ..ResolveOptions::default()
            },
            previous,
            changed,
        )
    }

    /// Resolves every element's styles.
    pub(crate) fn resolve_all_styles(&mut self, dom: &Dom, document: NodeId) -> ComputedStyles {
        let device = crate::document::device(self.viewport);
        self.stylist.resolve_with(
            dom,
            document,
            &device,
            ResolveOptions {
                state: &crate::forms::FormElementState {
                    base: &self.element_state,
                    dom,
                    ui: &self.forms,
                    visited: &self.visited_links,
                },
                timeline: Some(&self.timeline),
                container_sizes: Some(&self.container_sizes),
                no_style_sharing: no_style_sharing(),
                // The newest styles: transitions start from them.
                previous: self
                    .style_only
                    .as_ref()
                    .map(|(_, s)| s)
                    .or(self.styles.as_ref()),
                ..ResolveOptions::default()
            },
        )
    }

    /// The styles of the document with its `display: none` subtrees
    /// styled too (they are not otherwise), resolved on the side (a copy
    /// of the timeline; nothing live changes) and kept while the inputs
    /// stay the same. The first read styles the subtree around `node`
    /// only (scripts that alternate changes and reads of a hidden menu),
    /// a read in another one every unrendered element: scripts read the
    /// computed styles of every element of the document (ad scripts
    /// looking for overlays do `querySelectorAll('*')`, which includes
    /// `<head>` and its children); one resolve per element made that
    /// quadratic. `None` if `node` is not in `document`.
    fn hidden_styles(
        &mut self,
        dom: &Dom,
        document: NodeId,
        node: NodeId,
    ) -> Option<&ComputedStyles> {
        if !dom.contains(node) || dom.element(node).is_none() || dom.node_document(node) != document
        {
            return None;
        }
        let key = self.key(dom, document);
        let containers = self.container_generation;
        let fresh = self
            .hidden_cache
            .take()
            .filter(|h| h.key.same_styles(&key) && h.containers == containers);
        let kept = match fresh {
            Some(h) if h.all || h.styles.element_styles(node).is_some() => {
                return Some(&self.hidden_cache.insert(h).styles);
            }
            fresh => fresh,
        };
        self.hidden_resolves += 1;
        let one = kept.is_none().then_some(node);
        let previous = match kept {
            Some(h) => Some(h.styles),
            None => self.ensure_styles(dom, document).cloned(),
        };
        let timeline = RefCell::new(self.timeline.borrow().clone());
        let device = crate::document::device(self.viewport);
        let state = crate::forms::FormElementState {
            base: &self.element_state,
            dom,
            ui: &self.forms,
            visited: &self.visited_links,
        };
        let options = || ResolveOptions {
            state: &state,
            timeline: Some(&timeline),
            container_sizes: Some(&self.container_sizes),
            style_hidden: true,
            ..ResolveOptions::default()
        };
        let part = previous.and_then(|p| {
            self.stylist
                .style_hidden_subtrees(dom, document, &device, options(), &p, one)
        });
        let (styles, all) = match part {
            Some(styles) => (styles, one.is_none()),
            None => {
                let styles = self.stylist.resolve_with(dom, document, &device, options());
                (styles, true)
            }
        };
        let hidden = HiddenStyles {
            key,
            containers,
            styles,
            all,
        };
        Some(&self.hidden_cache.insert(hidden).styles)
    }

    /// `RUSTOMIUM_VERIFY_STYLE=1`: compares `styles` (after an incremental
    /// restyle, or in use at a paint) with a full resolve, done on the side
    /// (a copy of the timeline; nothing live changes), and reports the
    /// elements that differ (see [`crate::style_check`]).
    fn verify_styles(&mut self, what: &str, dom: &Dom, document: NodeId, styles: &ComputedStyles) {
        let journal = &mut self.check;
        journal.update(dom, document);
        journal.observe(dom, ":hover", self.element_state.hover);
        journal.observe(dom, ":active", self.element_state.active);
        journal.observe(dom, ":focus", self.forms.focused);
        let timeline = RefCell::new(self.timeline.borrow().clone());
        let device = crate::document::device(self.viewport);
        let full = self.stylist.resolve_with(
            dom,
            document,
            &device,
            ResolveOptions {
                state: &crate::forms::FormElementState {
                    base: &self.element_state,
                    dom,
                    ui: &self.forms,
                    visited: &self.visited_links,
                },
                timeline: Some(&timeline),
                container_sizes: Some(&self.container_sizes),
                // (Every element matched and every value computed: the
                // style sharing cache and the memos are checked too.)
                reference: true,
                ..ResolveOptions::default()
            },
        );
        let animated =
            crate::style_check::animated_subtrees(dom, &self.timeline.borrow().animated_elements());
        let (skipped, mut real): (Vec<_>, Vec<_>) =
            rustomium_style::verify::compare_styles(dom, document, styles, &full, &|_| false)
                .into_iter()
                .partition(|m| animated(m.node));
        for m in &mut real {
            m.note = self.timeline.borrow().describe(m.node);
        }
        self.check.report_styles(dom, what, &real, skipped.len());
    }

    /// `RUSTOMIUM_VERIFY_STYLE=1` at a paint that did not restyle: the
    /// styles in use must still be what a full resolve gives (state changes
    /// that invalidated nothing show up here).
    fn verify_styles_in_use(&mut self, dom: &Dom, document: NodeId) {
        if !self.check.wants_stale_check() {
            return;
        }
        if let Some(styles) = self.styles.clone() {
            self.verify_styles("a paint without restyle", dom, document, &styles);
        }
    }

    /// [`Engine::resolve_styles`] for an animation frame: the elements
    /// `animated`, whose values change with time, and what inherits from
    /// them (everything when that cannot be told exactly).
    pub(crate) fn resolve_styles_for_animation(
        &mut self,
        dom: &Dom,
        document: NodeId,
        animated: Vec<NodeId>,
    ) -> ComputedStyles {
        let mut span = trace::span(Category::Style, "Restyle (animations)");
        let t = std::time::Instant::now();
        self.anim_restyle.extend(animated);
        let (styles, incremental) = self.resolve_styles_inner(dom, document);
        span.arg("incremental", incremental);
        crate::stats::add_engine(crate::stats::Kind::Style, !self.painting, t.elapsed());
        crate::stats::count_restyle(incremental);
        styles
    }

    /// Whether the last layout is up to date with the DOM and styles.
    pub(crate) fn layout_is_current(&self, dom: &Dom, document: NodeId) -> bool {
        self.layout.is_some() && self.key == Some(self.key(dom, document))
    }

    /// The styles and fragments of the last layout, for in-place updates.
    pub(crate) fn styles_and_layout_mut(
        &mut self,
    ) -> Option<(&mut ComputedStyles, &mut FragmentTree)> {
        self.reset_metrics();
        match (self.styles.as_mut(), self.layout.as_mut()) {
            (Some(s), Some(l)) => Some((s, l)),
            _ => None,
        }
    }

    /// Restyles (without layout) if any input changed, for queries that
    /// only need computed values (`getComputedStyle()` reads between DOM
    /// writes): the next layout reuses these styles.
    pub(crate) fn ensure_styles(&mut self, dom: &Dom, document: NodeId) -> Option<&ComputedStyles> {
        let key = self.key(dom, document);
        if self.layout.is_some() && self.key.is_some_and(|k| k.same_styles(&key)) {
            return self.styles.as_ref();
        }
        if let Some((k, _)) = &mut self.style_only
            && k.same_styles(&key)
        {
            // Nothing of this document changed since: the next restyle
            // reads the change log from here (see `LayoutKey::dom_version`).
            k.dom_version = key.dom_version;
        } else {
            let traced = trace_enabled().then(std::time::Instant::now);
            let styles = self.resolve_styles(dom, document);
            if let Some(t) = traced {
                eprintln!(
                    "rustomium-renderer: restyle without layout: {:.1} ms",
                    t.elapsed().as_secs_f64() * 1e3
                );
            }
            self.style_only = Some((key, styles));
        }
        self.style_only.as_ref().map(|(_, s)| s)
    }

    /// Seals the styles resolved without a layout, to ask later styles
    /// what changed since.
    #[cfg(test)]
    pub(crate) fn seal_read_styles(&mut self) -> Option<u64> {
        self.style_only.as_mut().map(|(_, s)| s.seal())
    }

    /// Bumped when the scroll containers' offsets change.
    pub(crate) fn element_scroll_epoch(&self) -> u64 {
        self.element_scroll_epoch
    }

    /// Restyles and relays out if any input changed; returns the layout.
    pub(crate) fn ensure_layout(&mut self, dom: &Dom, document: NodeId) -> &FragmentTree {
        self.ensure_layout_scrolled(dom, document);
        // A frame's new layout moves the timelines that follow it: once
        // more styles and layout if that changes an effect. (Between
        // frames, for scripts, they stay where they were.)
        if self.painting && self.timelines_checked != Some(self.layout_count) {
            self.timelines_checked = Some(self.layout_count);
            if self.timelines_moved() && self.sample_timelines(dom, document) {
                let update = self.timeline.borrow_mut().update();
                if update.structure_changed || !update.changing.is_empty() {
                    self.restyle_animated(&update);
                    self.ensure_layout_scrolled(dom, document);
                    self.timelines_checked = Some(self.layout_count);
                }
            }
        }
        self.layout.get_or_insert_with(|| empty_tree(self.viewport))
    }

    /// [`Engine::ensure_layout`] with the progress timelines where they
    /// were.
    fn ensure_layout_scrolled(&mut self, dom: &Dom, document: NodeId) -> &FragmentTree {
        self.ensure_layout_unscrolled(dom, document);
        // Snap containers snap again after a layout.
        if self.snap_checked != Some(self.layout_count) {
            self.snap_checked = Some(self.layout_count);
            self.resnap_after_layout(dom, document);
        }
        // Only a new layout (contents placed unscrolled, sizes changed) or
        // new offsets need a pass over the tree.
        let current = (self.layout_count, self.element_scroll_epoch);
        if self.element_scroll_applied != Some(current) {
            self.element_scroll.retain(|&n, _| dom.contains(n));
            // (No offsets now, and none left by the last pass: the boxes
            // of the new layout, and those it kept, are at the origin.)
            if !self.element_scroll.is_empty() || self.element_scroll_left {
                let tree = self.layout.get_or_insert_with(|| empty_tree(self.viewport));
                rustomium_layout::apply_scroll_offsets(tree, &self.element_scroll);
                self.element_scroll_left = !self.element_scroll.is_empty();
            }
            self.element_scroll_applied = Some(current);
            self.reset_metrics();
        }
        // Fixed boxes stay in the viewport: they move to the document
        // scroll offset (no relayout; a no-op when it did not change).
        {
            let tree = self.layout.get_or_insert_with(|| empty_tree(self.viewport));
            let (x, y) = self.scroll;
            if rustomium_layout::apply_fixed_offsets(tree, Point::new(x, y)) {
                self.metrics_index = None;
                self.metrics_walked = false;
                self.scroll_sizes.get_mut().clear();
                // Frames in fixed boxes moved with them (hit testing).
                if !self.children.is_empty() {
                    let ids: Vec<NodeId> = self.children.keys().copied().collect();
                    for (frame, content) in crate::frames::frame_boxes(tree, &ids) {
                        if let Some(child) = self.children.get_mut(&frame) {
                            child.content = content;
                        }
                    }
                }
            }
        }
        // Sticky boxes follow the scroll offsets (no relayout).
        let sticky = (self.layout_count, self.element_scroll_epoch, self.scroll);
        if self.sticky_applied != Some(sticky) {
            self.sticky_applied = Some(sticky);
            if self.no_sticky_layout != Some(self.layout_count) {
                let tree = self.layout.get_or_insert_with(|| empty_tree(self.viewport));
                let (x, y) = self.scroll;
                let pass = rustomium_layout::apply_sticky_offsets(tree, Point::new(x, y));
                if !pass.any {
                    self.no_sticky_layout = Some(self.layout_count);
                }
                if pass.moved {
                    self.reset_metrics();
                }
            }
        }
        if verify_layouts()
            && let Some(tree) = &self.layout
        {
            // The passes above (and those of layout) skip the subtrees
            // whose child lists remember no box of the kind they look for.
            self.check
                .report_layout(dom, "the fragment kinds", tree.stale_fragment_kinds());
        }
        self.layout.get_or_insert_with(|| empty_tree(self.viewport))
    }

    /// [`Engine::ensure_layout`] before the element scroll offsets are
    /// applied (a new layout places scroll containers' contents unscrolled).
    fn ensure_layout_unscrolled(&mut self, dom: &Dom, document: NodeId) -> &FragmentTree {
        // (`field-sizing: content` controls whose value changed.)
        if self.layout.is_some() && self.widget_cache.borrow().content_changed(dom) {
            self.invalidate_replaced_sizes();
        }
        let key = self.key(dom, document);
        if self.layout.is_none() || self.key != Some(key) {
            let traced = trace_enabled().then(std::time::Instant::now);
            let current = self.style_only.take_if(|(k, _)| k.same_styles(&key));
            let mut styles = match (current, self.key) {
                (Some((_, styles)), _) => styles,
                // Only layout inputs changed: keep the styles.
                (_, Some(k)) if k.same_styles(&key) && self.styles.is_some() => {
                    self.styles.take().expect("checked")
                }
                // (From the styles resolved without a layout, if they are
                // newer than the layout's.)
                _ => self.resolve_styles(dom, document),
            };
            self.style_only = None;
            let styled = traced.map(|t| t.elapsed());
            if self.try_reuse_layout(dom, document, key, &mut styles) {
                if let Some(t) = traced {
                    eprintln!(
                        "rustomium-renderer: layout kept: style {:.1} ms, check {:.1} ms",
                        styled.unwrap_or_default().as_secs_f64() * 1e3,
                        (t.elapsed() - styled.unwrap_or_default()).as_secs_f64() * 1e3
                    );
                }
                return self.layout.get_or_insert_with(|| empty_tree(self.viewport));
            }
            // Container queries: lay out, measure the size containers, and
            // restyle + relayout while their sizes differ from the ones the
            // styles were resolved with. Containment makes a container's
            // size independent of its contents, so each extra pass settles
            // one more level of nesting; steady-state frames reuse the
            // sizes of the previous layout and need no extra pass.
            let mut passes = 0;
            // Extra passes redo the first one's timeline updates (so
            // transitions compare against the previous frame, not against
            // a pass with stale container sizes).
            let snapshot = (!self.container_sizes.is_empty() || self.layout_count == 0)
                .then(|| self.timeline.borrow().clone());
            if let Some(old) = &self.styles {
                crate::layout_reuse::adopt_equal_values(dom, document, old, &mut styles);
            }
            let tree = loop {
                // (An identity for the box tree's memos: it looks only at
                // the elements restyled since the styles of its last pass.)
                styles.seal();
                let tree = self.layout_pass(dom, document, &styles);
                passes += 1;
                let measured = rustomium_layout::container_sizes(&tree);
                if traced.is_some() && passes > 1 {
                    let changed: Vec<String> = measured
                        .iter()
                        .filter(|(k, v)| self.container_sizes.get(k) != Some(v))
                        .map(|(k, v)| format!("{k:?}: {:?} -> {v:?}", self.container_sizes.get(k)))
                        .collect();
                    eprintln!(
                        "rustomium-renderer: container query pass {passes} ({} containers; {})",
                        measured.len(),
                        changed.join(", ")
                    );
                }
                if measured == self.container_sizes || passes >= MAX_CONTAINER_PASSES {
                    if measured != self.container_sizes {
                        self.container_generation += 1;
                    }
                    self.container_sizes = measured;
                    break tree;
                }
                // Restyle inside the containers whose size changed.
                let changed: Vec<NodeId> = measured
                    .iter()
                    .filter(|(k, v)| self.container_sizes.get(k) != Some(v))
                    .map(|(k, _)| *k)
                    .chain(
                        self.container_sizes
                            .keys()
                            .filter(|k| !measured.contains_key(k))
                            .copied(),
                    )
                    .collect();
                self.container_sizes = measured;
                self.container_generation += 1;
                if let Some(t) = &snapshot {
                    *self.timeline.borrow_mut() = t.clone();
                }
                let mut span = trace::span(Category::Style, "Restyle (container queries)");
                span.arg("containers", changed.len());
                let t = std::time::Instant::now();
                let (mut restyled, incremental) =
                    match self.restyle_containers(dom, document, &styles, &changed) {
                        Some(s) => (s, true),
                        None => (self.resolve_all_styles(dom, document), false),
                    };
                if incremental && verify_styles() {
                    self.verify_styles("container query restyle", dom, document, &restyled);
                }
                crate::layout_reuse::adopt_equal_values(dom, document, &styles, &mut restyled);
                styles = restyled;
                crate::stats::add_engine(crate::stats::Kind::Style, !self.painting, t.elapsed());
                crate::stats::count_restyle(incremental);
            };
            if let (Some(t), Some(styled)) = (traced, styled) {
                eprintln!(
                    "rustomium-renderer: layout {}: style {:.1} ms, layout {:.1} ms",
                    self.layout_count + 1,
                    styled.as_secs_f64() * 1e3,
                    (t.elapsed() - styled).as_secs_f64() * 1e3
                );
            }
            self.styles = Some(styles);
            self.key = Some(key);
            self.layout_count += 1;
            crate::stats::count_layout(!self.painting);
            self.wanted_css_images = rustomium_paint::css_image_urls(&tree);
            // `<image>` elements of inline SVG load like CSS images.
            self.wanted_css_images
                .extend(crate::svg::image_hrefs_cached(
                    &mut self.svg_image_hrefs,
                    dom,
                    document,
                ));
            self.layout = Some(tree);
            self.reset_metrics();
        } else if let Some(k) = &mut self.key {
            // Nothing of this document changed, other documents of the
            // arena may have (a frame's): the next restyle and layout
            // check read the change log from here, so a long run of
            // changes elsewhere does not push this document's last
            // restyle out of the log.
            k.dom_version = key.dom_version;
        }
        self.layout.get_or_insert_with(|| empty_tree(self.viewport))
    }

    /// Keeps the last layout for `key` when only the DOM changed since and
    /// none of its changes can affect layout (see [`crate::layout_reuse`]):
    /// equal styles are pointed at the old shared values, paint-only style
    /// changes are patched into the fragments. `styles` are the new styles.
    fn try_reuse_layout(
        &mut self,
        dom: &Dom,
        document: NodeId,
        key: LayoutKey,
        styles: &mut ComputedStyles,
    ) -> bool {
        let (Some(prev), Some(old), Some(_)) =
            (self.key, self.styles.as_ref(), self.layout.as_ref())
        else {
            return false;
        };
        if !reuse_layouts()
            || prev.style_generation != key.style_generation
            || prev.rules_generation != key.rules_generation
            || prev.layout_generation != key.layout_generation
            || prev.viewport != key.viewport
            || prev.same_dom(&key)
        {
            return false;
        }
        let mut span = trace::span(Category::Layout, "Check layout reuse");
        self.reuse_check_count += 1;
        // A long log (most of it often another document's) costs more to
        // look through than laying out again.
        let changes = dom.changes_since(prev.dom_version).map_or(0, <[_]>::len);
        span.arg("changes", changes);
        if rustomium_layout::change_log_too_long(changes, self.layout_cache.borrow().stats.boxes) {
            span.arg("relayout", "a long change log");
            return false;
        }
        if let Some(change) =
            crate::layout_reuse::layout_change(dom, document, prev.dom_version, styles)
        {
            if trace_enabled() {
                eprintln!("rustomium-renderer: relayout: {change}");
            }
            span.arg_with("relayout", || change.to_string());
            return false;
        }
        let diff = match crate::layout_reuse::compare_styles(dom, document, old, styles) {
            Ok(d) => d,
            Err(why) => {
                if trace_enabled() {
                    eprintln!("rustomium-renderer: relayout: styles changed ({why})");
                }
                span.arg_with("relayout", || format!("styles changed ({why})"));
                return false;
            }
        };
        self.reset_metrics();
        let tree = self.layout.as_mut().expect("checked");
        if !diff.paint_only.is_empty() {
            let changed = &diff.paint_only;
            let key_of = |node: NodeId, pseudo: Option<rustomium_layout::PseudoElement>| {
                use rustomium_layout::PseudoElement as L;
                use rustomium_style::selectors::PseudoElement as P;
                let p = match pseudo {
                    None => None,
                    Some(L::Before) => Some(P::Before),
                    Some(L::After) => Some(P::After),
                    Some(L::Marker) => Some(P::Marker),
                    Some(L::Backdrop) => Some(P::Backdrop),
                };
                (node, p)
            };
            // Every fragment of a changed element must hold its old value
            // or values inherited from it (anonymous boxes); other derived
            // values, such as table wrappers', relay out.
            let mut below = diff.decorating.clone();
            let mut decorated = rustomium_dom::NodeSet::default();
            while let Some(n) = below.pop() {
                if decorated.insert(n) {
                    below.extend(dom.flat_children(n).filter(|&c| dom.element(c).is_some()));
                }
            }
            let nodes = changed.keys().map(|&(n, _)| n).chain(decorated);
            let paths = rustomium_layout::FragmentPaths::to(dom, nodes);
            let new = &*styles;
            let current = |n: NodeId, pseudo: Option<rustomium_layout::PseudoElement>| {
                let s = new.element_styles(n)?;
                match pseudo {
                    None => Some(s.primary.clone()),
                    Some(rustomium_layout::PseudoElement::Before) => s.before.clone(),
                    Some(rustomium_layout::PseudoElement::After) => s.after.clone(),
                    Some(_) => None,
                }
            };
            if !rustomium_layout::restyle_fragments_inheriting(
                tree,
                dom,
                &paths,
                &|n, pseudo| changed.get(&key_of(n, pseudo)).cloned(),
                (!diff.decorating.is_empty()).then_some(&current),
            ) {
                if trace_enabled() {
                    eprintln!("rustomium-renderer: relayout: derived values of a changed element");
                }
                span.arg("relayout", "derived values");
                return false;
            }
            rustomium_layout::refresh_document_size(tree);
            // (Only background layers bring other CSS images.)
            if changed
                .values()
                .any(|(a, b)| a.backgrounds != b.backgrounds)
            {
                self.wanted_css_images = rustomium_paint::css_image_urls(tree);
                self.wanted_css_images
                    .extend(crate::svg::image_hrefs_cached(
                        &mut self.svg_image_hrefs,
                        dom,
                        document,
                    ));
            }
        }
        if crate::layout_reuse::svg_images_may_change(dom, prev.dom_version) {
            let tree = self.layout.as_ref().expect("checked");
            self.wanted_css_images = rustomium_paint::css_image_urls(tree);
            self.wanted_css_images
                .extend(crate::svg::image_hrefs_cached(
                    &mut self.svg_image_hrefs,
                    dom,
                    document,
                ));
        }
        for (n, pseudo, style) in diff.equal {
            styles.set_style(n, pseudo, style);
        }
        if verify_layouts() {
            let mut full = self.full_layout_pass(dom, document, styles);
            let fragment_styles = |tree: &mut FragmentTree| {
                let mut out: Vec<(NodeId, Arc<ComputedValues>)> = Vec::new();
                rustomium_layout::restyle_fragments(tree, dom, None, &mut |node, _, _, current| {
                    out.push((node, current.clone()));
                    None
                });
                out
            };
            let kept_styles = fragment_styles(self.layout.as_mut().expect("checked"));
            let fresh_styles = fragment_styles(&mut full);
            let style_difference = kept_styles
                .iter()
                .zip(&fresh_styles)
                .position(|(a, b)| a.0 != b.0 || *a.1 != *b.1)
                .map(|i| {
                    format!(
                        "fragment {i} of {} has other computed values",
                        rustomium_style::verify::element_path(dom, kept_styles[i].0)
                    )
                });
            // The kept layout has its scroll containers scrolled.
            let mut kept = self.layout.clone().expect("checked");
            let (x, y) = self.scroll;
            for tree in [&mut kept, &mut full] {
                rustomium_layout::apply_scroll_offsets(tree, &self.element_scroll);
                rustomium_layout::apply_fixed_offsets(tree, Point::new(x, y));
                rustomium_layout::apply_sticky_offsets(tree, Point::new(x, y));
            }
            let difference =
                rustomium_layout::first_difference(&kept, &full, dom).or(style_difference);
            self.check.update(dom, document);
            self.check.report_layout(dom, "a kept layout", difference);
        }
        self.styles = Some(std::mem::take(styles));
        self.key = Some(key);
        crate::stats::count_layout_kept();
        true
    }

    /// Builds the box tree (the boxes of what changed since the previous
    /// pass, unless `RUSTOMIUM_FULL_BOX_TREE` is set) and lays it out with
    /// `styles`, keeping the layouts of unchanged subtrees of the previous
    /// pass (unless `RUSTOMIUM_FULL_LAYOUT` is set). `RUSTOMIUM_VERIFY_LAYOUT=1`
    /// compares the result with a full layout.
    fn layout_pass(&self, dom: &Dom, document: NodeId, styles: &ComputedStyles) -> FragmentTree {
        let mut span = trace::span(Category::Layout, "Layout");
        span.arg("forced", !self.painting);
        if let Some(by) = trace::forcing() {
            span.arg("forced_by", by.into_owned());
        }
        let t = std::time::Instant::now();
        let incremental = reuse_layouts();
        let tree = self.layout_pass_inner(dom, document, styles, incremental);
        crate::stats::add_engine(crate::stats::Kind::Layout, !self.painting, t.elapsed());
        if incremental {
            let stats = self.layout_cache.borrow().stats;
            span.arg("boxes", stats.boxes)
                .arg("built_boxes", stats.built)
                .arg("built_elements", stats.built_elements)
                .arg("kept_elements", stats.kept_elements)
                .arg("memos", stats.memos)
                .arg("memos_looked_at", stats.memos_looked_at)
                .arg("changes", stats.changes)
                .arg("shaped", stats.shaped)
                .arg("shape_hits", stats.shape_hits)
                .arg("full_build", stats.full_build)
                .arg("full_reason", stats.full_reason)
                .arg("clean_boxes", stats.clean)
                .arg("reused", stats.kept_contexts + stats.kept_blocks)
                .arg("laid_out", stats.laid_out)
                .arg("incremental", stats.incremental)
                .arg("box_tree_ms", stats.build_us as f64 / 1e3)
                .arg("match_ms", stats.match_us as f64 / 1e3)
                .arg("layout_ms", stats.layout_us as f64 / 1e3);
            crate::stats::count_incremental_layout(&stats);
            if trace_enabled() {
                eprintln!(
                    "rustomium-renderer: incremental layout: {} boxes, {} clean, {} kept ({} blocks), {} laid out; box tree {:.1} ms, match {:.1} ms, layout {:.1} ms",
                    stats.boxes,
                    stats.clean,
                    stats.kept_contexts + stats.kept_blocks,
                    stats.kept_blocks,
                    stats.laid_out,
                    stats.build_us as f64 / 1e3,
                    stats.match_us as f64 / 1e3,
                    stats.layout_us as f64 / 1e3
                );
            }
            // The partial build of the box tree against a full one (the
            // layout crate compares them when asked to).
            if let Some(check) = self.layout_cache.borrow_mut().take_box_tree_check() {
                self.check.report_layout(dom, "the box tree", check.err());
            }
            if verify_layouts() && stats.incremental {
                let full = self.layout_pass_inner(dom, document, styles, false);
                self.check.report_layout(
                    dom,
                    "an incremental layout",
                    rustomium_layout::first_difference(&tree, &full, dom),
                );
            }
        }
        tree
    }

    /// A full layout (no kept subtrees), for verification.
    fn full_layout_pass(
        &self,
        dom: &Dom,
        document: NodeId,
        styles: &ComputedStyles,
    ) -> FragmentTree {
        self.layout_pass_inner(dom, document, styles, false)
    }

    fn layout_pass_inner(
        &self,
        dom: &Dom,
        document: NodeId,
        styles: &ComputedStyles,
        incremental: bool,
    ) -> FragmentTree {
        let sizes = ImageSizes(&self.images, &self.ratio_only);
        let mut fonts = self.fonts.borrow_mut();
        // (An incremental pass measures again only the widgets that may
        // have changed.)
        let mut widget_cache = self.widget_cache.borrow_mut();
        let all_widgets;
        let mut epochs = None;
        let widgets = if incremental {
            widget_cache.update(dom, document, styles, &mut fonts);
            let widgets = widget_cache.sizes();
            if verify_layouts() {
                let full = crate::forms::measure_widgets(dom, document, styles, &mut fonts);
                let difference = full
                    .iter()
                    .find(|(n, s)| widgets.get(n) != Some(s))
                    .or_else(|| widgets.iter().find(|(n, _)| !full.contains_key(n)))
                    .map(|(n, _)| {
                        format!(
                            "the widget size of {} kept from an earlier pass",
                            rustomium_style::verify::element_path(dom, *n)
                        )
                    });
                self.check
                    .report_layout(dom, "the widget sizes", difference);
            }
            epochs = Some(crate::forms::hooks_epochs(
                self.layout_generation,
                widget_cache.version(),
                &self.frame_docs,
            ));
            widgets
        } else {
            all_widgets = crate::forms::measure_widgets(dom, document, styles, &mut fonts);
            widget_cache.remember_content_sized(dom, &all_widgets, styles);
            &all_widgets
        };
        let hooks = crate::forms::LayoutHooks {
            base: &sizes,
            widgets,
            dom,
            frames: &self.frame_docs,
            epochs,
        };
        let options = LayoutOptions {
            viewport: Size::new(self.viewport.width, self.viewport.height),
            intrinsic_sizes: Some(&hooks),
        };
        if incremental {
            let mut cache = self.layout_cache.borrow_mut();
            cache.set_verify(verify_layouts());
            cache.set_partial_builds(self.partial_box_trees);
            let change = self.box_tree_inputs.borrow_mut().update(
                self.structure_generation,
                self.viewport,
                &self.frame_docs,
            );
            match change {
                crate::box_inputs::InputChange::None => {}
                crate::box_inputs::InputChange::Frames(f) => cache.rebuild_elements(f.into_iter()),
                crate::box_inputs::InputChange::All => cache.rebuild_box_tree(),
            }
            rustomium_layout::layout_incremental(
                dom, document, styles, &mut fonts, options, &mut cache,
            )
        } else {
            rustomium_layout::layout_with_options(dom, document, styles, &mut fonts, options)
        }
    }

    /// Lays out and paints the frames whose element is in `document` (each
    /// with its own engine sized to the iframe's content box).
    fn paint_frames(
        &mut self,
        dom: &Dom,
        document: NodeId,
    ) -> HashMap<NodeId, crate::frames::FramePaint> {
        let mine = self.sync_children(dom, document);
        let mut out = HashMap::new();
        for (frame, doc) in mine {
            // (Not rendered before its stylesheets arrive.)
            if self.blocked_frames.contains(&doc) {
                continue;
            }
            let Some(child) = self.children.get_mut(&frame) else {
                continue;
            };
            child.engine.blocked_frames.clone_from(&self.blocked_frames);
            child.engine.canvas_images = self.canvas_images.clone();
            child.engine.webgl_surfaces = self.webgl_surfaces.clone();
            let r = child.engine.paint(dom, doc);
            child.document_size = (r.width, r.height);
            out.insert(
                frame,
                crate::frames::FramePaint {
                    list: r.list,
                    background: r.canvas,
                    scroll: child.engine.scroll,
                },
            );
        }
        out
    }

    /// Creates or updates the engines of the frames whose element is in
    /// `document` (sized to the iframe's content box in the last layout)
    /// and returns them as (frame element, its document).
    fn sync_children(&mut self, dom: &Dom, document: NodeId) -> Vec<(NodeId, NodeId)> {
        let mine = crate::frames::frames_of(dom, document, &self.frame_docs);
        let ids: Vec<NodeId> = mine.iter().map(|f| f.0).collect();
        let boxes = match self.layout.as_ref() {
            Some(t) => crate::frames::frame_boxes(t, &ids),
            None => HashMap::new(),
        };
        self.children.retain(|k, _| boxes.contains_key(k));
        self.pdf_frames.borrow_mut().prune(dom);
        let mut out = Vec::new();
        for (frame, doc) in mine {
            let Some(content) = boxes.get(&frame).copied() else {
                continue;
            };
            let viewport = Viewport {
                width: content.width.max(0.0),
                height: content.height.max(0.0),
                scale: self.viewport.scale,
                dark: self.viewport.dark,
            };
            let child = self
                .children
                .entry(frame)
                .or_insert_with(|| crate::frames::ChildFrame {
                    engine: Engine::new(self.fonts.clone(), viewport),
                    document: doc,
                    content,
                    document_size: (0.0, 0.0),
                    parent_generation: u64::MAX,
                    parent_layout_generation: u64::MAX,
                    parent_structure_generation: u64::MAX,
                    parent_rules_generation: u64::MAX,
                });
            let docs = nested_frame_documents(dom, doc, &self.frame_docs);
            if child.document != doc {
                child.document = doc;
                child.engine.scroll = (0.0, 0.0);
                child.parent_generation = u64::MAX;
                // The previous document's `<link>` sheets.
                child.engine.stylist.retain_external_stylesheets(|owner| {
                    dom.contains(owner) && docs.contains(&dom.node_document(owner))
                });
            }
            child.content = content;
            child.engine.viewport = viewport;
            // A PDF viewer document in the frame paints its pages.
            if !Rc::ptr_eq(&child.engine.pdf_frames, &self.pdf_frames) {
                child.engine.pdf_frames = self.pdf_frames.clone();
            }
            child.engine.pdf = self.pdf_frames.borrow_mut().view_for(dom, doc);
            child.engine.frame_docs.clone_from(&self.frame_docs);
            child.engine.remote_frames.clone_from(&self.remote_frames);
            if child.engine.element_state != self.element_state {
                child.engine.set_element_state(self.element_state);
            }
            let rules_changed = child.parent_rules_generation != self.rules_generation;
            // `<link>` stylesheets of the frame document, and of the frame
            // documents nested in it (their engines are the child's
            // children, which copy from the child's stylist), are loaded by
            // the page's document into the top engine's stylist.
            if child.parent_generation != self.style_generation {
                child.parent_generation = self.style_generation;
                child.parent_layout_generation = self.layout_generation;
                child.parent_structure_generation = self.structure_generation;
                child.parent_rules_generation = self.rules_generation;
                copy_loaded_sheets(&self.stylist, &mut child.engine.stylist, dom, &docs);
                child.engine.images.clone_from(&self.images);
                child.engine.ratio_only.clone_from(&self.ratio_only);
                child.engine.css_images.clone_from(&self.css_images);
                child.engine.invalidate_style();
            } else if rules_changed {
                // A stylesheet of the parent's loads finished (the frame's
                // own `<link>`s are among them): incremental restyle.
                child.parent_rules_generation = self.rules_generation;
                copy_loaded_sheets(&self.stylist, &mut child.engine.stylist, dom, &docs);
                child.engine.invalidate_rules();
            }
            if child.parent_layout_generation != self.layout_generation {
                // Only images or frames changed: styles stay valid.
                child.parent_layout_generation = self.layout_generation;
                child.engine.images.clone_from(&self.images);
                child.engine.ratio_only.clone_from(&self.ratio_only);
                child.engine.css_images.clone_from(&self.css_images);
                if child.parent_structure_generation == self.structure_generation {
                    child.engine.invalidate_replaced_sizes();
                } else {
                    child.parent_structure_generation = self.structure_generation;
                    child.engine.invalidate_layout();
                }
            }
            out.push((frame, doc));
        }
        out
    }

    /// The engine of the frame document `doc` (nested at any depth) for a
    /// query: the frame engines are brought up to date first (a script
    /// may ask before the frame was ever painted).
    pub(crate) fn frame_engine(
        &mut self,
        dom: &Dom,
        document: NodeId,
        doc: NodeId,
    ) -> Option<(&mut Engine, (f32, f32))> {
        if !self.frame_docs.iter().any(|&(_, d)| d == doc) {
            return None;
        }
        self.sync_frame_engines(dom, document, 0);
        self.engine_for(doc)
    }

    /// The engine that lays out `doc`: this one, or the (synced) engine
    /// of the frame showing it when `doc` is one of this page's frame
    /// documents.
    ///
    /// Queries about a frame document (`Range.getClientRects()`,
    /// `caretPositionFromPoint()`, the selection's text) used to lay out
    /// the frame document with the page's engine: in the page's viewport,
    /// replacing the page's own layout until the next DOM change (or,
    /// with a current layout, answering from the page's layout, where
    /// the frame's text is not).
    pub(crate) fn engine_for_document(&mut self, dom: &Dom, doc: NodeId) -> &mut Engine {
        if !self.frame_docs.iter().any(|&(_, d)| d == doc) {
            return self;
        }
        // The page's document: up the chain of frame elements.
        let mut top = doc;
        for _ in 0..=16 {
            match self.frame_docs.iter().find(|&&(_, d)| d == top) {
                Some(&(f, _)) if dom.contains(f) => top = dom.node_document(f),
                _ => break,
            }
        }
        if top == doc || self.frame_docs.iter().any(|&(_, d)| d == top) {
            return self;
        }
        self.sync_frame_engines(dom, top, 0);
        if self.engine_for(doc).is_none() {
            return self;
        }
        self.engine_for(doc).map(|(e, _)| e).expect("checked")
    }

    /// `Range.getClientRects()` of a range in `doc` (the page's document
    /// or a frame's), in that document's coordinates (forces layout).
    pub(crate) fn range_rects(
        &mut self,
        dom: &Dom,
        doc: NodeId,
        range: &rustomium_dom::RangeBounds,
    ) -> Vec<Rect> {
        let engine = self.engine_for_document(dom, doc);
        let tree = engine.ensure_layout(dom, doc);
        crate::selection::range_rects(tree, dom, range)
    }

    /// The DOM position nearest to the point (`x`, `y`) of `doc`'s
    /// viewport scrolled by `scroll` (the page's scroll offset, which the
    /// caller added): `caretPositionFromPoint()` (forces layout).
    pub(crate) fn caret_position(
        &mut self,
        dom: &Dom,
        doc: NodeId,
        x: f32,
        y: f32,
    ) -> Option<rustomium_dom::BoundaryPoint> {
        let page_scroll = self.scroll;
        let in_frame = self.frame_docs.iter().any(|&(_, d)| d == doc);
        let engine = self.engine_for_document(dom, doc);
        // A frame document's point: in its own scroll offset.
        let (x, y) = if in_frame {
            (
                x - page_scroll.0 + engine.scroll.0,
                y - page_scroll.1 + engine.scroll.1,
            )
        } else {
            (x, y)
        };
        let hit = engine.hit_test(dom, doc, x, y);
        let tree = engine.ensure_layout(dom, doc);
        crate::selection::caret_position(tree, dom, hit, x, y)
    }

    /// The rendered text of `doc`'s selection (forces layout).
    pub(crate) fn selection_text(&mut self, dom: &Dom, doc: NodeId) -> Option<String> {
        let b = crate::selection::current_selection(dom, doc)?;
        let engine = self.engine_for_document(dom, doc);
        let tree = engine.ensure_layout(dom, doc);
        Some(crate::selection::rendered_text(tree, dom, &b))
    }

    /// `innerText` of `node` (of `document` or one of its frame
    /// documents): its rendered text, or `None` if it is not being
    /// rendered. Restyles if needed; never lays out (the rendered text
    /// only depends on computed values).
    pub(crate) fn inner_text(
        &mut self,
        dom: &Dom,
        document: NodeId,
        node: NodeId,
    ) -> Option<String> {
        if !dom.contains(node) {
            return None;
        }
        let doc = dom.node_document(node);
        if doc != document {
            let (engine, _) = self.frame_engine(dom, document, doc)?;
            return engine.inner_text(dom, doc, node);
        }
        let styles = self.ensure_styles(dom, document)?;
        crate::inner_text::inner_text(dom, styles, node)
    }

    /// Lays out this document and syncs its frame engines, recursively.
    pub(crate) fn sync_frame_engines(&mut self, dom: &Dom, document: NodeId, depth: u32) {
        if depth > 16 {
            return;
        }
        self.ensure_layout(dom, document);
        for (frame, doc) in self.sync_children(dom, document) {
            if let Some(child) = self.children.get_mut(&frame)
                && child
                    .engine
                    .frame_docs
                    .iter()
                    .any(|&(f, _)| dom.contains(f) && dom.node_document(f) == doc)
            {
                child.engine.sync_frame_engines(dom, doc, depth + 1);
            }
        }
    }

    /// The innermost frame (by element) containing the document point.
    fn frame_at(&mut self, x: f32, y: f32) -> Option<&mut crate::frames::ChildFrame> {
        let key = self
            .children
            .iter()
            .find(|(_, c)| c.content.contains(Point::new(x, y)))
            .map(|(k, _)| *k)?;
        self.children.get_mut(&key)
    }

    /// Sets the offset of scroll container `node` (applied to the layout
    /// by the next [`Engine::ensure_layout`]).
    pub(crate) fn set_element_scroll(&mut self, node: NodeId, to: (f32, f32)) {
        self.element_scroll.insert(node, to);
        self.element_scroll_epoch += 1;
    }

    /// Scrolls scroll container `node` to `(x, y)` (clamped to its
    /// scrollable overflow; snapped as `snap` intends, `None`: not
    /// snapped); returns whether its offset changed.
    pub(crate) fn scroll_element_to(
        &mut self,
        dom: &Dom,
        document: NodeId,
        node: NodeId,
        x: f32,
        y: f32,
        snap: Option<rustomium_layout::scroll_snap::SnapIntent>,
    ) -> bool {
        if !dom.contains(node) {
            return false;
        }
        // Nodes of frame documents scroll in the frame's engine.
        let doc = dom.node_document(node);
        if doc != document
            && let Some((engine, _)) = self.frame_engine(dom, document, doc)
        {
            return engine.scroll_element_to(dom, doc, node, x, y, snap);
        }
        // (Scripts give the offset in the element's unzoomed CSS px.)
        let zoom = self.effective_zoom(node) as f32;
        let (x, y) = (x * zoom, y * zoom);
        let (x, y) = match snap {
            Some(intent) => self.snap_position(dom, document, Some(node), x, y, intent),
            None => (x, y),
        };
        let Some(c) = rustomium_layout::scroll_containers(self.ensure_layout(dom, document))
            .into_iter()
            .find(|c| c.node == node)
        else {
            return false;
        };
        let fix = |v: f32, max: f32| {
            if v.is_finite() {
                v.clamp(0.0, max)
            } else {
                0.0
            }
        };
        let to = (fix(x, c.max.0), fix(y, c.max.1));
        if to == c.offset {
            return false;
        }
        self.element_scroll.insert(node, to);
        self.element_scroll_epoch += 1;
        true
    }

    /// Where a scroll of `node` to `(x, y)` (in its unzoomed CSS px, as
    /// scripts give it) ends: within its scroll range, and at the start for
    /// a box that has nothing to scroll.
    pub(crate) fn clamp_element_scroll(
        &mut self,
        dom: &Dom,
        document: NodeId,
        node: NodeId,
        x: f32,
        y: f32,
    ) -> (f32, f32) {
        if !dom.contains(node) {
            return (0.0, 0.0);
        }
        let doc = dom.node_document(node);
        if doc != document
            && let Some((engine, _)) = self.frame_engine(dom, document, doc)
        {
            return engine.clamp_element_scroll(dom, doc, node, x, y);
        }
        let zoom = self.effective_zoom(node) as f32;
        let max = rustomium_layout::scroll_containers(self.ensure_layout(dom, document))
            .into_iter()
            .find(|c| c.node == node)
            .map_or((0.0, 0.0), |c| c.max);
        let fix = |v: f32, max: f32| {
            if v.is_finite() {
                v.clamp(0.0, max / zoom)
            } else {
                0.0
            }
        };
        (fix(x, max.0), fix(y, max.1))
    }

    /// Wheel input at a document point over `target` (the element hit
    /// there): scrolls the innermost scroll container among `target`'s
    /// inclusive ancestors whose scrollport contains the point and that
    /// can scroll by `(dx, dy)`. Returns the scrolled element.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn scroll_box_at(
        &mut self,
        dom: &Dom,
        document: NodeId,
        target: NodeId,
        x: f32,
        y: f32,
        dx: f32,
        dy: f32,
    ) -> Option<NodeId> {
        if !dom.contains(target) {
            return None;
        }
        if let Some(child) = self.frame_at(x, y) {
            let (lx, ly) = child.to_local(x, y);
            let doc = child.document;
            if dom.node_document(target) == doc {
                return child.engine.scroll_box_at(dom, doc, target, lx, ly, dx, dy);
            }
        }
        let containers = rustomium_layout::scroll_containers(self.ensure_layout(dom, document));
        let chain: Vec<NodeId> = std::iter::once(target)
            .chain(dom.ancestors(target))
            .collect();
        let c = containers
            .iter()
            .rev()
            .filter(|c| c.scrollport.contains(Point::new(x, y)) && c.can_scroll(dx, dy))
            .filter_map(|c| {
                chain
                    .iter()
                    .position(|&n| n == c.node)
                    .map(|depth| (depth, c))
            })
            .min_by_key(|(depth, _)| *depth)
            .map(|(_, c)| *c)?;
        let step = |d: f32, user: bool| if user { d } else { 0.0 };
        let (ox, oy) = c.offset;
        self.scroll_element_to(
            dom,
            document,
            c.node,
            ox + step(dx, c.user.0),
            oy + step(dy, c.user.1),
            Some(rustomium_layout::scroll_snap::SnapIntent::Directional),
        )
        .then_some(c.node)
    }

    /// Scrolls the innermost scrollable frame under the point; returns
    /// whether a frame scrolled (or could have: the wheel is consumed).
    pub(crate) fn scroll_frame_at(&mut self, x: f32, y: f32, dx: f32, dy: f32) -> bool {
        let Some(child) = self.frame_at(x, y) else {
            return false;
        };
        let (lx, ly) = child.to_local(x, y);
        if child.engine.scroll_frame_at(lx, ly, dx, dy) {
            return true;
        }
        if child.scrollable() {
            child.scroll_by(dx, dy);
            return true;
        }
        false
    }

    /// The frame (at any depth) that shows `doc`.
    pub(crate) fn child_for_document(
        &mut self,
        doc: NodeId,
    ) -> Option<&mut crate::frames::ChildFrame> {
        let key = self
            .children
            .iter()
            .find(|(_, c)| c.document == doc)
            .map(|(k, _)| *k);
        if let Some(k) = key {
            return self.children.get_mut(&k);
        }
        for c in self.children.values_mut() {
            if let Some(f) = c.engine.child_for_document(doc) {
                return Some(f);
            }
        }
        None
    }

    /// The PDF viewers shown in frames (at any depth): their document,
    /// view, vertical scroll offset and frame height.
    pub(crate) fn pdf_frame_views(
        &self,
        out: &mut Vec<(NodeId, Rc<crate::pdf::PdfView>, f32, f32)>,
    ) {
        for c in self.children.values() {
            if let Some(p) = &c.engine.pdf {
                out.push((c.document, p.clone(), c.engine.scroll.1, c.content.height));
            }
            c.engine.pdf_frame_views(out);
        }
    }

    /// The engine (this one or a frame's) that lays out `doc`, with the
    /// offset from that document's coordinates to this one's.
    pub(crate) fn engine_for(&mut self, doc: NodeId) -> Option<(&mut Engine, (f32, f32))> {
        let mut found = None;
        for (k, c) in &self.children {
            if c.document == doc || c.engine.contains_document(doc) {
                found = Some(*k);
                break;
            }
        }
        let child = self.children.get_mut(&found?)?;
        let (sx, sy) = child.engine.scroll;
        let base = (child.content.x - sx, child.content.y - sy);
        if child.document == doc {
            return Some((&mut child.engine, base));
        }
        let (e, (ox, oy)) = child.engine.engine_for(doc)?;
        Some((e, (base.0 + ox, base.1 + oy)))
    }

    /// The content box of the frame element `frame` in its document's
    /// coordinates (forces layout of that document).
    pub(crate) fn frame_content_box(
        &mut self,
        dom: &Dom,
        document: NodeId,
        frame: NodeId,
    ) -> Option<Rect> {
        if !dom.contains(frame) {
            return None;
        }
        let doc = dom.node_document(frame);
        if doc != document {
            let (engine, _) = self.frame_engine(dom, document, doc)?;
            return engine.frame_content_box(dom, doc, frame);
        }
        let tree = self.ensure_layout(dom, document);
        crate::frames::frame_boxes(tree, &[frame]).remove(&frame)
    }

    /// Where `node`, an element inside an inline `<svg>`, is (forces
    /// layout); `None` if it is not rendered.
    pub(crate) fn svg_geometry(
        &mut self,
        dom: &Dom,
        document: NodeId,
        node: NodeId,
    ) -> Option<rustomium_script::SvgGeometry> {
        if !dom.contains(node) {
            return None;
        }
        let doc = dom.node_document(node);
        if doc != document {
            let (engine, _) = self.frame_engine(dom, document, doc)?;
            return engine.svg_geometry(dom, doc, node);
        }
        let root = rustomium_svg::outermost_svg(dom, node)?;
        // The content box of the root and the transform of its boxes.
        let (content, transform) = self
            .with_fragments(dom, document, root, |engine, entry| {
                let tree = engine.layout.as_ref()?;
                let (path, abs) = entry.first.as_ref()?;
                let b = MetricsIndex::box_at(tree, path)?;
                let p = padding_box(b, *abs);
                let e = b.padding;
                let content = Rect::new(
                    p.x + e.left,
                    p.y + e.top,
                    (p.width - e.left - e.right).max(0.0),
                    (p.height - e.top - e.bottom).max(0.0),
                );
                Some((content, MetricsIndex::transform_at(tree, path)))
            })
            .flatten()?;
        crate::svg::element_geometry(
            dom,
            document,
            root,
            node,
            self.styles.as_ref()?,
            &self.fonts,
            content,
            transform,
            &mut self.svg_texts,
        )
    }

    pub(crate) fn contains_document(&self, doc: NodeId) -> bool {
        self.children
            .values()
            .any(|c| c.document == doc || c.engine.contains_document(doc))
    }

    /// Lays out (if needed) and paints.
    pub(crate) fn paint(&mut self, dom: &Dom, document: NodeId) -> Rendered {
        self.painting = true;
        self.ensure_layout(dom, document);
        self.painting = false;
        if verify_styles() {
            self.verify_styles_in_use(dom, document);
        }
        let frames = self.paint_frames(dom, document);
        let mut span = trace::span(Category::Paint, "Paint");
        let paint_started = std::time::Instant::now();
        let tree = self.layout.get_or_insert_with(|| empty_tree(self.viewport));
        let canvases = self.canvas_images.clone();
        let canvases = canvases.borrow();
        let webgl = self.webgl_surfaces.clone();
        let webgl = webgl.borrow();
        let raster = Images(&self.images, &self.css_images, &canvases, &webgl);
        // Inline `<svg>` and SVG images paint as vectors.
        let new_provider = || {
            crate::svg::Provider::new(
                &raster,
                dom,
                document,
                self.styles.as_ref(),
                &self.fonts,
                &self.css_images,
                self.viewport.scale,
            )
            .with_pdf(self.pdf.as_deref())
        };
        let mut provider = new_provider();
        if paint_cache_enabled() {
            self.vectors.borrow_mut().begin(
                dom,
                document,
                self.layout_generation,
                self.viewport.scale,
            );
            provider = provider.with_vectors(&self.vectors);
        }
        if let Some(pdf) = &self.pdf {
            pdf.set_near(pdf.pages_near(self.scroll.1, self.viewport.height));
        }
        let painter = crate::forms::Painter {
            dom,
            fonts: &self.fonts,
            state: crate::forms::paint_state(&self.forms, &self.element_state, self.viewport.dark),
        };
        let frame_painter = crate::frames::FramePainter {
            inner: &painter,
            frames: &frames,
            remote: &self.remote_frames,
        };
        // Selection and find-in-page highlights (crate::selection).
        let highlights =
            crate::selection::highlights(&mut self.selection, tree, dom, document, &self.styles);
        let highlight_painter = crate::selection::HighlightPainter {
            inner: &frame_painter,
            highlights: &highlights,
        };
        let options = PaintOptions {
            images: Some(&provider),
            widgets: Some(&highlight_painter),
            device_scale: self.viewport.scale,
            skip_backgrounds: false,
        };
        let mut list = if paint_cache_enabled() {
            rustomium_paint::paint_cached(tree, options, &mut self.paint_cache)
        } else {
            rustomium_paint::paint_with_options(tree, options)
        };
        if crate::style_check::paint_enabled() {
            // (The kept items against a paint without them.)
            let provider = new_provider();
            let options = PaintOptions {
                images: Some(&provider),
                ..options
            };
            let fresh = rustomium_paint::paint_with_options(tree, options);
            let size = tree.document_size();
            let difference = rustomium_paint::first_difference(&list, &fresh)
                .filter(|_| !crate::style_check::look_alike(&list, &fresh, size));
            self.check.report_paint(dom, difference);
        }
        crate::selection::paint_caret(
            &mut self.selection,
            tree,
            dom,
            document,
            &self.styles,
            &mut list,
        );
        {
            let (sx, sy) = self.scroll;
            let visible = Rect::new(sx, sy, self.viewport.width, self.viewport.height);
            let mut fonts = self.fonts.borrow_mut();
            crate::forms::paint_overlays(
                dom,
                tree,
                &mut self.forms,
                self.viewport.dark,
                visible,
                &mut fonts,
                &mut list,
            );
        }
        let bg = tree.canvas_background;
        let background = if bg.is_transparent() {
            Color::WHITE
        } else {
            let ch = |v: f32| (v.clamp(0.0, 1.0) * 255.0).round() as u8;
            // Blend a translucent canvas colour over white.
            let a = bg.a.clamp(0.0, 1.0);
            let mix = |c: f32| ch(c * a + (1.0 - a));
            Color::rgba(mix(bg.r), mix(bg.g), mix(bg.b), 255)
        };
        let canvas = (!bg.is_transparent()).then_some(background);
        let size = tree.document_size();
        // Scrollable frames are left to the renderer; `overflow` scrollers
        // are scrolled by the browser's compositor (see `scroll_tree`).
        let scroll_regions = self
            .children
            .values()
            .filter(|c| c.scrollable())
            .map(|c| c.content)
            .collect();
        let (scrollers, scroller_nodes) = scroll_tree(tree);
        crate::stats::add(crate::stats::Kind::Paint, paint_started.elapsed());
        self.check.end_frame();
        span.arg("display_items", list.len());
        Rendered {
            list: Arc::new(list),
            width: size.width,
            height: size.height,
            background,
            canvas,
            scroll_regions,
            scrollers,
            scroller_nodes,
        }
    }

    /// Paints `page`, one page of the print layout now in this engine (see
    /// `crate::print`): images, form controls and frames as on screen, no
    /// selection, caret or form popups; backgrounds only with
    /// `backgrounds`.
    pub(crate) fn paint_page(
        &mut self,
        dom: &Dom,
        document: NodeId,
        page: &FragmentTree,
        backgrounds: bool,
    ) -> DisplayList {
        let frames = self.paint_frames(dom, document);
        let canvases = self.canvas_images.clone();
        let canvases = canvases.borrow();
        let webgl = self.webgl_surfaces.clone();
        let webgl = webgl.borrow();
        let raster = Images(&self.images, &self.css_images, &canvases, &webgl);
        let provider = crate::svg::Provider::new(
            &raster,
            dom,
            document,
            self.styles.as_ref(),
            &self.fonts,
            &self.css_images,
            self.viewport.scale,
        )
        .with_pdf(self.pdf.as_deref());
        let painter = crate::forms::Painter {
            dom,
            fonts: &self.fonts,
            state: crate::forms::paint_state(&self.forms, &self.element_state, false),
        };
        let frame_painter = crate::frames::FramePainter {
            inner: &painter,
            frames: &frames,
            remote: &self.remote_frames,
        };
        let options = PaintOptions {
            images: Some(&provider),
            widgets: Some(&frame_painter),
            device_scale: self.viewport.scale,
            skip_backgrounds: !backgrounds,
        };
        rustomium_paint::paint_with_options(page, options)
    }

    /// Sets the `:hover` / `:active` state; returns whether it changed (the
    /// next layout then restyles).
    pub(crate) fn set_element_state(&mut self, state: ElementState) -> bool {
        if state == self.element_state {
            return false;
        }
        self.element_state = state;
        self.invalidate_style();
        true
    }

    /// [`Engine::set_element_state`] that restyles only what the change
    /// can affect when the selectors tell (see [`Engine::hover_reach`]):
    /// the elements whose `:hover` / `:active` state changed (the pointed
    /// elements and their ancestors below the common one), and the
    /// subtrees of those a `.menu:hover .item` reads, are noted as changed
    /// in `dom`, so the next restyle is incremental (its `:has()`
    /// invalidation covers `.card:has(a:hover)`). Everything is restyled
    /// when a selector reads the state of an earlier sibling, or when a
    /// formerly pointed element is gone.
    pub(crate) fn set_element_state_scoped(&mut self, dom: &mut Dom, state: ElementState) -> bool {
        /// Most elements noted for a scoped restyle (beyond, restyle all).
        const MAX_NOTED: usize = 2000;
        if state == self.element_state {
            return false;
        }
        let old = self.element_state;
        let reach = self.hover_reach();
        let noted = (|| {
            if reach.everything {
                return Err("a selector reads the state of a sibling");
            }
            let mut changed = Vec::new();
            for (a, b) in [(old.hover, state.hover), (old.active, state.active)] {
                if a == b {
                    continue;
                }
                if a.is_some_and(|n| !dom.contains(n)) {
                    return Err("the element pointed before is gone");
                }
                let chain = |n: Option<NodeId>| -> Vec<NodeId> {
                    n.filter(|&n| dom.contains(n))
                        .map(|n| {
                            std::iter::once(n)
                                .chain(dom.ancestors(n))
                                .filter(|&e| dom.element(e).is_some())
                                .collect()
                        })
                        .unwrap_or_default()
                };
                let (ca, cb) = (chain(a), chain(b));
                changed.extend(ca.iter().filter(|n| !cb.contains(n)));
                changed.extend(cb.iter().filter(|n| !ca.contains(n)));
            }
            let mut noted = Vec::new();
            if reach.elements || reach.ancestors {
                noted.extend(changed.iter().copied());
            }
            if reach.subtrees {
                for &n in &changed {
                    if !dom
                        .element(n)
                        .is_some_and(|e| self.hover_reaches_subtree_of(e))
                    {
                        continue;
                    }
                    noted.extend(
                        dom.descendants(n)
                            .skip(1)
                            .filter(|&d| dom.element(d).is_some())
                            .take(MAX_NOTED + 1),
                    );
                    if noted.len() > MAX_NOTED {
                        return Err("too many elements");
                    }
                }
            }
            if noted.len() > MAX_NOTED {
                return Err("too many elements");
            }
            Ok(noted)
        })();
        if trace::enabled() {
            let args = match &noted {
                Ok(n) => rustomium_base::trace_args![("restyled", n.len())],
                Err(why) => rustomium_base::trace_args![("restyled", "all"), ("why", *why)],
            };
            trace::instant(Category::Style, "Hover state changed", args);
        }
        let Ok(noted) = noted else {
            return self.set_element_state(state);
        };
        for n in noted {
            dom.note_state_change(n);
        }
        self.adopt_element_state(state);
        true
    }

    /// Sets the element state of this engine and its frame engines without
    /// invalidating their styles (the changes were noted in the DOM).
    fn adopt_element_state(&mut self, state: ElementState) {
        self.element_state = state;
        for child in self.children.values_mut() {
            child.engine.adopt_element_state(state);
        }
    }

    /// Whether a change of the `:hover` / `:active` state of `e` may
    /// restyle its descendants, in this document or its frames.
    fn hover_reaches_subtree_of(&self, e: &rustomium_dom::ElementData) -> bool {
        self.styles
            .as_ref()
            .is_none_or(|s| s.hover_reaches_subtree_of(e))
            || self
                .children
                .values()
                .any(|c| c.engine.hover_reaches_subtree_of(e))
    }

    /// What a change of the hovered or active element can restyle, in
    /// this document and its frames (everything before the first restyle).
    pub(crate) fn hover_reach(&self) -> rustomium_style::FocusReach {
        let own = self
            .styles
            .as_ref()
            .map_or(rustomium_style::FocusReach::EVERYTHING, |s| s.hover_reach());
        self.children
            .values()
            .fold(own, |r, c| r.union(c.engine.hover_reach()))
    }

    /// The cursor for a document position (forces layout).
    pub(crate) fn cursor_at(
        &mut self,
        dom: &Dom,
        document: NodeId,
        x: f32,
        y: f32,
        over_link: bool,
    ) -> crate::protocol::PageCursor {
        let hit = self.hit_test(dom, document, x, y);
        match self.styles.as_ref() {
            Some(styles) => crate::element_state::cursor_for_hit(dom, styles, hit, over_link),
            None => crate::protocol::PageCursor::Default,
        }
    }

    /// The scrollable document size (forces layout).
    pub(crate) fn document_size(&mut self, dom: &Dom, document: NodeId) -> Size {
        self.ensure_layout(dom, document).document_size()
    }

    /// Clamps a scroll offset to the scrollable area (forces layout).
    pub(crate) fn clamp_scroll(
        &mut self,
        dom: &Dom,
        document: NodeId,
        x: f32,
        y: f32,
    ) -> (f32, f32) {
        let size = self.document_size(dom, document);
        let max_x = (size.width - self.viewport.width).max(0.0);
        let max_y = (size.height - self.viewport.height).max(0.0);
        let fix = |v: f32, max: f32| {
            if v.is_finite() {
                v.clamp(0.0, max)
            } else {
                0.0
            }
        };
        (fix(x, max_x), fix(y, max_y))
    }

    /// The node at a document position (forces layout).
    pub(crate) fn hit_test(
        &mut self,
        dom: &Dom,
        document: NodeId,
        x: f32,
        y: f32,
    ) -> Option<NodeId> {
        let hit = self
            .ensure_layout(dom, document)
            .hit_test(Point::new(x, y))?;
        let node = dom.contains(hit.node).then_some(hit.node)?;
        // Into frames: the frame document's node under the point.
        if let Some(child) = self.children.get_mut(&node)
            && child.content.contains(Point::new(x, y))
        {
            let (lx, ly) = child.to_local(x, y);
            let doc = child.document;
            return child.engine.hit_test(dom, doc, lx, ly).or(Some(node));
        }
        Some(node)
    }

    /// The element under a document position: the hit node, or its parent
    /// element for text.
    pub(crate) fn element_at(
        &mut self,
        dom: &Dom,
        document: NodeId,
        x: f32,
        y: f32,
    ) -> Option<NodeId> {
        let n = self.hit_test(dom, document, x, y)?;
        if dom.element(n).is_some() {
            Some(n)
        } else {
            dom.parent_element(n)
        }
    }

    /// CSSOM View information about `node` (forces layout).
    pub(crate) fn metrics(
        &mut self,
        dom: &Dom,
        document: NodeId,
        node: NodeId,
    ) -> Option<ElementMetrics> {
        // Nodes of frame documents are measured by the frame's engine.
        if dom.contains(node) {
            let doc = dom.node_document(node);
            if doc != document
                && let Some((engine, _)) = self.frame_engine(dom, document, doc)
            {
                return engine.metrics(dom, doc, node);
            }
        }
        let mut m = self
            .with_fragments(dom, document, node, |engine, entry| {
                engine.metrics_of(dom, node, entry)
            })
            .flatten()?;
        m.zoom = self.effective_zoom(node);
        Some(m)
    }

    /// Runs `f` with the fragments of `node` in the current layout (forces
    /// layout); `None` if it has none. The first query of a layout walks
    /// the fragment tree for its node alone, the second builds the index
    /// of all nodes (see [`MetricsIndex`]).
    fn with_fragments<R>(
        &mut self,
        dom: &Dom,
        document: NodeId,
        node: NodeId,
        f: impl FnOnce(&Engine, &NodeFragments) -> R,
    ) -> Option<R> {
        self.ensure_layout(dom, document);
        if self.metrics_index.is_none() {
            if !self.metrics_walked {
                self.metrics_walked = true;
                let walked = MetricsIndex::find(self.layout.as_ref()?, dom, node)?;
                return Some(f(self, &walked));
            }
            self.metrics_index = Some(MetricsIndex::build(self.layout.as_ref()?));
        }
        let entry = self.metrics_index.as_ref()?.fragments(node)?;
        Some(f(self, &entry))
    }

    /// The answer to one geometry query about `node` (forces layout):
    /// [`ElementMetrics::geometry`] of [`Engine::metrics`], computing
    /// only what the query asks for (no copies of the box lists, no
    /// `offsetParent` lookup and no walk of the descendants unless the
    /// query is about them).
    pub(crate) fn geometry(
        &mut self,
        dom: &Dom,
        document: NodeId,
        node: NodeId,
        query: GeometryQuery,
    ) -> Option<Geometry> {
        // Nodes of frame documents are measured by the frame's engine.
        if dom.contains(node) {
            let doc = dom.node_document(node);
            if doc != document
                && let Some((engine, _)) = self.frame_engine(dom, document, doc)
            {
                return engine.geometry(dom, doc, node, query);
            }
        }
        let mut g = self
            .with_fragments(dom, document, node, |engine, entry| {
                engine.geometry_of(dom, node, entry, query)
            })
            .flatten()?;
        // (See `Geometry::apply_zoom`.)
        g.apply_zoom(query, self.effective_zoom(node));
        Some(g)
    }

    /// The effective zoom of `node` (1 without a style).
    fn effective_zoom(&self, node: NodeId) -> f64 {
        self.styles
            .as_ref()
            .and_then(|s| s.element_styles(node))
            .map_or(1.0, |s| f64::from(s.primary.effective_zoom))
    }

    fn geometry_of(
        &self,
        dom: &Dom,
        node: NodeId,
        entry: &NodeFragments,
        query: GeometryQuery,
    ) -> Option<Geometry> {
        let rect = |r: Rect| RectF {
            x: f64::from(r.x),
            y: f64::from(r.y),
            width: f64::from(r.width),
            height: f64::from(r.height),
        };
        let numbers = |values: [f64; 4]| {
            Some(Geometry {
                values,
                ..Geometry::default()
            })
        };
        // The first box in the order scripts see the boxes (top to
        // bottom, then left to right).
        let first_rect = || {
            entry
                .rects
                .iter()
                .copied()
                .min_by(|a, b| a.y.total_cmp(&b.y).then(a.x.total_cmp(&b.x)))
        };
        let first_box = || {
            let tree = self.layout.as_ref()?;
            let (path, abs) = entry.first.as_ref()?;
            MetricsIndex::box_at(tree, path).map(|b| (b, *abs))
        };
        // Queries about the client area and the scrolled contents: block
        // boxes only.
        let block_box = || first_box().filter(|(b, _)| b.kind != BoxFragmentKind::Inline);
        match query {
            GeometryQuery::ClientBounds => {
                let boxes = entry.transformed.as_ref().unwrap_or(&entry.rects);
                numbers(rustomium_bindings::view::bounding_box(
                    boxes.iter().map(|&r| rect(r)),
                )?)
            }
            GeometryQuery::BorderBounds => numbers(rustomium_bindings::view::bounding_box(
                entry.rects.iter().map(|&r| rect(r)),
            )?),
            GeometryQuery::ClientBox => {
                let (b, abs) = block_box()?;
                let padding = padding_box(b, abs);
                numbers([
                    f64::from(b.border.top),
                    f64::from(b.border.left),
                    f64::from(padding.width),
                    f64::from(padding.height),
                ])
            }
            GeometryQuery::ScrollSize => {
                let (b, abs) = block_box()?;
                let (w, h) = self.scroll_size(node, b, abs);
                numbers([f64::from(w), f64::from(h), 0.0, 0.0])
            }
            GeometryQuery::ScrollOffset => {
                let (b, _) = block_box()?;
                numbers([
                    f64::from(b.scroll_offset.x),
                    f64::from(b.scroll_offset.y),
                    0.0,
                    0.0,
                ])
            }
            GeometryQuery::Offset => {
                let r = rect(first_rect()?);
                let styles = self.styles.as_ref();
                Some(Geometry {
                    values: [r.x, r.y, 0.0, 0.0],
                    offset_parent: styles.and_then(|s| offset_parent(dom, s, node)),
                    fixed: self.is_viewport_fixed(node, entry),
                })
            }
            GeometryQuery::PaddingOrigin => {
                let r = rect(first_rect()?);
                let (left, top) = first_box().map_or((0.0, 0.0), |(b, _)| {
                    (f64::from(b.border.left), f64::from(b.border.top))
                });
                numbers([r.x + left, r.y + top, 0.0, 0.0])
            }
        }
    }

    /// Whether `node` is a `position: fixed` box placed in the viewport
    /// (a child of the root fragment).
    fn is_viewport_fixed(&self, node: NodeId, entry: &NodeFragments) -> bool {
        let position = self
            .styles
            .as_ref()
            .and_then(|s| s.element_styles(node))
            .map(|s| s.primary.position);
        position == Some(Position::Fixed)
            && entry
                .first
                .as_ref()
                .is_some_and(|(path, _)| path.len() == 1)
    }

    /// The scrollable overflow of `node`'s first box `b` at `abs`,
    /// measured from its padding box origin: the union of the padding box
    /// and the descendant fragments (not those an overflow box inside
    /// clips). One walk of the descendants per layout and box (scripts
    /// read `scrollHeight` and `scrollWidth` of the same boxes again and
    /// again; for a box near the root the walk is most of the tree).
    fn scroll_size(&self, node: NodeId, b: &BoxFragment, abs: Rect) -> (f32, f32) {
        if let Some(&size) = self.scroll_sizes.borrow().get(&node) {
            return size;
        }
        let padding = padding_box(b, abs);
        let (mut w, mut h) = (padding.width, padding.height);
        // The scroll origin is at the block-start / inline-start corner:
        // overflow past it is unreachable (CSS Overflow 3 §2.2).
        let (from_right, from_bottom) = scroll_origin_end(&b.style);
        // Measured unscrolled.
        let shifted = abs.translate(b.scroll_offset.x, b.scroll_offset.y);
        walk_children(b, shifted, &mut |_, r| {
            w = w.max(if from_right {
                padding.x + padding.width - r.x
            } else {
                r.x + r.width - padding.x
            });
            h = h.max(if from_bottom {
                padding.y + padding.height - r.y
            } else {
                r.y + r.height - padding.y
            });
        });
        if !from_bottom && b.kind != rustomium_layout::BoxFragmentKind::Inline {
            let end = rustomium_layout::margins_bottom(b) + b.padding.bottom;
            h = h.max(end - b.border.top);
        }
        self.scroll_sizes.borrow_mut().insert(node, (w, h));
        (w, h)
    }

    /// Forgets what was derived from the layout for geometry queries (the
    /// layout, or the position of its boxes, changed).
    fn reset_metrics(&mut self) {
        self.metrics_index = None;
        self.metrics_walked = false;
        self.svg_texts = crate::svg::TextCache::default();
        self.scroll_sizes.get_mut().clear();
    }

    /// [`Engine::metrics`] from the fragments of `node`.
    fn metrics_of(&self, dom: &Dom, node: NodeId, entry: &NodeFragments) -> Option<ElementMetrics> {
        let tree = self.layout.as_ref()?;
        let mut boxes = entry.rects.clone();
        let mut client_boxes = entry.transformed.clone();
        let first: Option<(&BoxFragment, Rect)> = entry
            .first
            .as_ref()
            .and_then(|(path, abs)| MetricsIndex::box_at(tree, path).map(|b| (b, *abs)));
        boxes.sort_by(|a, b| a.y.total_cmp(&b.y).then(a.x.total_cmp(&b.x)));
        if let Some(c) = &mut client_boxes {
            c.sort_by(|a, b| a.y.total_cmp(&b.y).then(a.x.total_cmp(&b.x)));
        }
        let rect = |r: Rect| RectF {
            x: f64::from(r.x),
            y: f64::from(r.y),
            width: f64::from(r.width),
            height: f64::from(r.height),
        };
        let styles = self.styles.as_ref();
        let mut m = ElementMetrics {
            border_boxes: boxes.iter().map(|&r| rect(r)).collect(),
            client_boxes: client_boxes.map(|c| c.iter().map(|&r| rect(r)).collect()),
            offset_parent: styles.and_then(|s| offset_parent(dom, s, node)),
            fixed: self.is_viewport_fixed(node, entry),
            inline: true,
            ..ElementMetrics::default()
        };
        if let Some((b, abs)) = first {
            let e = b.border;
            m.border_widths = [e.top, e.right, e.bottom, e.left].map(f64::from);
            m.padding_box = Some(rect(padding_box(b, abs)));
            m.inline = b.kind == BoxFragmentKind::Inline;
            let (w, h) = self.scroll_size(node, b, abs);
            m.scroll_size = (f64::from(w), f64::from(h));
            m.scroll_offset = (f64::from(b.scroll_offset.x), f64::from(b.scroll_offset.y));
        }
        Some(m)
    }

    /// `getComputedStyle()` values for `node` (or its `::before` /
    /// `::after`), serialized as CSS.
    pub(crate) fn computed_style(
        &mut self,
        dom: &Dom,
        document: NodeId,
        node: NodeId,
        pseudo: Option<&str>,
    ) -> Vec<(String, String)> {
        self.computed_style_with(dom, document, node, pseudo, true, true)
    }

    /// One value of [`Engine::computed_style_with`], from a cache of the
    /// serialized styles that lives as long as the layout inputs: scripts
    /// read a few properties of many elements, or the same element again
    /// and again, between DOM changes.
    pub(crate) fn computed_style_property(
        &mut self,
        dom: &Dom,
        document: NodeId,
        node: NodeId,
        pseudo: Option<&str>,
        name: &str,
        layout: bool,
    ) -> Option<String> {
        let pseudo_slot = match pseudo {
            Some("before") => 1,
            Some("after") => 2,
            _ => 0,
        };
        // The insets of a positioned element resolve to used values.
        let layout = layout
            || (pseudo_slot == 0
                && matches!(name, "top" | "right" | "bottom" | "left")
                && self.is_positioned(dom, document, node))
            // So do margins that layout resolves.
            || (pseudo_slot == 0
                && name
                    .strip_prefix("margin-")
                    .filter(|side| matches!(*side, "top" | "right" | "bottom" | "left"))
                    .is_some_and(|side| self.margin_needs_layout(dom, document, node, side)));
        let key = self.key(dom, document);
        // Without `layout`, a current layout still gives used sizes.
        let laid_out = layout || (self.layout.is_some() && self.key == Some(key));
        let slot = (node, pseudo_slot, laid_out);
        // The properties read most: that value alone.
        if let Some(part) = common_property(name)
            && dom.contains(node)
        {
            return self.common_computed(dom, document, node, pseudo_slot, name, part, laid_out);
        }
        let custom = name.starts_with("--");
        let cache_key = (key, dom.version());
        if self.computed_cache.key == Some(cache_key)
            && let Some((map, with_custom)) = self.computed_cache.entries.get(&slot)
            && (*with_custom || !custom)
        {
            return map.get(name).cloned();
        }
        let map: HashMap<String, String> = self
            .computed_style_with(dom, document, node, pseudo, laid_out, custom)
            .into_iter()
            .collect();
        let value = map.get(name).cloned();
        if self.computed_cache.key != Some(cache_key) {
            self.computed_cache.key = Some(cache_key);
            self.computed_cache.entries.clear();
        }
        self.computed_cache.entries.insert(slot, (map, custom));
        value
    }

    /// The value of `name`, one of [`common_property`]'s: what
    /// [`Engine::computed_style_with`] gives for it.
    #[allow(clippy::too_many_arguments)]
    fn common_computed(
        &mut self,
        dom: &Dom,
        document: NodeId,
        node: NodeId,
        pseudo: u8,
        name: &str,
        part: UsedPart,
        layout: bool,
    ) -> Option<String> {
        // Nodes of frame documents are styled by the frame's engine.
        let doc = dom.node_document(node);
        if doc != document
            && let Some((engine, _)) = self.frame_engine(dom, document, doc)
        {
            return engine.common_computed(dom, doc, node, pseudo, name, part, layout);
        }
        let laid_out = self.style_for_values(dom, document, node, layout);
        let pick = |s: &rustomium_style::computed::ElementStyles| match pseudo {
            1 => s.before.clone(),
            2 => s.after.clone(),
            _ => Some(s.primary.clone()),
        };
        let styles = self
            .styles_for_values(dom, document, laid_out)?
            .element_styles(node);
        let rendered = styles.is_some();
        let cv = match styles {
            Some(s) => pick(s),
            None => self
                .hidden_styles(dom, document, node)
                .and_then(|s| s.element_styles(node).and_then(pick)),
        }?;
        let used = if pseudo == 0 && laid_out && rendered && part != UsedPart::None {
            self.used_values(dom, document, node, &cv, Some(part))
        } else {
            UsedValues::default()
        };
        rustomium_style::values::with_unzoom(cv.effective_zoom, || common_value(&cv, name, &used))
    }

    /// Brings the styles for values of `node` up to date, with the layout
    /// if `layout` or if they depend on one; returns whether it is.
    fn style_for_values(
        &mut self,
        dom: &Dom,
        document: NodeId,
        node: NodeId,
        layout: bool,
    ) -> bool {
        let mut laid_out =
            layout || (self.layout.is_some() && self.key == Some(self.key(dom, document)));
        // Inside a size container, computed values depend on its size
        // (container query units, `@container` rules): measured by a
        // layout, or else resolved against the viewport.
        if !laid_out
            && let Some(styles) = self.ensure_styles(dom, document)
            && in_size_container(dom, styles, node)
        {
            laid_out = true;
        }
        if laid_out {
            self.ensure_layout(dom, document);
        }
        laid_out
    }

    /// The styles [`Engine::style_for_values`] brought up to date.
    fn styles_for_values(
        &mut self,
        dom: &Dom,
        document: NodeId,
        laid_out: bool,
    ) -> Option<&ComputedStyles> {
        if laid_out {
            self.styles.as_ref()
        } else {
            self.ensure_styles(dom, document)
        }
    }

    /// [`Engine::computed_style`]; without `layout` (the caller reads no
    /// layout-dependent value: `width`, `height`), a stale layout is not
    /// redone, only the styles, and `width` / `height` are the computed
    /// values unless the layout is current anyway. Custom properties are
    /// included with `custom`.
    pub(crate) fn computed_style_with(
        &mut self,
        dom: &Dom,
        document: NodeId,
        node: NodeId,
        pseudo: Option<&str>,
        layout: bool,
        custom: bool,
    ) -> Vec<(String, String)> {
        self.style_values(dom, document, node, pseudo, layout, custom, true)
    }

    /// The computed values of `node`, custom properties too: not the used
    /// ones that `getComputedStyle()` gives for some (`computedStyleMap()`).
    pub(crate) fn computed_values(
        &mut self,
        dom: &Dom,
        document: NodeId,
        node: NodeId,
    ) -> Vec<(String, String)> {
        self.style_values(dom, document, node, None, false, true, false)
    }

    /// [`Engine::computed_style_with`], with the values that layout used
    /// only if `resolved`.
    #[allow(clippy::too_many_arguments)]
    fn style_values(
        &mut self,
        dom: &Dom,
        document: NodeId,
        node: NodeId,
        pseudo: Option<&str>,
        layout: bool,
        custom: bool,
        resolved: bool,
    ) -> Vec<(String, String)> {
        // Nodes of frame documents are styled by the frame's engine.
        if dom.contains(node) {
            let doc = dom.node_document(node);
            if doc != document
                && let Some((engine, _)) = self.frame_engine(dom, document, doc)
            {
                return engine.style_values(dom, doc, node, pseudo, layout, custom, resolved);
            }
        }
        let laid_out = self.style_for_values(dom, document, node, layout);
        let styles = self.styles_for_values(dom, document, laid_out);
        let Some(all) = styles else {
            return Vec::new();
        };
        let pick = |styles: &rustomium_style::computed::ElementStyles| match pseudo {
            Some("before") => styles.before.clone(),
            Some("after") => styles.after.clone(),
            _ => Some(styles.primary.clone()),
        };
        let custom_of = |s: &ComputedStyles| {
            if pseudo.is_none() && custom {
                s.custom_properties(node)
            } else {
                Vec::new()
            }
        };
        let rendered = all.element_styles(node).is_some();
        let (cv, custom) = match all.element_styles(node) {
            Some(styles) => (pick(styles), custom_of(all)),
            // Unrendered (inside a `display: none` subtree): styled on the
            // side.
            None => match self.hidden_styles(dom, document, node) {
                Some(s) => (s.element_styles(node).and_then(pick), custom_of(s)),
                None => (None, Vec::new()),
            },
        };
        let Some(cv) = cv else {
            return Vec::new();
        };
        let laid_out = laid_out && resolved;
        let used = if pseudo.is_none() && laid_out && rendered {
            self.used_values(dom, document, node, &cv, None)
        } else {
            UsedValues::default()
        };
        let zoom = cv.effective_zoom;
        rustomium_style::values::with_unzoom(zoom, || {
            self.serialize_resolved(
                dom, document, node, pseudo, laid_out, rendered, &cv, custom, &used,
            )
        })
    }

    /// The used values of the rendered element `node` (styled `cv`) that
    /// `part` names, or all of them.
    fn used_values(
        &mut self,
        dom: &Dom,
        document: NodeId,
        node: NodeId,
        cv: &ComputedValues,
        part: Option<UsedPart>,
    ) -> UsedValues {
        let wants = |p: UsedPart| part.is_none_or(|x| x == p);
        let mut used = UsedValues::default();
        // Used sizes (content box), from its first block-level box.
        if wants(UsedPart::Size) {
            used.size = self
                .with_fragments(dom, document, node, |engine, entry| {
                    let (path, abs) = entry.first_block()?;
                    let b = MetricsIndex::box_at(engine.layout.as_ref()?, path)?;
                    let e = b.border;
                    let p = b.padding;
                    Some((
                        (abs.width - e.left - e.right - p.left - p.right).max(0.0),
                        (abs.height - e.top - e.bottom - p.top - p.bottom).max(0.0),
                    ))
                })
                .flatten();
        }
        // Resolved insets of a positioned element (CSSOM §9).
        if wants(UsedPart::Insets) && cv.position != Position::Static {
            let root = dom.document_element(document);
            used.insets = self
                .with_fragments(dom, document, node, |engine, entry| {
                    resolved_insets(engine.layout.as_ref()?, entry, cv, root)
                })
                .flatten();
        }
        // Used margins (CSSOM §9).
        if wants(UsedPart::Margins) {
            used.margins = self
                .with_fragments(dom, document, node, |engine, entry| {
                    let (path, _) = entry.first.as_ref()?;
                    let b = MetricsIndex::box_at(engine.layout.as_ref()?, path)?;
                    used_margins(b, cv)
                })
                .flatten();
        }
        used
    }

    #[allow(clippy::too_many_arguments)]
    fn serialize_resolved(
        &mut self,
        dom: &Dom,
        document: NodeId,
        node: NodeId,
        pseudo: Option<&str>,
        laid_out: bool,
        rendered: bool,
        cv: &ComputedValues,
        custom: Vec<(String, String)>,
        used: &UsedValues,
    ) -> Vec<(String, String)> {
        let mut out = serialize_computed(cv, used);
        // Resolved track lists of a grid container (CSS Grid 2 §7.2.6).
        let is_grid = matches!(
            cv.display,
            Display::Normal {
                inside: DisplayInside::Grid,
                ..
            }
        );
        if pseudo.is_none()
            && laid_out
            && rendered
            && is_grid
            && let Some(tracks) = self
                .with_fragments(dom, document, node, |engine, entry| {
                    let tree = engine.layout.as_ref()?;
                    [entry.first.as_ref(), entry.first_block()]
                        .into_iter()
                        .flatten()
                        .find_map(|(path, _)| MetricsIndex::box_at(tree, path)?.grid_tracks.clone())
                })
                .flatten()
        {
            for (k, v) in &mut out {
                match k.as_str() {
                    "grid-template-rows" => *v = resolved_tracks(&tracks.rows),
                    "grid-template-columns" => *v = resolved_tracks(&tracks.columns),
                    _ => {}
                }
            }
        }
        out.extend(custom);
        out
    }

    /// Whether `node` (of `document` or one of its frame documents) is
    /// positioned: its resolved insets depend on the layout.
    fn is_positioned(&mut self, dom: &Dom, document: NodeId, node: NodeId) -> bool {
        self.primary_style_matches(dom, document, node, &|cv| cv.position != Position::Static)
    }

    /// Whether the used value of `margin-<side>` of `node` may differ from
    /// its computed value (`auto` or a percentage; see [`used_margins`]).
    fn margin_needs_layout(
        &mut self,
        dom: &Dom,
        document: NodeId,
        node: NodeId,
        side: &str,
    ) -> bool {
        self.primary_style_matches(dom, document, node, &|cv| {
            let m = match side {
                "top" => cv.margin.top,
                "right" => cv.margin.right,
                "bottom" => cv.margin.bottom,
                _ => cv.margin.left,
            };
            match m {
                LengthPercentageAuto::Auto => true,
                LengthPercentageAuto::LengthPercentage(l) => l.has_percentage(),
            }
        })
    }

    /// Whether `node` (of `document` or one of its frame documents) is
    /// rendered with computed values for which `test` holds.
    fn primary_style_matches(
        &mut self,
        dom: &Dom,
        document: NodeId,
        node: NodeId,
        test: &dyn Fn(&ComputedValues) -> bool,
    ) -> bool {
        if !dom.contains(node) {
            return false;
        }
        let doc = dom.node_document(node);
        if doc != document {
            return self
                .frame_engine(dom, document, doc)
                .is_some_and(|(engine, _)| engine.primary_style_matches(dom, doc, node, test));
        }
        self.ensure_styles(dom, document)
            .and_then(|s| s.element_styles(node))
            .is_some_and(|s| test(&s.primary))
    }
}

/// `doc` and the frame documents nested in it at any depth (of `frames`,
/// the page's (frame element, document) pairs).
fn nested_frame_documents(dom: &Dom, doc: NodeId, frames: &[(NodeId, NodeId)]) -> Vec<NodeId> {
    let mut out = vec![doc];
    for &(_, d) in frames {
        // Up the chain of frame elements (bounded: a cycle cannot loop).
        let mut cur = d;
        for _ in 0..=frames.len() {
            if cur == doc {
                if !out.contains(&d) {
                    out.push(d);
                }
                break;
            }
            let Some(&(frame, _)) = frames.iter().find(|&&(_, fd)| fd == cur) else {
                break;
            };
            if !dom.contains(frame) {
                break;
            }
            cur = dom.node_document(frame);
        }
    }
    out
}

/// Copies the `<link>` stylesheets and the imports of the `<style>`
/// elements of `docs`, in shadow trees too, from `from` (the parent
/// engine's stylist) to `to` (a frame engine's).
fn copy_loaded_sheets(from: &Stylist, to: &mut Stylist, dom: &Dom, docs: &[NodeId]) {
    to.copy_loaded_sheets(from, |owner| {
        dom.contains(owner) && docs.contains(&dom.node_document(owner))
    });
}

/// Whether an ancestor of `node` is a size container (its styles depend
/// on the container's laid-out size).
fn in_size_container(dom: &Dom, styles: &ComputedStyles, node: NodeId) -> bool {
    if !dom.contains(node) {
        return false;
    }
    let mut n = dom.parent_element(node);
    while let Some(a) = n {
        if styles
            .element_styles(a)
            .is_some_and(|s| s.primary.container.ty.is_container())
        {
            return true;
        }
        n = dom.parent_element(a);
    }
    false
}

fn empty_tree(viewport: Viewport) -> FragmentTree {
    let mut dom = Dom::new();
    let document = dom.create_document();
    let mut fonts = FontContext::bundled_only();
    let styles = ComputedStyles::default();
    rustomium_layout::layout(
        &dom,
        document,
        &styles,
        &mut fonts,
        Size::new(viewport.width, viewport.height),
    )
}

/// The fragments of each node in a layout, for element geometry queries
/// (`getBoundingClientRect()`, `offsetWidth`...): one walk of the
/// fragment tree per layout instead of one per query. Scripts that
/// measure many elements between DOM changes made every query a walk of
/// the whole tree (quadratic; Speedometer's NewsSite steps spent minutes
/// in it). Scripts that measure a little in every frame, after a change,
/// have it built every time: it is two flat tables, and what a query
/// asks about is put together from them.
#[derive(Debug, Default)]
struct MetricsIndex {
    /// Every fragment, in the order of [`MetricsIndex::visit_where`].
    records: Vec<Record>,
    /// The first and the last record of each node, linked by
    /// [`Record::next`].
    nodes: NodeMap<(u32, u32)>,
}

/// A fragment in [`MetricsIndex::records`].
#[derive(Debug)]
struct Record {
    /// The record of the fragment it is a child of ([`NO_RECORD`]: the
    /// root), and which child it is.
    parent: u32,
    child: u32,
    /// The next record of the same node, or [`NO_RECORD`].
    next: u32,
    /// Its node, unless it belongs to a pseudo-element.
    node: Option<NodeId>,
    /// For a box: whether it is an inline one.
    inline_box: Option<bool>,
    abs: Rect,
    mapped: Rect,
}

const NO_RECORD: u32 = u32::MAX;

#[derive(Debug, Default)]
struct NodeFragments {
    /// Absolute border boxes of the node's box and text fragments
    /// (pseudo-elements excluded), in tree order.
    rects: Vec<Rect>,
    /// The first box fragment: its child-index path from the root and
    /// its absolute rectangle.
    first: Option<(Vec<u32>, Rect)>,
    /// The first block-level (not inline) box fragment, when `first` is
    /// an inline box (`None` too when that is `first`; see
    /// [`NodeFragments::first_block`]).
    block: Option<(Vec<u32>, Rect)>,
    /// Whether `first` is an inline box.
    first_inline: bool,
    /// `rects` with the transforms of the boxes and their ancestors
    /// applied (bounding boxes; `None` when nothing is transformed).
    transformed: Option<Vec<Rect>>,
}

impl NodeFragments {
    /// The node's first block-level box fragment (path and rectangle).
    fn first_block(&self) -> Option<&(Vec<u32>, Rect)> {
        if self.first_inline {
            self.block.as_ref()
        } else {
            self.first.as_ref()
        }
    }

    /// Records the fragment at `path` (`inline`: whether it is an inline
    /// box, `None` for text) after `push`.
    fn note_box(&mut self, inline: Option<bool>, path: impl FnOnce() -> Vec<u32>, abs: Rect) {
        let Some(inline) = inline else { return };
        if self.first.is_none() {
            self.first = Some((path(), abs));
            self.first_inline = inline;
        } else if self.first_inline && !inline && self.block.is_none() {
            self.block = Some((path(), abs));
        }
    }

    fn push(&mut self, abs: Rect, mapped: Rect) {
        if mapped != abs && self.transformed.is_none() {
            self.transformed = Some(self.rects.clone());
        }
        self.rects.push(abs);
        if let Some(t) = &mut self.transformed {
            t.push(mapped);
        }
    }
}

impl MetricsIndex {
    fn build(tree: &FragmentTree) -> MetricsIndex {
        let mut records: Vec<Record> = Vec::new();
        let mut of_nodes = 0;
        type Acc = Option<[f32; 6]>;
        let mut stack: Vec<(&Fragment, Point, u32, u32, Acc)> = Vec::new();
        let children = tree.root.children.iter().enumerate().rev();
        stack.extend(children.map(|(i, c)| (c, Point::ZERO, NO_RECORD, i as u32, None)));
        while let Some((frag, origin, parent, child, acc)) = stack.pop() {
            let abs = frag.rect().translate(origin.x, origin.y);
            let (node, inline_box, acc) = match frag {
                Fragment::Box(b) => (
                    b.node.filter(|_| b.pseudo.is_none()),
                    Some(b.kind == BoxFragmentKind::Inline),
                    rustomium_layout::accumulate_transform(acc, b, abs.origin()),
                ),
                Fragment::Text(t) => (t.node.filter(|_| t.pseudo.is_none()), None, acc),
                Fragment::Line(_) => (None, None, acc),
            };
            let at = records.len() as u32;
            of_nodes += usize::from(node.is_some());
            records.push(Record {
                parent,
                child,
                next: NO_RECORD,
                node,
                inline_box,
                abs,
                mapped: acc.map_or(abs, |m| rustomium_layout::map_rect(&m, abs)),
            });
            let children = frag.children().iter().enumerate().rev();
            stack.extend(children.map(|(i, c)| (c, abs.origin(), at, i as u32, acc)));
        }
        let mut nodes: NodeMap<(u32, u32)> =
            NodeMap::with_capacity_and_hasher(of_nodes, Default::default());
        for i in 0..records.len() {
            let Some(n) = records[i].node else { continue };
            match nodes.entry(n) {
                std::collections::hash_map::Entry::Vacant(e) => {
                    e.insert((i as u32, i as u32));
                }
                std::collections::hash_map::Entry::Occupied(mut e) => {
                    let last = std::mem::replace(&mut e.get_mut().1, i as u32);
                    records[last as usize].next = i as u32;
                }
            }
        }
        MetricsIndex { records, nodes }
    }

    /// The fragments of `node`.
    fn fragments(&self, node: NodeId) -> Option<NodeFragments> {
        let mut out = NodeFragments::default();
        let mut at = self.nodes.get(&node)?.0;
        while let Some(r) = self.records.get(at as usize) {
            out.push(r.abs, r.mapped);
            out.note_box(r.inline_box, || self.path(at), r.abs);
            at = r.next;
        }
        Some(out)
    }

    /// The child-index path of record `at` from the root.
    fn path(&self, mut at: u32) -> Vec<u32> {
        let mut path = Vec::new();
        while let Some(r) = self.records.get(at as usize) {
            path.push(r.child);
            at = r.parent;
        }
        path.reverse();
        path
    }

    /// The fragments of `node` alone (one walk, no index). The walk only
    /// enters the fragments of `node`'s ancestors (in the DOM or the flat
    /// tree) and anonymous ones: a box's fragments are nested in those of
    /// the boxes it is laid out in, which are generated by its ancestors
    /// (its containing blocks, the root for fixed and top-layer boxes).
    fn find(tree: &FragmentTree, dom: &Dom, node: NodeId) -> Option<NodeFragments> {
        let mut ancestors = NodeSet::default();
        let mut todo = vec![node];
        while let Some(n) = todo.pop() {
            for p in [dom.parent(n), dom.flat_tree_parent(n)]
                .into_iter()
                .flatten()
            {
                if ancestors.insert(p) {
                    todo.push(p);
                }
            }
        }
        let inline = |b: Option<&BoxFragment>| b.map(|b| b.kind == BoxFragmentKind::Inline);
        let mut out = NodeFragments::default();
        Self::visit_where(
            tree,
            |n| n == node || ancestors.contains(&n),
            |n, b, path, abs, mapped| {
                if n == node {
                    out.push(abs, mapped);
                    out.note_box(inline(b), || path.to_vec(), abs);
                }
            },
        );
        #[cfg(debug_assertions)]
        {
            let all = Self::build(tree).fragments(node).unwrap_or_default();
            debug_assert_eq!(
                (&all.rects, &all.transformed, &all.first, &all.block),
                (&out.rects, &out.transformed, &out.first, &out.block),
                "fragments of {node:?} outside its ancestors'"
            );
        }
        (!out.rects.is_empty()).then_some(out)
    }

    /// Calls `f(node, box, path, absolute rect, transformed rect)` for
    /// the box and text fragments of nodes (pseudo-elements excluded), in
    /// the order of `walk` (pre-order, children in order); `path` is the
    /// child-index path from the root. The fragments of a node (box
    /// fragments with a node, pseudo-elements included) are entered only
    /// where `enter(node)`, anonymous fragments always.
    fn visit_where<'t>(
        tree: &'t FragmentTree,
        enter: impl Fn(NodeId) -> bool,
        mut f: impl FnMut(NodeId, Option<&'t BoxFragment>, &[u32], Rect, Rect),
    ) {
        type Acc = Option<[f32; 6]>;
        let mut path: Vec<u32> = Vec::new();
        let mut stack: Vec<(&Fragment, Point, usize, u32, Acc)> = tree
            .root
            .children
            .iter()
            .enumerate()
            .rev()
            .map(|(i, c)| (c, Point::ZERO, 0, i as u32, None))
            .collect();
        while let Some((frag, origin, depth, i, acc)) = stack.pop() {
            path.truncate(depth);
            path.push(i);
            let abs = frag.rect().translate(origin.x, origin.y);
            let acc = match frag {
                Fragment::Box(b) => rustomium_layout::accumulate_transform(acc, b, abs.origin()),
                _ => acc,
            };
            let mapped = acc.map_or(abs, |m| rustomium_layout::map_rect(&m, abs));
            match frag {
                Fragment::Box(b) if b.pseudo.is_none() => {
                    if let Some(n) = b.node {
                        f(n, Some(b), &path, abs, mapped);
                    }
                }
                Fragment::Text(t) if t.pseudo.is_none() => {
                    if let Some(n) = t.node {
                        f(n, None, &path, abs, mapped);
                    }
                }
                _ => {}
            }
            if let Fragment::Box(b) = frag
                && let Some(n) = b.node
                && !enter(n)
            {
                continue;
            }
            for (ci, c) in frag.children().iter().enumerate().rev() {
                stack.push((c, abs.origin(), depth + 1, ci as u32, acc));
            }
        }
    }

    /// The transform of the box at `path` and its ancestors (document
    /// coordinates to transformed ones).
    fn transform_at(tree: &FragmentTree, path: &[u32]) -> Option<[f32; 6]> {
        let mut children = &tree.root.children[..];
        let mut origin = Point::ZERO;
        let mut acc = None;
        for &i in path {
            let f = children.get(i as usize)?;
            let abs = f.rect().translate(origin.x, origin.y);
            if let Fragment::Box(b) = f {
                acc = rustomium_layout::accumulate_transform(acc, b, abs.origin());
            }
            origin = abs.origin();
            children = f.children();
        }
        acc
    }

    fn box_at<'a>(tree: &'a FragmentTree, path: &[u32]) -> Option<&'a BoxFragment> {
        let (&head, rest) = path.split_first()?;
        let mut f = tree.root.children.get(head as usize)?;
        for &i in rest {
            f = f.children().get(i as usize)?;
        }
        match f {
            Fragment::Box(b) => Some(b),
            _ => None,
        }
    }
}

/// The padding box of `b`, whose border box is at `abs`.
fn padding_box(b: &BoxFragment, abs: Rect) -> Rect {
    let e = b.border;
    Rect::new(
        abs.x + e.left,
        abs.y + e.top,
        (abs.width - e.left - e.right).max(0.0),
        (abs.height - e.top - e.bottom).max(0.0),
    )
}

fn walk_children(b: &BoxFragment, abs: Rect, f: &mut impl FnMut(&Fragment, Rect)) {
    let mut stack: Vec<(&Fragment, Point)> = b.children.iter().map(|c| (c, abs.origin())).collect();
    while let Some((frag, origin)) = stack.pop() {
        let r = frag.rect().translate(origin.x, origin.y);
        f(frag, r);
        // Content clipped by an overflow box does not extend the area.
        if let Fragment::Box(inner) = frag
            && inner.clips_overflow()
        {
            continue;
        }
        for c in frag.children() {
            stack.push((c, r.origin()));
        }
    }
}

/// The scroll tree of `tree` for the browser's compositor: a node per
/// user-scrollable scroll container (its id is the element's), with the
/// reasons found in layout to leave it to the main thread, and the
/// elements.
pub(crate) fn scroll_tree(tree: &FragmentTree) -> (Vec<rustomium_gfx::ScrollNode>, Vec<NodeId>) {
    use rustomium_gfx::{
        Color, MainThreadReasons, Overscroll, ScrollNode, ScrollbarStyle, ScrollbarWidth, Size,
        Vec2,
    };
    use rustomium_style::computed::{OverscrollBehavior, Rgba};
    use rustomium_style::ui::ScrollbarWidth as CssWidth;
    let color = |c: Rgba| {
        let ch = |v: f32| (v.clamp(0.0, 1.0) * 255.0).round() as u8;
        Color::rgba(ch(c.r), ch(c.g), ch(c.b), ch(c.a))
    };
    let overscroll = |o: OverscrollBehavior| match o {
        OverscrollBehavior::Auto => Overscroll::Auto,
        OverscrollBehavior::Contain | OverscrollBehavior::None => Overscroll::Contain,
    };
    rustomium_layout::user_scroll_containers(tree)
        .into_iter()
        .take(crate::protocol::MAX_SCROLLERS)
        .map(|c| {
            let mut reasons = MainThreadReasons::NONE;
            if c.has_sticky {
                reasons = reasons.union(MainThreadReasons::STICKY_DESCENDANTS);
            }
            if c.local_background {
                reasons = reasons.union(MainThreadReasons::LOCAL_BACKGROUND);
            }
            let node = ScrollNode {
                id: c.node.to_bits(),
                parent: c.parent.map(NodeId::to_bits),
                max: Vec2::new(c.max.0, c.max.1),
                offset: Vec2::new(c.offset.0, c.offset.1),
                port: Size::new(c.scrollport.width, c.scrollport.height),
                user: c.user,
                overscroll: (overscroll(c.overscroll.0), overscroll(c.overscroll.1)),
                main_thread: reasons,
                scrollbar: ScrollbarStyle {
                    width: match c.scrollbar_width {
                        CssWidth::Auto => ScrollbarWidth::Auto,
                        CssWidth::Thin => ScrollbarWidth::Thin,
                        CssWidth::None => ScrollbarWidth::None,
                    },
                    colors: c.scrollbar_color.map(|(a, b)| (color(a), color(b))),
                },
            };
            (node, c.node)
        })
        .unzip()
}

impl Engine {
    /// The innermost scroll container the user can scroll (`overflow:
    /// auto` / `scroll`) that contains `node` or is it, in the last
    /// layout.
    pub(crate) fn user_scroller_of(&self, dom: &Dom, node: NodeId) -> Option<NodeId> {
        let tree = self.layout.as_ref()?;
        let scrollers: std::collections::HashSet<NodeId> =
            rustomium_layout::user_scroll_containers(tree)
                .into_iter()
                .map(|c| c.node)
                .collect();
        if scrollers.is_empty() {
            return None;
        }
        let mut cur = Some(node);
        let mut steps = 0;
        while let Some(n) = cur {
            if scrollers.contains(&n) {
                return Some(n);
            }
            steps += 1;
            if steps > 4096 {
                break;
            }
            cur = dom.parent(n).or_else(|| dom.shadow_host(n));
        }
        None
    }
}

/// The scrollports of the scroll containers the user can scroll
/// vertically (overflowing `overflow: auto` / `scroll` boxes): the browser
/// leaves the page alone under them and the renderer scrolls them (or the
/// page, when they cannot move further). Horizontal-only scrollers
/// (carousels) do not stop the page from scrolling.
pub(crate) fn scroll_regions(tree: &FragmentTree) -> impl Iterator<Item = Rect> {
    rustomium_layout::wheel_scroll_containers(tree)
        .into_iter()
        .map(|c| c.scrollport)
}

/// The `offsetParent` of `node` (CSSOM View §6.1), given that it is
/// rendered.
fn offset_parent(dom: &Dom, styles: &ComputedStyles, node: NodeId) -> Option<NodeId> {
    let position = |n: NodeId| styles.element_styles(n).map(|s| s.primary.position);
    if position(node) == Some(Position::Fixed) {
        return None;
    }
    let is_static = position(node).is_none_or(|p| p == Position::Static);
    for a in dom.ancestors(node) {
        if dom.element(a).is_none() {
            continue;
        }
        if position(a).is_some_and(|p| p != Position::Static) {
            return Some(a);
        }
        if is_static
            && ["td", "th", "table"]
                .iter()
                .any(|t| dom.is_html_element(a, t))
        {
            return Some(a);
        }
        if dom.is_html_element(a, "body") {
            return Some(a);
        }
    }
    None
}

pub(crate) fn num(v: f32) -> String {
    if !v.is_finite() {
        return "0".into();
    }
    let r = (v * 1000.0).round() / 1000.0;
    if r.fract() == 0.0 {
        format!("{r:.0}")
    } else {
        let s = format!("{r:.3}");
        s.trim_end_matches('0').trim_end_matches('.').to_owned()
    }
}

pub(crate) fn px(v: f32) -> String {
    format!("{}px", num(rustomium_style::values::unzoom(v)))
}

pub(crate) fn length_percentage(l: LengthPercentage) -> String {
    if l.fraction == 0.0 {
        px(l.px)
    } else if l.px == 0.0 {
        format!("{}%", num(l.fraction * 100.0))
    } else {
        format!("calc({}% + {})", num(l.fraction * 100.0), px(l.px))
    }
}

fn length_percentage_auto(l: LengthPercentageAuto) -> String {
    match l {
        LengthPercentageAuto::Auto => "auto".into(),
        LengthPercentageAuto::LengthPercentage(l) => length_percentage(l),
    }
}

pub(crate) fn size(s: CssSize) -> String {
    match s {
        CssSize::Auto => "auto".into(),
        CssSize::LengthPercentage(l) => length_percentage(l),
        CssSize::MinContent => "min-content".into(),
        CssSize::MaxContent => "max-content".into(),
        CssSize::FitContent => "fit-content".into(),
    }
}

fn max_size(s: MaxSize) -> String {
    match s {
        MaxSize::None => "none".into(),
        MaxSize::LengthPercentage(l) => length_percentage(l),
        MaxSize::MinContent => "min-content".into(),
        MaxSize::MaxContent => "max-content".into(),
        MaxSize::FitContent => "fit-content".into(),
    }
}

/// A computed `filter` list.
fn filter_list(list: Option<&[rustomium_style::svg::FilterFunction]>, current: Rgba) -> String {
    use rustomium_style::svg::{FilterFunction as F, SvgColor};
    let Some(list) = list else {
        return "none".into();
    };
    let parts: Vec<String> = list
        .iter()
        .map(|f| match f {
            F::Url(u) => format!("url(\"{u}\")"),
            F::Blur(v) => format!("blur({})", px(*v)),
            F::Brightness(v) => format!("brightness({})", num(*v)),
            F::Contrast(v) => format!("contrast({})", num(*v)),
            F::Grayscale(v) => format!("grayscale({})", num(*v)),
            F::HueRotate(v) => format!("hue-rotate({}deg)", num(*v)),
            F::Invert(v) => format!("invert({})", num(*v)),
            F::Opacity(v) => format!("opacity({})", num(*v)),
            F::Saturate(v) => format!("saturate({})", num(*v)),
            F::Sepia(v) => format!("sepia({})", num(*v)),
            F::DropShadow {
                color: c,
                dx,
                dy,
                blur,
            } => {
                let c = match c {
                    SvgColor::Color(c) => *c,
                    SvgColor::CurrentColor => current,
                };
                format!(
                    "drop-shadow({} {} {} {})",
                    color(c),
                    px(*dx),
                    px(*dy),
                    px(*blur)
                )
            }
        })
        .collect();
    parts.join(" ")
}

pub(crate) fn color(c: Rgba) -> String {
    let ch = |v: f32| (v.clamp(0.0, 1.0) * 255.0).round() as u8;
    if c.a >= 1.0 {
        format!("rgb({}, {}, {})", ch(c.r), ch(c.g), ch(c.b))
    } else {
        format!(
            "rgba({}, {}, {}, {})",
            ch(c.r),
            ch(c.g),
            ch(c.b),
            num(c.a.max(0.0))
        )
    }
}

/// `SansSerif` → `sans-serif` (enum variant names to CSS keywords).
pub(crate) fn keyword(v: &impl std::fmt::Debug) -> String {
    let name = format!("{v:?}");
    let name = name.split(['(', ' ', '{']).next().unwrap_or("");
    let mut out = String::new();
    for (i, c) in name.chars().enumerate() {
        if c.is_ascii_uppercase() {
            if i > 0 {
                out.push('-');
            }
            out.push(c.to_ascii_lowercase());
        } else {
            out.push(c);
        }
    }
    out
}

fn display(d: Display) -> String {
    match d {
        Display::None => "none".into(),
        Display::Contents => "contents".into(),
        Display::Internal(i) => keyword(&i),
        Display::Normal {
            outside,
            inside,
            list_item,
        } => {
            if list_item {
                return "list-item".into();
            }
            let inline = outside == DisplayOutside::Inline;
            match inside {
                DisplayInside::Flow => if inline { "inline" } else { "block" }.into(),
                DisplayInside::FlowRoot => if inline { "inline-block" } else { "flow-root" }.into(),
                DisplayInside::WebkitBox => if inline {
                    "-webkit-inline-box"
                } else {
                    "-webkit-box"
                }
                .into(),
                other => {
                    let k = keyword(&other);
                    if inline { format!("inline-{k}") } else { k }
                }
            }
        }
    }
}

fn font_family(families: &[FontFamily]) -> String {
    families
        .iter()
        .map(|f| match f {
            FontFamily::Named(n) if n.contains(' ') => format!("\"{n}\""),
            FontFamily::Named(n) => n.to_string(),
            FontFamily::Generic(g) => keyword(g),
        })
        .collect::<Vec<_>>()
        .join(", ")
}

/// The resolved values of `top`, `right`, `bottom` and `left` (CSSOM §9,
/// <https://drafts.csswg.org/cssom/#resolved-values>) of a positioned
/// element with computed values `cv` whose fragments are `entry`: used
/// values in pixels, `None` for a side whose computed value is kept
/// (`auto` of a sticky box). `root`: the root element (whose `overflow`
/// applies to the viewport).
///
/// - relative: percentages of the containing block, an `auto` side the
///   opposite of the other (both `auto`: zero);
/// - sticky: percentages of the nearest scroll container's content box
///   (or the containing block's), `auto` kept;
/// - absolute / fixed: a side whose opposite is `auto` too, or that is
///   `auto` itself, measured from the laid-out box to the containing
///   block's padding box; both sides set: the computed values with
///   percentages resolved (an over-constrained side keeps its computed
///   value).
fn resolved_insets(
    tree: &FragmentTree,
    entry: &NodeFragments,
    cv: &ComputedValues,
    root: Option<NodeId>,
) -> Option<[Option<f32>; 4]> {
    let (path, _) = entry.first.as_ref()?;
    // The box fragments enclosing the node's first fragment, innermost
    // first (the viewport last).
    let mut ancestors: Vec<&BoxFragment> = vec![&tree.root];
    let mut list: &[Fragment] = &tree.root.children;
    let (&last, init) = path.split_last()?;
    for &i in init {
        let f = list.get(i as usize)?;
        if let Fragment::Box(b) = f {
            ancestors.push(b);
        }
        list = f.children();
    }
    let Fragment::Box(own) = list.get(last as usize)? else {
        return None;
    };
    ancestors.reverse();
    let i = cv.inset;
    let lp = |v: LengthPercentageAuto| match v {
        LengthPercentageAuto::Auto => None,
        LengthPercentageAuto::LengthPercentage(l) => Some(l),
    };
    let (top, right, bottom, left) = (lp(i.top), lp(i.right), lp(i.bottom), lp(i.left));
    // The content box size of the nearest block container element.
    let containing_block = || {
        ancestors
            .iter()
            .find(|b| {
                b.kind == BoxFragmentKind::Viewport
                    || (b.node.is_some() && b.kind != BoxFragmentKind::Inline)
            })
            .map(|b| match b.kind {
                BoxFragmentKind::Viewport => b.rect,
                _ => b.content_rect(),
            })
    };
    use rustomium_style::computed::Overflow;
    match cv.position {
        Position::Static => None,
        Position::Relative => {
            let cb = containing_block()?;
            let pair =
                |start: Option<LengthPercentage>, end: Option<LengthPercentage>, basis| match (
                    start.map(|l| l.resolve(basis)),
                    end.map(|l| l.resolve(basis)),
                ) {
                    (None, None) => (0.0, 0.0),
                    (Some(s), None) => (s, -s),
                    (None, Some(e)) => (-e, e),
                    (Some(s), Some(e)) => (s, e),
                };
            let (t, b) = pair(top, bottom, cb.height);
            let (l, r) = pair(left, right, cb.width);
            Some([Some(t), Some(r), Some(b), Some(l)])
        }
        Position::Sticky => {
            let scroller = ancestors.iter().find(|b| {
                b.kind == BoxFragmentKind::Block
                    && b.node.is_some()
                    && b.node != root
                    && [b.style.overflow_x, b.style.overflow_y]
                        .iter()
                        .any(|o| !matches!(o, Overflow::Visible | Overflow::Clip))
            });
            let basis = match scroller {
                Some(b) => b.content_rect(),
                None => containing_block()?,
            };
            Some([
                top.map(|l| l.resolve(basis.height)),
                right.map(|l| l.resolve(basis.width)),
                bottom.map(|l| l.resolve(basis.height)),
                left.map(|l| l.resolve(basis.width)),
            ])
        }
        Position::Absolute | Position::Fixed => {
            // The fragment is a child of its containing block's.
            let parent = ancestors.first()?;
            let cb = parent
                .padding_rect()
                .translate(-parent.rect.x, -parent.rect.y);
            let cb = if let Some(area) = &own.containing_block {
                **area
            } else if parent.kind == BoxFragmentKind::Viewport {
                Rect::new(0.0, 0.0, parent.rect.width, parent.rect.height)
            } else {
                cb
            };
            // Unscrolled position of the margin box, relative to the
            // containing block's border box.
            let m = own
                .margin_rect()
                .translate(parent.scroll_offset.x, parent.scroll_offset.y);
            let axis = |start: Option<LengthPercentage>,
                        end: Option<LengthPercentage>,
                        basis: f32,
                        used: (f32, f32)| match (start, end) {
                (Some(s), Some(e)) => (s.resolve(basis), e.resolve(basis)),
                _ => used,
            };
            let (t, b) = axis(
                top,
                bottom,
                cb.height,
                (m.y - cb.y, cb.y + cb.height - (m.y + m.height)),
            );
            let (l, r) = axis(
                left,
                right,
                cb.width,
                (m.x - cb.x, cb.x + cb.width - (m.x + m.width)),
            );
            Some([Some(t), Some(r), Some(b), Some(l)])
        }
    }
}

/// Whether the scroll origin of a box with style `s` is at its right and
/// at its bottom edge: the start sides of its writing mode and direction,
/// for a flex container those of its main and cross axes.
fn scroll_origin_end(s: &ComputedValues) -> (bool, bool) {
    use rustomium_style::computed::{FlexDirection, FlexWrap, WritingMode};
    let vertical = s.writing_mode != WritingMode::HorizontalTb;
    let rtl = s.direction == rustomium_style::computed::Direction::Rtl;
    // (`sideways-lr` lines run bottom to top.)
    let mut bottom = vertical && (rtl != (s.writing_mode == WritingMode::SidewaysLr));
    let mut right = (!vertical && rtl)
        || matches!(
            s.writing_mode,
            WritingMode::VerticalRl | WritingMode::SidewaysRl
        );
    let flex = matches!(
        s.display,
        Display::Normal {
            inside: DisplayInside::Flex,
            ..
        }
    );
    if flex {
        let row = matches!(
            s.flex_direction,
            FlexDirection::Row | FlexDirection::RowReverse
        );
        let main_vertical = row == vertical;
        if matches!(
            s.flex_direction,
            FlexDirection::RowReverse | FlexDirection::ColumnReverse
        ) {
            if main_vertical {
                bottom = !bottom;
            } else {
                right = !right;
            }
        }
        if s.flex_wrap == FlexWrap::WrapReverse {
            if main_vertical {
                right = !right;
            } else {
                bottom = !bottom;
            }
        }
    }
    (right, bottom)
}

/// `translate`, `rotate` and `scale`.
///
/// <https://drafts.csswg.org/css-transforms-2/#individual-transform-serialization>
fn serialize_individual_transforms(cv: &ComputedValues, p: &mut impl FnMut(&str, String)) {
    use rustomium_style::scroll_timeline::LengthText as _;
    let none = || "none".to_owned();
    let t = &cv.transforms;
    p(
        "translate",
        t.translate.map_or_else(none, |(x, y, z)| {
            let mut out = x.text();
            if z != 0.0 || y != LengthPercentage::ZERO {
                out = format!("{out} {}", y.text());
            }
            if z != 0.0 {
                out = format!("{out} {}", px(z));
            }
            out
        }),
    );
    p(
        "rotate",
        t.rotate.map_or_else(none, |r| {
            let (axis, sign) = match (r.x, r.y, r.z) {
                (x, y, z) if x == 0.0 && y == 0.0 && z != 0.0 => (String::new(), z),
                (x, y, z) if y == 0.0 && z == 0.0 && x != 0.0 => ("x ".into(), x),
                (x, y, z) if x == 0.0 && z == 0.0 && y != 0.0 => ("y ".into(), y),
                (x, y, z) => (format!("{} {} {} ", num(x), num(y), num(z)), 1.0),
            };
            format!("{axis}{}deg", num(r.angle * sign.signum()))
        }),
    );
    p(
        "scale",
        t.scale.map_or_else(none, |(x, y, z)| {
            if z != 1.0 {
                format!("{} {} {}", num(x), num(y), num(z))
            } else if x != y {
                format!("{} {}", num(x), num(y))
            } else {
                num(x)
            }
        }),
    );
}

/// The properties of animations, transitions and progress timelines.
fn serialize_animations(cv: &ComputedValues, p: &mut impl FnMut(&str, String)) {
    use rustomium_style::animation::{
        AUTO_DURATION, AnimationDirection as Dir, AnimationFillMode as Fill,
        AnimationPlayState as Play, TransitionProperty,
    };
    use rustomium_style::scroll_timeline as st;
    fn list<T>(v: &[T], f: impl Fn(&T) -> String) -> String {
        v.iter().map(f).collect::<Vec<_>>().join(", ")
    }
    let time = |v: &f32| format!("{}s", num(*v));
    let easing = |e: &rustomium_style::animation::EasingFunction| e.to_css();
    let a = &cv.animations;
    // (`auto` reads as 0s for animations of the document's timeline.)
    let clock = a.timelines.iter().all(|t| *t == st::TimelineRef::Auto);
    let duration = |v: &f32| match *v {
        AUTO_DURATION if clock => "0s".into(),
        AUTO_DURATION => "auto".into(),
        v => time(&v),
    };
    p("animation-name", st::names_css(&a.names));
    p("animation-duration", list(&a.durations, duration));
    p("animation-delay", list(&a.delays, time));
    p(
        "animation-iteration-count",
        list(&a.iteration_counts, |v| {
            if v.is_infinite() {
                "infinite".into()
            } else {
                num(*v)
            }
        }),
    );
    p(
        "animation-direction",
        list(&a.directions, |d| {
            (match d {
                Dir::Normal => "normal",
                Dir::Reverse => "reverse",
                Dir::Alternate => "alternate",
                Dir::AlternateReverse => "alternate-reverse",
            })
            .into()
        }),
    );
    p(
        "animation-fill-mode",
        list(&a.fill_modes, |f| {
            (match f {
                Fill::None => "none",
                Fill::Forwards => "forwards",
                Fill::Backwards => "backwards",
                Fill::Both => "both",
            })
            .into()
        }),
    );
    p(
        "animation-play-state",
        list(&a.play_states, |s| {
            (match s {
                Play::Running => "running",
                Play::Paused => "paused",
            })
            .into()
        }),
    );
    p(
        "animation-timing-function",
        list(&a.timing_functions, easing),
    );
    p("animation-timeline", st::timelines_css(&a.timelines));
    p(
        "animation-range-start",
        st::range_css(&a.range_starts, false),
    );
    p("animation-range-end", st::range_css(&a.range_ends, true));
    p(
        "animation-range",
        st::range_shorthand_css(&a.range_starts, &a.range_ends),
    );
    p(
        "transition-property",
        list(&a.transition_properties, |t| match t {
            TransitionProperty::None => "none".into(),
            TransitionProperty::All => "all".into(),
            TransitionProperty::Named(n, _) => n.to_string(),
        }),
    );
    p("transition-duration", list(&a.transition_durations, time));
    p("transition-delay", list(&a.transition_delays, time));
    p(
        "transition-timing-function",
        list(&a.transition_timing_functions, easing),
    );
    let t = &cv.scroll.timelines;
    p("scroll-timeline-name", st::names_css(&t.scroll_names));
    p("scroll-timeline-axis", st::axes_css(&t.scroll_axes));
    p(
        "scroll-timeline",
        st::timeline_shorthand_css::<LengthPercentage>(&t.scroll_names, &t.scroll_axes, None),
    );
    p("view-timeline-name", st::names_css(&t.view_names));
    p("view-timeline-axis", st::axes_css(&t.view_axes));
    p("view-timeline-inset", st::insets_css(&t.view_insets));
    p(
        "view-timeline",
        st::timeline_shorthand_css(&t.view_names, &t.view_axes, Some(&t.view_insets)),
    );
    p("timeline-scope", st::scope_css(&t.scope));
}

/// The scrolling properties (`scroll-snap-*`, `scroll-padding*`,
/// `scroll-margin*`, `scroll-behavior`), logical ones by `direction`.
fn serialize_scroll(cv: &ComputedValues, p: &mut impl FnMut(&str, String)) {
    use rustomium_style::scroll_snap::{ScrollBehavior, box_text};
    let s = &cv.scroll;
    p("scroll-snap-type", s.snap_type.to_css());
    p("scroll-snap-align", s.snap_align.to_css());
    p(
        "scroll-snap-stop",
        (if s.snap_stop_always {
            "always"
        } else {
            "normal"
        })
        .into(),
    );
    p(
        "scroll-behavior",
        match s.behavior {
            ScrollBehavior::Auto => "auto".into(),
            ScrollBehavior::Smooth => "smooth".into(),
        },
    );
    let rtl = cv.direction == rustomium_style::computed::Direction::Rtl;
    let pad = [
        s.padding.top,
        s.padding.right,
        s.padding.bottom,
        s.padding.left,
    ]
    .map(length_percentage_auto);
    let mar = [s.margin.top, s.margin.right, s.margin.bottom, s.margin.left].map(px);
    for (name, v) in [("scroll-padding", &pad), ("scroll-margin", &mar)] {
        for (i, side) in ["top", "right", "bottom", "left"].into_iter().enumerate() {
            p(&format!("{name}-{side}"), v[i].clone());
        }
        let (start, end) = if rtl { (1, 3) } else { (3, 1) };
        p(&format!("{name}-block-start"), v[0].clone());
        p(&format!("{name}-block-end"), v[2].clone());
        p(&format!("{name}-inline-start"), v[start].clone());
        p(&format!("{name}-inline-end"), v[end].clone());
        p(name, box_text(v));
        p(
            &format!("{name}-block"),
            box_text(&[v[0].clone(), v[2].clone()]),
        );
        p(
            &format!("{name}-inline"),
            box_text(&[v[start].clone(), v[end].clone()]),
        );
    }
}

/// The resolved values of `margin-top`, `-right`, `-bottom` and `-left`
/// (CSSOM §9: the used values) of an element with computed values `cv`
/// whose first box fragment is `b`, in pixels; `None` for a side whose
/// computed value is kept.
///
/// `auto` and percentage sides are the margins layout used (CSS 2 §10.3,
/// §10.6, auto margins of flex and grid items, abspos boxes). A length
/// keeps its computed value, so the margin that absorbs an over-constrained
/// block's free space (CSS 2 §10.3.3) reads as specified, as in other
/// engines. Inline boxes (whose fragments drop the margins of edges they
/// do not hold) resolve only `auto` (to zero); table-internal boxes
/// (margins do not apply) and tables (whose element box sits in an
/// anonymous wrapper holding the margins when there are captions) keep
/// their computed values.
fn used_margins(b: &BoxFragment, cv: &ComputedValues) -> Option<[Option<f32>; 4]> {
    use rustomium_style::computed::DisplayInternal;
    let table_like = match cv.display {
        Display::Normal { inside, .. } => inside == DisplayInside::Table,
        Display::Internal(i) => i != DisplayInternal::TableCaption,
        Display::None | Display::Contents => true,
    };
    if table_like {
        return None;
    }
    let inline = b.kind == BoxFragmentKind::Inline;
    let side = |computed: LengthPercentageAuto, used: f32| match computed {
        LengthPercentageAuto::LengthPercentage(l) if !l.has_percentage() => None,
        // Auto margins of inline boxes are zero (CSS 2 §10.3.1, §10.6.1).
        LengthPercentageAuto::Auto if inline => Some(0.0),
        _ if inline => None,
        _ => Some(used),
    };
    let (m, u) = (cv.margin, b.margin);
    Some([
        side(m.top, u.top),
        side(m.right, u.right),
        side(m.bottom, u.bottom),
        side(m.left, u.left),
    ])
}

/// Values of a rendered element that its layout resolves (CSSOM §9): the
/// content box size, the insets and the margins.
#[derive(Debug, Clone, Copy, Default)]
struct UsedValues {
    size: Option<(f32, f32)>,
    insets: Option<[Option<f32>; 4]>,
    margins: Option<[Option<f32>; 4]>,
}

/// What `name` (one of the properties scripts read most) needs of the
/// layout, for [`common_value`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum UsedPart {
    None,
    Size,
    Insets,
    Margins,
}

/// Which used values [`common_value`] reads for `name`; `None` for the
/// properties it does not know.
fn common_property(name: &str) -> Option<UsedPart> {
    Some(match name {
        "width" | "height" => UsedPart::Size,
        "top" | "right" | "bottom" | "left" => UsedPart::Insets,
        "margin-top" | "margin-right" | "margin-bottom" | "margin-left" => UsedPart::Margins,
        "display"
        | "position"
        | "float"
        | "clear"
        | "box-sizing"
        | "overflow-x"
        | "overflow-y"
        | "overflow"
        | "z-index"
        | "min-width"
        | "min-height"
        | "max-width"
        | "max-height"
        | "padding-top"
        | "padding-right"
        | "padding-bottom"
        | "padding-left"
        | "border-top-width"
        | "border-right-width"
        | "border-bottom-width"
        | "border-left-width"
        | "border-top-style"
        | "border-right-style"
        | "border-bottom-style"
        | "border-left-style"
        | "border-top-color"
        | "border-right-color"
        | "border-bottom-color"
        | "border-left-color"
        | "background-color"
        | "opacity"
        | "zoom"
        | "color"
        | "font-family"
        | "font-size"
        | "font-weight"
        | "font-style"
        | "line-height"
        | "text-align"
        | "text-indent"
        | "text-transform"
        | "word-break"
        | "overflow-wrap"
        | "white-space"
        | "direction"
        | "letter-spacing"
        | "word-spacing"
        | "visibility"
        | "vertical-align"
        | "background-image"
        | "cursor"
        | "transform"
        | "writing-mode" => UsedPart::None,
        _ => return None,
    })
}

/// The computed value of `name`, one of [`common_property`]'s.
fn common_value(cv: &ComputedValues, name: &str, used: &UsedValues) -> Option<String> {
    let rendered = cv.display != Display::None;
    let size_used = used.size.filter(|_| rendered);
    let side = |a: usize| -> (LengthPercentageAuto, LengthPercentageAuto, LengthPercentage) {
        let (i, m, p) = (&cv.inset, &cv.margin, &cv.padding);
        match a {
            0 => (i.top, m.top, p.top),
            1 => (i.right, m.right, p.right),
            2 => (i.bottom, m.bottom, p.bottom),
            _ => (i.left, m.left, p.left),
        }
    };
    let border = |a: usize| match a {
        0 => &cv.border.top,
        1 => &cv.border.right,
        2 => &cv.border.bottom,
        _ => &cv.border.left,
    };
    const SIDES: [&str; 4] = ["top", "right", "bottom", "left"];
    let side_of = |s: &str| SIDES.iter().position(|x| *x == s);
    Some(match name {
        "display" => display(cv.display),
        "position" => keyword(&cv.position),
        "float" => keyword(&cv.float),
        "clear" => keyword(&cv.clear),
        "box-sizing" => keyword(&cv.box_sizing),
        "overflow-x" => keyword(&cv.overflow_x),
        "overflow-y" => keyword(&cv.overflow_y),
        "overflow" => {
            if cv.overflow_x == cv.overflow_y {
                keyword(&cv.overflow_x)
            } else {
                format!("{} {}", keyword(&cv.overflow_x), keyword(&cv.overflow_y))
            }
        }
        "z-index" => cv.z_index.map_or("auto".into(), |z| z.to_string()),
        "width" => size_used.map_or_else(|| size(cv.width), |(w, _)| px(w)),
        "height" => size_used.map_or_else(|| size(cv.height), |(_, h)| px(h)),
        "min-width" => size(cv.min_width),
        "min-height" => size(cv.min_height),
        "max-width" => max_size(cv.max_width),
        "max-height" => max_size(cv.max_height),
        "background-color" => cv.background_color_css(),
        "opacity" => rustomium_style::values::css_number(cv.opacity),
        "zoom" => num(cv.zoom),
        "color" => cv.color_css(),
        "font-family" => font_family(&cv.font.family),
        "font-size" => px(cv.font.size),
        "font-weight" => num(cv.font.weight),
        "font-style" => match cv.font.style {
            FontStyle::Normal => "normal".into(),
            FontStyle::Italic => "italic".into(),
            FontStyle::Oblique(a) => format!("oblique {}deg", num(a)),
        },
        "line-height" => match cv.line_height {
            LineHeight::Normal => "normal".into(),
            LineHeight::Number(n) => px(n * cv.font.size),
            LineHeight::Length(l) => px(l),
        },
        "text-align" => keyword(&cv.text_align),
        "text-indent" => length_percentage(cv.text_indent),
        "text-transform" => keyword(&cv.text_transform),
        "word-break" => keyword(&cv.word_break),
        "overflow-wrap" => keyword(&cv.overflow_wrap),
        "white-space" => {
            use rustomium_style::computed::{TextWrapMode as W, WhiteSpaceCollapse as C};
            // The shorthand serializes to its legacy keyword when one
            // matches.
            match (cv.white_space_collapse, cv.text_wrap_mode) {
                (C::Collapse, W::Wrap) => "normal".into(),
                (C::Preserve, W::Nowrap) => "pre".into(),
                (C::Collapse, W::Nowrap) => "nowrap".into(),
                (C::Preserve, W::Wrap) => "pre-wrap".into(),
                (C::PreserveBreaks, W::Wrap) => "pre-line".into(),
                (C::BreakSpaces, W::Wrap) => "break-spaces".into(),
                (c, w) => format!("{} {}", keyword(&c), keyword(&w)),
            }
        }
        "direction" => keyword(&cv.direction),
        "letter-spacing" => {
            if cv.letter_spacing == 0.0 {
                "normal".into()
            } else {
                px(cv.letter_spacing)
            }
        }
        "word-spacing" => px(cv.word_spacing),
        "visibility" => keyword(&cv.visibility),
        "vertical-align" => keyword(&cv.vertical_align),
        "background-image" => {
            rustomium_style::background::serialize_images(&cv.backgrounds.background.images)
        }
        "cursor" => rustomium_style::background::serialize_cursor(cv.cursor).to_owned(),
        "transform" => rustomium_style::transform::serialize_transform(&cv.transforms.transform),
        "writing-mode" => keyword(&cv.writing_mode),
        _ => {
            let used_side = |values: Option<[Option<f32>; 4]>, i: usize| values.and_then(|v| v[i]);
            if let Some(i) = side_of(name) {
                return Some(
                    used_side(used.insets, i).map_or_else(|| length_percentage_auto(side(i).0), px),
                );
            }
            let (kind, rest) = name.split_once('-')?;
            match kind {
                "margin" => {
                    let i = side_of(rest)?;
                    used_side(used.margins, i).map_or_else(|| length_percentage_auto(side(i).1), px)
                }
                "padding" => length_percentage(side(side_of(rest)?).2),
                "border" => {
                    let (s, what) = rest.split_once('-')?;
                    let b = border(side_of(s)?);
                    match what {
                        "width" => px(b.width),
                        "style" => keyword(&b.style),
                        "color" => color(b.color),
                        _ => return None,
                    }
                }
                _ => return None,
            }
        }
    })
}

/// The computed values of `cv` (without a layout).
pub(crate) fn computed_text(cv: &ComputedValues) -> Vec<(String, String)> {
    serialize_computed(cv, &UsedValues::default())
}

fn serialize_computed(cv: &ComputedValues, used: &UsedValues) -> Vec<(String, String)> {
    let mut out: Vec<(String, String)> = Vec::new();
    let mut p = |k: &str, v: String| out.push((k.to_owned(), v));
    // (Those that scripts read most, also read alone.)
    let c = |name: &str, p: &mut dyn FnMut(&str, String)| {
        debug_assert!(common_property(name).is_some(), "{name}");
        if let Some(v) = common_value(cv, name, used) {
            p(name, v);
        }
    };
    c("display", &mut p);
    c("position", &mut p);
    c("float", &mut p);
    c("clear", &mut p);
    c("box-sizing", &mut p);
    c("overflow-x", &mut p);
    c("overflow-y", &mut p);
    let (ox, oy) = cv.overscroll_behavior;
    p("overscroll-behavior-x", keyword(&ox));
    p("overscroll-behavior-y", keyword(&oy));
    p(
        "overscroll-behavior",
        if ox == oy {
            keyword(&ox)
        } else {
            format!("{} {}", keyword(&ox), keyword(&oy))
        },
    );
    p("overscroll-behavior-inline", keyword(&ox));
    p("overscroll-behavior-block", keyword(&oy));
    serialize_scroll(cv, &mut p);
    serialize_animations(cv, &mut p);
    c("overflow", &mut p);
    for name in ["top", "right", "bottom", "left"] {
        c(name, &mut p);
    }
    c("z-index", &mut p);
    c("width", &mut p);
    c("height", &mut p);
    c("min-width", &mut p);
    c("min-height", &mut p);
    c("max-width", &mut p);
    c("max-height", &mut p);
    for side in ["top", "right", "bottom", "left"] {
        c(&format!("margin-{side}"), &mut p);
        c(&format!("padding-{side}"), &mut p);
        c(&format!("border-{side}-width"), &mut p);
        c(&format!("border-{side}-style"), &mut p);
        c(&format!("border-{side}-color"), &mut p);
    }
    c("background-color", &mut p);
    c("opacity", &mut p);
    c("zoom", &mut p);
    c("color", &mut p);
    {
        use rustomium_style::svg::{ColorInterpolation, SvgColor};
        let svg_color = |c: SvgColor| match c {
            SvgColor::Color(c) => color(c),
            SvgColor::CurrentColor => color(cv.color),
        };
        p("filter", filter_list(cv.svg.filter.as_deref(), cv.color));
        let c = &cv.compositing;
        p(
            "backdrop-filter",
            filter_list(c.backdrop_filter.as_deref(), cv.color),
        );
        p("mix-blend-mode", c.mix_blend_mode.name().into());
        p(
            "isolation",
            (if c.isolate { "isolate" } else { "auto" }).into(),
        );
        p(
            "background-blend-mode",
            rustomium_style::compositing::background_blend_text(c),
        );
        p(
            "will-change",
            rustomium_style::compositing::will_change_text(c),
        );
        p(
            "view-transition-name",
            c.view_transition_name.as_deref().unwrap_or("none").into(),
        );
        p("flood-color", svg_color(cv.svg.flood_color));
        p("flood-opacity", num(cv.svg.flood_opacity));
        p("lighting-color", svg_color(cv.svg.lighting_color));
        let ci = |c: ColorInterpolation| -> String {
            match c {
                ColorInterpolation::Auto => "auto",
                ColorInterpolation::SRgb => "srgb",
                ColorInterpolation::LinearRgb => "linearrgb",
            }
            .into()
        };
        p(
            "color-interpolation-filters",
            ci(cv.svg.color_interpolation_filters),
        );
        p("color-interpolation", ci(cv.svg.color_interpolation));
    }
    c("font-family", &mut p);
    c("font-size", &mut p);
    c("font-weight", &mut p);
    c("font-style", &mut p);
    p("font-stretch", format!("{}%", num(cv.font.stretch)));
    rustomium_style::font_features::serialize_computed(&cv.font.features, &mut p);
    rustomium_style::multicol::serialize_computed(cv, &mut p);
    rustomium_style::anchor::serialize_computed(cv, &mut p);
    c("line-height", &mut p);
    c("text-align", &mut p);
    c("text-indent", &mut p);
    c("text-transform", &mut p);
    p("hyphens", keyword(&cv.hyphens));
    c("word-break", &mut p);
    p("line-break", keyword(&cv.line_break));
    p("wrap-inside", keyword(&cv.wrap_inside));
    p("contain", cv.contain.to_css());
    p("touch-action", cv.touch_action.to_css());
    p("scrollbar-gutter", cv.scrollbar_gutter.to_css().to_owned());
    p("field-sizing", cv.field_sizing.to_css().to_owned());
    p("content-visibility", keyword(&cv.content_visibility));
    {
        use rustomium_style::counters::{CounterProperty as C, to_css};
        p("counter-reset", to_css(&cv.counter_reset, C::Reset));
        p(
            "counter-increment",
            to_css(&cv.counter_increment, C::Increment),
        );
        p("counter-set", to_css(&cv.counter_set, C::Set));
    }
    c("overflow-wrap", &mut p);
    p("word-wrap", keyword(&cv.overflow_wrap));
    {
        use rustomium_style::truncation as t;
        p(
            "text-overflow",
            cv.text_overflow
                .as_deref()
                .map_or("clip".into(), t::TextOverflow::to_css),
        );
        p("max-lines", cv.max_lines.to_css());
        p("block-ellipsis", cv.block_ellipsis.to_css());
        p("continue", cv.continue_.to_css().into());
        p(
            "line-clamp",
            t::line_clamp_to_css(cv.max_lines, &cv.block_ellipsis, cv.continue_),
        );
        p(
            "-webkit-line-clamp",
            t::webkit_line_clamp_to_css(cv.max_lines, &cv.block_ellipsis, cv.continue_),
        );
        p(
            "-webkit-box-orient",
            match cv.webkit_box_orient {
                t::BoxOrient::Horizontal => "horizontal",
                t::BoxOrient::Vertical => "vertical",
            }
            .into(),
        );
    }
    {
        p("white-space-collapse", keyword(&cv.white_space_collapse));
        p("text-wrap-mode", keyword(&cv.text_wrap_mode));
        // The shorthand serializes to its legacy keyword when one matches.
        c("white-space", &mut p);
    }
    {
        let l = &cv.text_decoration_line;
        let line = [
            (l.underline, "underline"),
            (l.overline, "overline"),
            (l.line_through, "line-through"),
        ]
        .iter()
        .filter(|(on, _)| *on)
        .map(|(_, n)| *n)
        .collect::<Vec<_>>()
        .join(" ");
        let line = if line.is_empty() {
            "none".to_owned()
        } else {
            line
        };
        let style = keyword(&cv.text_decoration_style);
        let col = color(cv.text_decoration_color);
        p("text-decoration", format!("{line} {style} {col}"));
        p("text-decoration-line", line);
        p("text-decoration-style", style);
        p("text-decoration-color", col);
    }
    {
        let width = px(cv.text_stroke_width);
        let col = color(cv.text_stroke_color.unwrap_or(cv.color));
        p("-webkit-text-stroke", format!("{width} {col}"));
        p("-webkit-text-stroke-width", width);
        p("-webkit-text-stroke-color", col);
    }
    c("direction", &mut p);
    c("letter-spacing", &mut p);
    c("word-spacing", &mut p);
    c("visibility", &mut p);
    c("vertical-align", &mut p);
    p("list-style-position", keyword(&cv.list_style_position));
    {
        use rustomium_style::background as bg;
        let b = &cv.backgrounds.background;
        c("background-image", &mut p);
        p("background-position", bg::serialize_positions(b));
        p("background-size", bg::serialize_sizes(&b.size));
        p("background-repeat", bg::serialize_repeats(&b.repeat));
        p(
            "background-attachment",
            bg::serialize_attachments(&b.attachment),
        );
        p("background-origin", bg::serialize_boxes(&b.origin));
        p("background-clip", bg::serialize_boxes(&b.clip));
        p(
            "mask-image",
            bg::serialize_images(&cv.backgrounds.mask.layers.images),
        );
        p(
            "box-shadow",
            bg::serialize_shadows(&cv.backgrounds.box_shadow),
        );
        c("cursor", &mut p);
    }
    {
        use rustomium_style::grid as g;
        let gv = &cv.grid;
        let tracks = |t: &[rustomium_style::computed::TrackSize]| {
            if t.is_empty() {
                "auto".to_owned()
            } else {
                t.iter()
                    .map(g::serialize_track)
                    .collect::<Vec<_>>()
                    .join(" ")
            }
        };
        p(
            "grid-template-rows",
            g::serialize_template(&gv.template_rows),
        );
        p(
            "grid-template-columns",
            g::serialize_template(&gv.template_columns),
        );
        p(
            "grid-template-areas",
            g::serialize_areas(&gv.template_areas),
        );
        p("grid-auto-rows", tracks(&gv.auto_rows));
        p("grid-auto-columns", tracks(&gv.auto_columns));
        p("grid-auto-flow", g::serialize_auto_flow(gv.auto_flow));
        for sh in [
            "grid-row",
            "grid-column",
            "grid-area",
            "grid-template",
            "grid",
        ] {
            if let Some(v) = g::serialize_computed_shorthand(sh, gv) {
                p(sh, v);
            }
        }
        p("grid-row-start", g::serialize_line(&gv.row_start));
        p("grid-row-end", g::serialize_line(&gv.row_end));
        p("grid-column-start", g::serialize_line(&gv.column_start));
        p("grid-column-end", g::serialize_line(&gv.column_end));
        c("transform", &mut p);
        serialize_individual_transforms(cv, &mut p);
        p(
            "aspect-ratio",
            rustomium_style::transform::serialize_aspect_ratio(cv.aspect_ratio),
        );
    }
    c("writing-mode", &mut p);
    p("text-orientation", keyword(&cv.text_orientation));
    p("text-combine-upright", keyword(&cv.text_combine_upright));
    let border_box = used
        .size
        .filter(|_| cv.display != Display::None)
        .and_then(|(w, h)| {
            if cv.box_sizing == rustomium_style::computed::BoxSizing::BorderBox {
                return Some((w, h));
            }
            let (b, d) = (&cv.border, &cv.padding);
            if [d.top, d.right, d.bottom, d.left]
                .iter()
                .any(|d| d.fraction != 0.0)
            {
                return None;
            }
            Some((
                w + b.left.width + b.right.width + d.left.px + d.right.px,
                h + b.top.width + b.bottom.width + d.top.px + d.bottom.px,
            ))
        });
    crate::computed_rest::serialize(cv, border_box, &mut p);
    for (all, prefix) in [
        ("margin", "margin-"),
        ("padding", "padding-"),
        ("inset", ""),
    ] {
        let sides = ["top", "right", "bottom", "left"].map(|s| {
            let name = format!("{prefix}{s}");
            out.iter()
                .find(|(k, _)| *k == name)
                .map_or_else(String::new, |(_, v)| v.clone())
        });
        out.push((all.to_owned(), crate::computed_rest::sides(&sides)));
    }
    logical_aliases(cv, &mut out);
    out
}

/// The resolved value of a grid container's `grid-template-rows` /
/// `grid-template-columns` (CSS Grid 2 §7.2.6): every track's used size in
/// px, `repeat()` expanded, with the explicit lines' names; a subgridded
/// axis is `subgrid` with the names of each line.
fn resolved_tracks(a: &rustomium_layout::GridAxisTracks) -> String {
    let names = |n: &[std::sync::Arc<str>]| {
        let v: Vec<String> = n
            .iter()
            .map(|n| {
                let mut s = String::new();
                rustomium_css_parser::serialize_identifier(n, &mut s);
                s
            })
            .collect();
        format!("[{}]", v.join(" "))
    };
    if let Some(sg) = &a.subgrid {
        let mut out = vec!["subgrid".to_owned()];
        out.extend(sg.iter().map(|n| names(n)));
        return out.join(" ");
    }
    if a.sizes.is_empty() {
        return "none".into();
    }
    let mut out = Vec::with_capacity(a.sizes.len() * 2 + 1);
    for (i, s) in a.sizes.iter().enumerate() {
        if let Some(n) = a.names.get(i).filter(|n| !n.is_empty()) {
            out.push(names(n));
        }
        out.push(px(*s));
    }
    if let Some(n) = a.names.get(a.sizes.len()).filter(|n| !n.is_empty()) {
        out.push(names(n));
    }
    out.join(" ")
}

/// Gives the flow-relative longhands (`margin-block-start`, `inline-size`,
/// ...) the values of the physical longhands they map to for the writing
/// mode and direction of `cv` (CSS Logical 1 §4).
fn logical_aliases(cv: &ComputedValues, out: &mut Vec<(String, String)>) {
    use rustomium_style::properties::LonghandId;
    let at: HashMap<String, usize> = out
        .iter()
        .enumerate()
        .map(|(i, (k, _))| (k.clone(), i))
        .collect();
    let mut add = Vec::new();
    for &id in LonghandId::ALL {
        if !id.is_logical() {
            continue;
        }
        let phys = id.to_physical_wm(cv.writing_mode, cv.direction);
        let Some(&i) = at.get(phys.name()) else {
            continue;
        };
        let value = out[i].1.clone();
        match at.get(id.name()) {
            Some(&j) => out[j].1 = value,
            None => add.push((id.name().to_owned(), value)),
        }
    }
    out.extend(add);
}

struct ImageSizes<'a>(&'a HashMap<NodeId, (Image, Size)>, &'a HashMap<NodeId, f32>);

impl IntrinsicSizes for ImageSizes<'_> {
    fn intrinsic_size(&self, node: NodeId) -> Option<Size> {
        self.0.get(&node).map(|(_, s)| *s)
    }

    fn natural_dimensions(&self, node: NodeId) -> Option<NaturalDimensions> {
        if let Some(&r) = self.1.get(&node) {
            return Some(NaturalDimensions::ratio_only(r));
        }
        self.intrinsic_size(node).map(NaturalDimensions::from_size)
    }
}

struct Images<'a>(
    &'a HashMap<NodeId, (Image, Size)>,
    &'a HashMap<Arc<str>, Image>,
    &'a HashMap<NodeId, Image>,
    &'a HashMap<NodeId, rustomium_bindings::webgl::WebGlSurface>,
);

impl ImageProvider for Images<'_> {
    fn image(&self, node: NodeId) -> Option<Image> {
        if let Some(i) = self.2.get(&node) {
            return Some(i.clone());
        }
        self.0.get(&node).map(|(i, _)| i.clone())
    }

    fn css_image(&self, url: &str) -> Option<Image> {
        self.1.get(url).cloned()
    }

    fn video(&self, node: NodeId) -> Option<rustomium_paint::VideoPaint> {
        // A WebGL canvas paints its surface like a video frame.
        self.3
            .get(&node)
            .map(|&(surface, natural)| rustomium_paint::VideoPaint {
                player: surface,
                natural,
                poster: false,
            })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keywords_and_numbers() {
        assert_eq!(keyword(&Position::Static), "static");
        assert_eq!(
            keyword(&rustomium_style::computed::GenericFamily::SansSerif),
            "sans-serif"
        );
        assert_eq!(num(12.0), "12");
        assert_eq!(num(12.5), "12.5");
        assert_eq!(num(1.0 / 3.0), "0.333");
        assert_eq!(
            color(Rgba {
                r: 1.0,
                g: 0.0,
                b: 0.0,
                a: 1.0
            }),
            "rgb(255, 0, 0)"
        );
        assert_eq!(display(Display::BLOCK), "block");
        assert_eq!(display(Display::INLINE), "inline");
    }

    fn engine_for(html: &str) -> (Engine, Dom, NodeId) {
        let mut dom = Dom::new();
        let document =
            rustomium_dom::parse_document(&mut dom, html, rustomium_dom::ParseOptions::default());
        let fonts = Rc::new(RefCell::new(FontContext::bundled_only()));
        let engine = Engine::new(
            fonts,
            Viewport {
                width: 800.0,
                height: 600.0,
                scale: 1.0,
                dark: false,
            },
        );
        (engine, dom, document)
    }

    fn by_id(dom: &Dom, document: NodeId, id: &str) -> NodeId {
        dom.descendants(document)
            .find(|&n| {
                dom.element(n)
                    .is_some_and(|e| e.attribute("id") == Some(id))
            })
            .expect("element")
    }

    /// The layout after a change, compared with a fresh engine's.
    fn assert_same_as_fresh(engine: &mut Engine, dom: &Dom, document: NodeId) {
        let kept = engine.ensure_layout(dom, document).dump(dom);
        let mut fresh = Engine::new(engine.fonts.clone(), engine.viewport);
        assert_eq!(kept, fresh.ensure_layout(dom, document).dump(dom));
    }

    const PAGE: &str = "<!doctype html><style>.wide{width:300px} .red{color:red} .bg{background-color:yellow;outline:1px solid} .t1{transform:translateX(10px)} .t2{transform:translateX(900px)}</style><body><div id=a>Some text that wraps</div><p id=p>Para</p></body>";

    #[test]
    fn element_metrics_follow_new_layouts() {
        let (mut engine, mut dom, document) = engine_for(
            "<style>body { margin: 0 } div { height: 10px }</style><div id=a></div><div id=b><span id=s>x</span></div>",
        );
        let a = by_id(&dom, document, "a");
        let b = by_id(&dom, document, "b");
        let s = by_id(&dom, document, "s");
        let top = |engine: &mut Engine, dom: &Dom, n| {
            engine
                .metrics(dom, document, n)
                .map(|m| (m.border_boxes[0].y, m.border_boxes[0].height))
        };
        assert_eq!(top(&mut engine, &dom, a), Some((0.0, 10.0)));
        assert_eq!(top(&mut engine, &dom, b), Some((10.0, 10.0)));
        assert!(top(&mut engine, &dom, s).is_some_and(|(y, _)| y >= 10.0));
        // A layout change moves `b`: the next query sees the new layout.
        dom.set_attribute(a, "style", "height: 25px");
        assert_eq!(top(&mut engine, &dom, b), Some((25.0, 10.0)));
        // A removed node has no boxes.
        dom.remove(a);
        assert_eq!(top(&mut engine, &dom, b), Some((0.0, 10.0)));
    }

    #[test]
    fn frames_keep_their_styles_when_only_parent_layout_inputs_change() {
        let (mut engine, mut dom, document) =
            engine_for("<iframe id=f style='width:300px;height:200px'></iframe>");
        let frame = by_id(&dom, document, "f");
        let doc = rustomium_dom::parse_document(
            &mut dom,
            "<p id=x>frame text</p>",
            rustomium_dom::ParseOptions::default(),
        );
        let x = by_id(&dom, doc, "x");
        engine.frame_docs = vec![(frame, doc)];
        assert!(engine.metrics(&dom, document, x).is_some());
        let generation = |e: &Engine| e.children[&frame].engine.style_generation;
        let before = generation(&engine);
        // Images or frames changed in the parent: the frame relays out
        // with its styles.
        engine.invalidate_layout();
        assert!(engine.metrics(&dom, document, x).is_some());
        assert_eq!(generation(&engine), before);
        // Stylesheets or element state changed: the frame restyles.
        engine.invalidate_style();
        assert!(engine.metrics(&dom, document, x).is_some());
        assert_ne!(generation(&engine), before);
    }

    #[test]
    fn layout_is_kept_for_changes_layout_cannot_see() {
        let (mut engine, mut dom, document) = engine_for(PAGE);
        engine.ensure_layout(&dom, document);
        assert_eq!(engine.layout_count, 1);
        let a = by_id(&dom, document, "a");
        dom.set_attribute(a, "data-state", "open");
        let body = dom.parent(a).expect("body");
        let script = dom.create_element(
            document,
            Some(rustomium_dom::Namespace::Html),
            None,
            "script",
            Vec::new(),
        );
        dom.append_child(body, script).expect("appended");
        assert_same_as_fresh(&mut engine, &dom, document);
        assert_eq!(engine.layout_count, 1, "kept");
        assert!(engine.layout_is_current(&dom, document));
    }

    #[test]
    fn painted_frames_are_the_last_layout() {
        let (mut engine, mut dom, document) =
            engine_for("<p id=a>one</p><p id=b>two</p><p id=c>three</p>");
        engine.ensure_layout(&dom, document);
        let first = engine
            .painted(&dom, document, 0, true, false)
            .expect("a frame");
        let a = by_id(&dom, document, "a");
        let b = by_id(&dom, document, "b");
        assert!(first.boxes.iter().any(|x| x.node == a));
        // Changes after the paint are the next frame's: no layout here,
        // and nothing of what was removed since.
        dom.remove(a);
        let count = engine.layout_count;
        let same = engine
            .painted(&dom, document, first.key, true, false)
            .expect("a frame");
        assert!(same.unchanged, "the same layout");
        let frame = engine
            .painted(&dom, document, 0, true, false)
            .expect("a frame");
        assert_eq!(engine.layout_count, count, "no layout");
        assert!(frame.boxes.iter().all(|x| x.node != a));
        assert!(frame.content.iter().all(|x| x.node != a));
        assert!(frame.boxes.iter().any(|x| x.node == b));
        // Hosts that do not paint lay the changes out.
        let fresh = engine
            .painted(&dom, document, frame.key, true, true)
            .expect("a frame");
        assert_eq!(engine.layout_count, count + 1);
        assert!(fresh.boxes.iter().any(|x| x.node == b));
    }

    #[test]
    fn scrolls_keep_the_painted_boxes() {
        let (mut engine, dom, document) =
            engine_for("<p id=a>one</p><div style='height: 5000px'></div><p id=b>two</p>");
        engine.ensure_layout(&dom, document);
        let full = engine
            .painted(&dom, document, 0, true, false)
            .expect("a frame");
        let boxes = engine
            .painted(&dom, document, 0, false, false)
            .expect("a frame");
        assert!(boxes.content.is_empty() && !full.content.is_empty());
        assert_eq!(boxes.boxes, full.boxes);
        engine.scroll = (0.0, 4000.0);
        let same = engine
            .painted(&dom, document, boxes.key, false, false)
            .expect("a frame");
        assert!(same.unchanged);
        assert_eq!(same.viewport.y, 4000.0);
        // With what shows, it is another frame.
        let moved = engine
            .painted(&dom, document, full.key, true, false)
            .expect("a frame");
        assert!(!moved.unchanged);
        assert_eq!(moved.boxes, full.boxes);
    }

    #[test]
    fn layout_is_redone_when_styles_or_text_change() {
        let (mut engine, mut dom, document) = engine_for(PAGE);
        engine.ensure_layout(&dom, document);
        let a = by_id(&dom, document, "a");
        dom.set_attribute(a, "class", "wide");
        assert_same_as_fresh(&mut engine, &dom, document);
        assert_eq!(engine.layout_count, 2);
        // A paint-only change (`color`) patches the fragments' values.
        dom.set_attribute(a, "class", "wide red");
        assert_same_as_fresh(&mut engine, &dom, document);
        assert_eq!(engine.layout_count, 2);
        let p = by_id(&dom, document, "p");
        let t = dom.first_child(p).expect("text");
        dom.replace_data(t, 0, 4, "Longer paragraph");
        assert_same_as_fresh(&mut engine, &dom, document);
        assert_eq!(engine.layout_count, 3);
    }

    #[test]
    fn paint_only_changes_patch_fragments() {
        let (mut engine, mut dom, document) = engine_for(PAGE);
        engine.ensure_layout(&dom, document);
        let a = by_id(&dom, document, "a");
        dom.set_attribute(a, "class", "bg");
        assert_same_as_fresh(&mut engine, &dom, document);
        assert_eq!(engine.layout_count, 1, "kept");
        let mut background = None;
        let tree = engine.layout.as_mut().expect("layout");
        rustomium_layout::restyle_fragments(tree, &dom, None, &mut |node, _, text, current| {
            if node == a && !text {
                background = Some(current.background_color);
            }
            None
        });
        let bg = background.expect("fragment of #a");
        assert!(bg.r > 0.9 && bg.g > 0.9 && bg.b < 0.1, "{bg:?}");
        let mut kept = None;
        let tree = engine.layout.as_mut().expect("layout");
        rustomium_layout::restyle_fragments(tree, &dom, None, &mut |node, _, text, current| {
            if node == a && !text && kept.is_none() {
                kept = Some(current.clone());
            }
            None
        });
        let primary = &engine
            .styles()
            .expect("styles")
            .element_styles(a)
            .expect("a")
            .primary;
        assert!(Arc::ptr_eq(primary, &kept.expect("style")));
    }

    /// The kept layout equals a fresh one, computed values of every
    /// fragment included (anonymous boxes too).
    fn assert_equal_to_fresh(engine: &mut Engine, dom: &Dom, document: NodeId) {
        let kept = engine.ensure_layout(dom, document).clone();
        let mut fresh = Engine::new(engine.fonts.clone(), engine.viewport);
        let full = fresh.ensure_layout(dom, document);
        assert_eq!(rustomium_layout::first_difference(&kept, full, dom), None);
    }

    #[test]
    fn inherited_paint_changes_keep_the_layout() {
        let page = "<!doctype html><style>.c{color:red} .h{visibility:hidden} \
            .k{visibility:collapse} .u{text-decoration:underline} .f{font-size:30px} \
            table{border-collapse:collapse} td{border:1px solid}</style>\
            <body><div id=a>text <span>inline</span><p>block</p> more</div>\
            <div id=w><ul><li>item</li></ul></div>\
            <div id=tw><table><tr><td>cell</td></tr></table></div>\
            <div id=d>decorated <b>bold</b></div></body>";
        let (mut engine, mut dom, document) = engine_for(page);
        engine.ensure_layout(&dom, document);
        let count = engine.layout_count;
        // `color` and `visibility` are inherited and paint-only: the
        // descendants, anonymous blocks and list markers follow.
        for (id, class) in [("a", "c"), ("a", "c h"), ("w", "c"), ("w", "h"), ("a", "")] {
            let n = by_id(&dom, document, id);
            dom.set_attribute(n, "class", class);
            assert_equal_to_fresh(&mut engine, &dom, document);
            assert_eq!(engine.layout_count, count, "kept for #{id}.{class}");
        }
        // A collapsed-border table holds resolved border colours.
        let tw = by_id(&dom, document, "tw");
        dom.set_attribute(tw, "class", "c");
        assert_equal_to_fresh(&mut engine, &dom, document);
        assert_eq!(
            engine.layout_count,
            count + 1,
            "collapsed borders relay out"
        );
        // Text decorations hold the decorating box's colour.
        let d = by_id(&dom, document, "d");
        dom.set_attribute(d, "class", "u");
        assert_equal_to_fresh(&mut engine, &dom, document);
        dom.set_attribute(d, "class", "u c");
        assert_equal_to_fresh(&mut engine, &dom, document);
        assert_eq!(
            engine.layout_count,
            count + 2,
            "a new decoration relays out"
        );
        // Changes that do affect geometry still relay out.
        dom.set_attribute(d, "class", "");
        assert_equal_to_fresh(&mut engine, &dom, document);
        for class in ["k", "f"] {
            let before = engine.layout_count;
            dom.set_attribute(d, "class", class);
            assert_equal_to_fresh(&mut engine, &dom, document);
            assert_eq!(engine.layout_count, before + 1, "{class} relays out");
        }
        let a = by_id(&dom, document, "a");
        let before = engine.layout_count;
        dom.set_attribute(a, "style", "color: blue; width: 100px");
        assert_equal_to_fresh(&mut engine, &dom, document);
        assert_eq!(engine.layout_count, before + 1, "width relays out");
    }

    #[test]
    fn inline_svg_content_changes_keep_the_layout() {
        let page = "<!doctype html><body><p>before</p>\
            <svg id=s width=100 height=50><g id=g><rect id=r width=10 height=10 fill=red/></g></svg>\
            <p>after</p></body>";
        let (mut engine, mut dom, document) = engine_for(page);
        engine.ensure_layout(&dom, document);
        let count = engine.layout_count;
        let r = by_id(&dom, document, "r");
        let g = by_id(&dom, document, "g");
        dom.set_attribute(r, "transform", "rotate(10)");
        dom.set_attribute(r, "fill", "blue");
        dom.set_attribute(g, "style", "opacity: 0.5; display: none");
        let circle = dom.create_element(
            document,
            Some(rustomium_dom::Namespace::Svg),
            None,
            "circle",
            Vec::new(),
        );
        dom.append_child(g, circle).expect("appended");
        assert_equal_to_fresh(&mut engine, &dom, document);
        assert_eq!(engine.layout_count, count, "kept");
        // The root's own size attributes are layout inputs.
        let s = by_id(&dom, document, "s");
        dom.set_attribute(s, "width", "200");
        assert_equal_to_fresh(&mut engine, &dom, document);
        assert_eq!(engine.layout_count, count + 1);
    }

    #[test]
    fn transform_changes_patch_fragments() {
        let (mut engine, mut dom, document) = engine_for(PAGE);
        engine.ensure_layout(&dom, document);
        let a = by_id(&dom, document, "a");
        // `none` -> a transform: a new containing block, relayout.
        dom.set_attribute(a, "class", "t1");
        assert_same_as_fresh(&mut engine, &dom, document);
        assert_eq!(engine.layout_count, 2);
        // One transform -> another (wider than the viewport: the scrollable
        // size changes too): patched.
        dom.set_attribute(a, "class", "t2");
        assert_same_as_fresh(&mut engine, &dom, document);
        assert_eq!(engine.layout_count, 2, "kept");
    }

    #[test]
    fn image_sizes_relayout_without_restyle() {
        let (mut engine, dom, document) = engine_for(PAGE);
        engine.ensure_layout(&dom, document);
        let styles = engine.styles().expect("styles").clone();
        engine.invalidate_layout();
        assert!(!engine.layout_is_current(&dom, document));
        engine.ensure_layout(&dom, document);
        assert_eq!(engine.layout_count, 2);
        let a = by_id(&dom, document, "a");
        let (old, new) = (
            styles.element_styles(a).expect("old"),
            engine
                .styles()
                .expect("new")
                .element_styles(a)
                .expect("new"),
        );
        assert!(Arc::ptr_eq(&old.primary, &new.primary), "styles were kept");
    }

    #[test]
    fn transitions_start_when_set_together_with_the_new_value() {
        // CSS Transitions §3: the before-change style is the old style even
        // when it had no transition properties (WPT's interpolation tests
        // set `transition-*` and the new value in one go).
        let (mut engine, mut dom, document) =
            engine_for("<div id=t style='margin-left: 10px'></div>");
        let t = by_id(&dom, document, "t");
        let left = |e: &mut Engine, dom: &Dom| {
            e.computed_style_property(dom, document, t, None, "margin-left", false)
        };
        assert_eq!(left(&mut engine, &dom).as_deref(), Some("10px"));
        dom.set_attribute(
            t,
            "style",
            "margin-left: 20px; transition: margin-left 100s -50s linear",
        );
        assert_eq!(left(&mut engine, &dom).as_deref(), Some("15px"));
    }

    #[test]
    fn margins_resolve_to_used_values() {
        // CSSOM Â§9: auto and percentage margins read as the margins layout
        // used; lengths as computed (also an over-constrained block's).
        let (mut engine, dom, document) = engine_for(
            "<div style='width: 200px'><div id=a style='width: 50px; margin: 0 auto'></div>\
             <div id=b style='width: 50px; margin-left: 10%'></div>\
             <div id=c style='width: 50px; margin-right: 7px'></div>\
             <span id=d style='margin-left: auto'>x</span></div>",
        );
        let mut get = |id: &str, name: &str| {
            let n = by_id(&dom, document, id);
            engine.computed_style_property(&dom, document, n, None, name, false)
        };
        assert_eq!(get("a", "margin-left").as_deref(), Some("75px"));
        assert_eq!(get("a", "margin-right").as_deref(), Some("75px"));
        assert_eq!(get("a", "margin-top").as_deref(), Some("0px"));
        assert_eq!(get("b", "margin-left").as_deref(), Some("20px"));
        assert_eq!(get("c", "margin-right").as_deref(), Some("7px"));
        // Auto margins of inline boxes are zero (CSS 2 §10.3.1).
        assert_eq!(get("d", "margin-left").as_deref(), Some("0px"));
    }

    #[test]
    fn properties_read_alone_are_those_of_the_whole_style() {
        // The properties scripts read most are serialized alone: as
        // serializing every property gives them, with and without a
        // layout, for pseudo-elements and unrendered elements too.
        let html = "<!doctype html><style>\
             body { margin: 5px; font: italic 13px/1.5 Georgia, serif }\
             .p { position: relative; top: 10%; left: 3px; z-index: 4 }\
             .a { position: absolute; right: 5%; bottom: 2em; width: 30% }\
             .m { margin: 0 auto; width: 100px; border: 3px dashed; color: rgb(1 2 3 / .5) }\
             .m::before { content: 'x'; padding: 2px; margin-left: 10% }\
             .h { display: none; width: 50%; color: green }\
             .z { zoom: 2; width: 40px; letter-spacing: 1px; overflow: hidden scroll }\
             .g { display: grid; grid-template-columns: 1fr 2fr; float: left }\
             .t { transform: rotate(3deg); background: url(x.png), linear-gradient(red, blue);\
                  white-space: pre; writing-mode: vertical-rl; cursor: pointer }\
             .v { min-width: 10%; max-height: calc(10px + 5%); vertical-align: 3px; line-height: 20px }\
             </style><div class=p><div class=a>a<span class=v>b</span></div></div>\
             <div class=m>m</div><div class=h><b>h</b></div><div class=z><p class=m>z</p></div>\
             <div class=g><i>1</i><i>2</i></div><div class='t v'>t</div><input><img><svg><rect/></svg>";
        for layout in [false, true] {
            let (mut engine, dom, document) = engine_for(html);
            let mut seen = 0;
            for n in dom.descendants(document) {
                if dom.element(n).is_none() {
                    continue;
                }
                for pseudo in [None, Some("before"), Some("after")] {
                    let all: HashMap<String, String> = engine
                        .computed_style_with(&dom, document, n, pseudo, layout, false)
                        .into_iter()
                        .collect();
                    let laid_out = engine.layout_is_current(&dom, document);
                    for name in all.keys().filter(|k| common_property(k).is_some()) {
                        seen += 1;
                        let alone =
                            engine.computed_style_property(&dom, document, n, pseudo, name, layout);
                        // (Reading an inset or a margin may lay out.)
                        if engine.layout_is_current(&dom, document) == laid_out {
                            assert_eq!(alone.as_ref(), all.get(name), "{n:?} {pseudo:?} {name}");
                        }
                    }
                    if all.is_empty() {
                        assert_eq!(
                            engine.computed_style_property(
                                &dom, document, n, pseudo, "color", layout
                            ),
                            None
                        );
                    }
                }
            }
            assert!(seen > 1000, "{seen}");
            assert!(engine.computed_cache.entries.is_empty());
        }
    }

    #[test]
    fn colors_of_the_body_keep_the_layout() {
        let (mut engine, mut dom, document) = engine_for(PAGE);
        engine.ensure_layout(&dom, document);
        let a = by_id(&dom, document, "a");
        let body = dom.parent(a).expect("body");
        let root = dom.document_element(document).expect("root");
        for (i, n) in [body, root].into_iter().enumerate() {
            dom.set_attribute(n, "style", "color: rgb(1, 2, 3)");
            assert_same_as_fresh(&mut engine, &dom, document);
            assert_eq!(engine.layout_count, 1 + i as u64, "kept");
            // The canvas takes its background at layout.
            dom.set_attribute(n, "style", "background: rgb(9, 9, 9)");
            assert_same_as_fresh(&mut engine, &dom, document);
            assert_eq!(engine.layout_count, 2 + i as u64, "laid out");
            dom.set_attribute(n, "style", "background: rgb(9, 9, 9); color: red");
        }
    }

    #[test]
    fn colors_of_decorations_and_derived_boxes_keep_the_layout() {
        // `<body>`'s box has other `overflow` than its style, the table
        // is in an anonymous wrapper, the decoration is drawn on the text
        // of other elements, and the cells' collapsed borders are not
        // drawn.
        let (mut engine, mut dom, document) = engine_for(
            "<style>body { overflow: auto } u { color: red } table { border-collapse: collapse }\
             </style><body id=body><div id=d style='text-decoration: underline'>a <u>b</u></div>\
             <table style='position: relative'><tr><td>c</table></body>",
        );
        engine.ensure_layout(&dom, document);
        let body = by_id(&dom, document, "body");
        for (i, color) in ["blue", "green", "color(display-p3 1 0 0)"]
            .iter()
            .enumerate()
        {
            dom.set_attribute(body, "style", &format!("color: {color}"));
            assert_same_as_fresh(&mut engine, &dom, document);
            assert_eq!(engine.layout_count, 1, "kept {i}");
        }
    }

    /// A page whose elements are mostly unrendered: `groups` blocks, each
    /// with a visible span and a `display: none` subtree (with
    /// pseudo-elements, custom properties, a size container).
    fn hidden_page(groups: usize) -> String {
        let mut html = String::from(
            "<!doctype html><html><head><title>t</title><meta charset=utf-8>\
             <style>\
             :root { --a: 1px; color: rgb(0, 0, 9) }\
             .g { padding: 3px; font-size: 20px }\
             .h { display: none; --b: two; margin-left: 2em }\
             .h b { color: rgb(1, 2, 3); width: 50% }\
             .h b::before { content: 'x'; color: rgb(4, 5, 6) }\
             .h i { display: block; padding-left: var(--a) }\
             .c { container-type: inline-size }\
             @container (min-width: 100px) { .h u { color: rgb(7, 8, 9) } }\
             .on b { color: rgb(9, 9, 9) }\
             </style></head><body>",
        );
        for i in 0..groups {
            html.push_str(&format!(
                "<div class='g c' id=g{i}><span>v</span>\
                 <p class=h id=h{i}><b id=b{i}>x</b><i>y</i><u>z</u></p></div>"
            ));
        }
        html
    }

    #[test]
    fn computed_styles_of_unrendered_elements_cost_one_resolve() {
        // Ad scripts read the computed styles of every element
        // (`querySelectorAll('*')`): one side resolve for all unrendered
        // ones, not one per element (quadratic: cnn.com froze).
        let (mut engine, mut dom, document) = engine_for(&hidden_page(800));
        let elements: Vec<NodeId> = dom
            .descendants(document)
            .filter(|&n| dom.element(n).is_some())
            .collect();
        assert!(elements.len() > 4000);
        let read = |e: &mut Engine, dom: &Dom, name: &str| {
            for &n in &elements {
                e.computed_style_property(dom, document, n, None, name, false);
            }
        };
        read(&mut engine, &dom, "position");
        read(&mut engine, &dom, "visibility");
        // (The first elements, `<html>` and `<head>`'s, are not in a size
        // container: answered from the styles alone; the first that is
        // lays the document out, measuring the containers: once more, for
        // its subtree, then for all.)
        assert_eq!(engine.hidden_resolves, 3);
        // A DOM change: again, and no stale values.
        let h = by_id(&dom, document, "h7");
        let b = by_id(&dom, document, "b7");
        let color = |e: &mut Engine, dom: &Dom| {
            e.computed_style_property(dom, document, b, None, "color", false)
        };
        assert_eq!(color(&mut engine, &dom).as_deref(), Some("rgb(1, 2, 3)"));
        dom.set_attribute(h, "class", "h on");
        assert_eq!(color(&mut engine, &dom).as_deref(), Some("rgb(9, 9, 9)"));
        assert_eq!(engine.hidden_resolves, 4, "the subtree");
        read(&mut engine, &dom, "display");
        assert_eq!(engine.hidden_resolves, 5, "every subtree");
        // Laid-out queries: the layout is current (the elements are in size
        // containers: their queries forced it already).
        for &n in &elements {
            engine.computed_style_property(&dom, document, n, None, "width", true);
        }
        assert_eq!(engine.hidden_resolves, 5);
    }

    #[test]
    fn computed_styles_of_unrendered_elements_match_a_reference_resolve() {
        let (mut engine, mut dom, document) = engine_for(&hidden_page(20));
        let check = |engine: &mut Engine, dom: &Dom, layout: bool| {
            engine.ensure_layout(dom, document);
            let container_sizes = engine.container_sizes.clone();
            let device = crate::document::device(engine.viewport);
            let reference = engine.stylist.resolve_with(
                dom,
                document,
                &device,
                ResolveOptions {
                    container_sizes: Some(&container_sizes),
                    reference: true,
                    style_hidden: true,
                    ..ResolveOptions::default()
                },
            );
            let mut hidden = 0;
            for n in dom.descendants(document) {
                let Some(want) = reference.element_styles(n) else {
                    continue;
                };
                let rendered = engine.styles().and_then(|s| s.element_styles(n)).is_some();
                hidden += usize::from(!rendered);
                let pseudos = [
                    (None, Some(&want.primary)),
                    (Some("before"), want.before.as_ref()),
                    (Some("after"), want.after.as_ref()),
                ];
                for (pseudo, cv) in pseudos {
                    let got = engine.computed_style_with(dom, document, n, pseudo, layout, true);
                    let Some(cv) = cv else {
                        assert!(got.is_empty(), "{n:?} {pseudo:?}");
                        continue;
                    };
                    let mut expected = serialize_computed(cv, &UsedValues::default());
                    if pseudo.is_none() {
                        expected.extend(reference.custom_properties(n));
                    }
                    let strip = |v: Vec<(String, String)>| -> Vec<(String, String)> {
                        v.into_iter()
                            .filter(|(k, _)| {
                                !rendered
                                    || !matches!(
                                        k.as_str(),
                                        "width"
                                            | "height"
                                            | "inline-size"
                                            | "block-size"
                                            | "inset-block-start"
                                            | "inset-block-end"
                                            | "inset-inline-start"
                                            | "inset-inline-end"
                                            | "margin-block-start"
                                            | "margin-block-end"
                                            | "margin-inline-start"
                                            | "margin-inline-end"
                                            | "top"
                                            | "right"
                                            | "bottom"
                                            | "left"
                                            | "margin-top"
                                            | "margin-right"
                                            | "margin-bottom"
                                            | "margin-left"
                                            | "transform-origin"
                                    )
                            })
                            .collect()
                    };
                    assert_eq!(strip(got), strip(expected), "{n:?} {pseudo:?}");
                }
            }
            // (The `display: none` roots themselves are styled.)
            assert_eq!(hidden, 3 + 20 * 3);
        };
        check(&mut engine, &dom, false);
        check(&mut engine, &dom, true);
        let b = by_id(&dom, document, "b3");
        let got = |e: &mut Engine, dom: &Dom, name: &str, pseudo: Option<&str>| {
            e.computed_style_property(dom, document, b, pseudo, name, true)
        };
        assert_eq!(got(&mut engine, &dom, "--b", None).as_deref(), Some("two"));
        assert_eq!(got(&mut engine, &dom, "--a", None).as_deref(), Some("1px"));
        assert_eq!(
            got(&mut engine, &dom, "color", Some("before")).as_deref(),
            Some("rgb(4, 5, 6)")
        );
        assert_eq!(
            got(&mut engine, &dom, "width", None).as_deref(),
            Some("50%")
        );
        // Inherited from the hidden ancestor (2em of the group's 20px).
        let h = by_id(&dom, document, "h3");
        assert_eq!(
            engine
                .computed_style_property(&dom, document, h, None, "margin-left", true)
                .as_deref(),
            Some("40px")
        );
        // Changes reach them.
        let g = by_id(&dom, document, "g3");
        dom.set_attribute(g, "style", "font-size: 10px; --a: 3px");
        assert_eq!(
            engine
                .computed_style_property(&dom, document, h, None, "margin-left", true)
                .as_deref(),
            Some("20px")
        );
        assert_eq!(got(&mut engine, &dom, "--a", None).as_deref(), Some("3px"));
        dom.set_attribute(g, "style", "width: 50px");
        check(&mut engine, &dom, true);
    }

    #[test]
    fn used_sizes_come_from_the_first_block_box() {
        let (mut engine, dom, document) = engine_for(
            "<body style='margin: 8px'><div id=d style='padding: 10px; border: 5px solid'>\
             x</div><span id=s>y</span></body>",
        );
        let d = by_id(&dom, document, "d");
        let s = by_id(&dom, document, "s");
        let get = |e: &mut Engine, n: NodeId| {
            e.computed_style_property(&dom, document, n, None, "width", true)
        };
        assert_eq!(get(&mut engine, d).as_deref(), Some("754px"));
        // (Inline boxes: the computed value.)
        assert_eq!(get(&mut engine, s).as_deref(), Some("auto"));
    }
}
