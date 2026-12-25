//! SVG in the renderer, on top of `rustomium-svg`:
//!
//! - **SVG images** (`<img src=*.svg>`, CSS `url(*.svg)` backgrounds,
//!   masks and list images) are parsed once when decoded. Decoding yields
//!   a raster at the natural size (used for layout's natural size and as
//!   a fallback) and registers the parsed document under the raster's
//!   image id ([`register`]). Paint then asks for **vector** content:
//!   `<img>` is drawn from the SVG's display list at the concrete object
//!   size (crisp at any zoom or device scale, honouring the SVG's own
//!   `preserveAspectRatio`), and CSS images are re-rasterized for each
//!   tile size at the device scale (cached), since background tiling
//!   works on bitmaps.
//! - **Inline `<svg>`** roots are replaced boxes; `Provider` renders
//!   their content (with the document's computed styles, fonts and id
//!   map) as a vector display list into the content box.
//! - `<image>` elements inside SVG load `data:` URLs, and (inline SVG
//!   only) URLs fetched like CSS images (`image_hrefs`).

use std::cell::{Cell, OnceCell, RefCell};
use std::collections::{HashMap, VecDeque};
use std::rc::Rc;
use std::sync::{Arc, LazyLock, Mutex, PoisonError};

use rustomium_dom::{Dom, DomChange, Namespace, NodeId};
use rustomium_gfx::{DisplayList, Image, RgbaImage};
use rustomium_paint::ImageProvider;
use rustomium_style::ComputedStyles;
use rustomium_style::computed::{ComputedValues, ElementStyles, StyleLookup};
use rustomium_svg::{IdMap, ImageLoader, RenderOptions, SvgImage};
use rustomium_text::FontContext;

/// Most SVG documents kept for vector rendering.
const MAX_DOCUMENTS: usize = 512;
/// Most source bytes kept for vector rendering.
const MAX_DOCUMENT_BYTES: usize = 64 * 1024 * 1024;
/// Most re-rasterized CSS images (and `data:` images) cached.
const MAX_RASTERS: usize = 256;
/// Most pixels of cached rasters.
const MAX_RASTER_PIXELS: u64 = 64 * 1024 * 1024;

/// Whether `bytes` look like an SVG document.
pub fn sniff(bytes: &[u8]) -> bool {
    rustomium_svg::sniff(bytes)
}

/// The natural dimensions of an SVG image: its root's `width`, `height`
/// (absolute lengths only) and aspect ratio, each if given (CSS Images 3
/// §4.1: an SVG with only a `viewBox` has a natural aspect ratio but no
/// natural size).
pub fn natural_size(bytes: &[u8]) -> (Option<f32>, Option<f32>, Option<f32>) {
    if !sniff(bytes) {
        return (None, None, None);
    }
    match SvgImage::parse(bytes) {
        Some(svg) => {
            let n = svg.natural_size();
            (n.width, n.height, n.ratio)
        }
        None => (None, None, None),
    }
}

/// The natural aspect ratio of an SVG image that has a `viewBox` but no
/// `width`/`height` (no natural size), if that is the case.
pub fn ratio_only(bytes: &[u8]) -> Option<f32> {
    match natural_size(bytes) {
        (None, None, Some(r)) => Some(r),
        _ => None,
    }
}

/// Rasterizes an SVG document at its natural size (an image with only a
/// ratio at its `viewBox` size, else 300×150) at 1x.
pub fn rasterize(bytes: &[u8]) -> Option<RgbaImage> {
    let svg = SvgImage::parse(bytes)?;
    raster_of(&svg)
}

/// Rasterizes an SVG document to fit a `size`×`size` pixel square (keeping
/// its aspect ratio), e.g. a page icon.
pub fn rasterize_fit(bytes: &[u8], size: u32) -> Option<RgbaImage> {
    let svg = SvgImage::parse(bytes)?;
    let (w, h) = svg.raster_size();
    if !(w > 0.0 && h > 0.0) {
        return None;
    }
    let loader = DataUrls;
    let options = RenderOptions {
        images: Some(&loader),
        ..RenderOptions::default()
    };
    svg.rasterize(w, h, size as f32 / w.max(h), &options)
}

fn raster_of(svg: &SvgImage) -> Option<RgbaImage> {
    let (w, h) = svg.raster_size();
    // A natural size that rounds to nothing (an extreme ratio) paints
    // nothing, like an image that failed to load.
    if !(w >= 0.5 && h >= 0.5) {
        return None;
    }
    let (w, h) = (w.min(4096.0), h.min(4096.0));
    let loader = DataUrls;
    let options = RenderOptions {
        images: Some(&loader),
        ..RenderOptions::default()
    };
    // Pixel size = the (rounded up) natural size, so layout sees it.
    let pw = w.ceil();
    let ph = h.ceil();
    svg.rasterize(pw, ph, 1.0, &options)
}

/// Decodes an SVG image: the raster at its natural size (registered for
/// vector rendering, see [`vector_source`]) and its ratio when it has no
/// natural size.
pub fn decode(bytes: &[u8]) -> Option<(Image, Option<f32>)> {
    let svg = SvgImage::parse(bytes)?;
    let raster = raster_of(&svg)?;
    let n = svg.natural_size();
    let ratio = match (n.width, n.height, n.ratio) {
        (None, None, Some(r)) => Some(r),
        _ => None,
    };
    let image = Image::from_rgba(raster);
    register(&image, Arc::new(svg), bytes.len());
    Some((image, ratio))
}

struct Registry {
    docs: HashMap<u64, (Arc<SvgImage>, usize)>,
    order: VecDeque<u64>,
    bytes: usize,
    rasters: HashMap<RasterKey, Image>,
    raster_order: VecDeque<RasterKey>,
    raster_pixels: u64,
}

#[derive(Clone, PartialEq, Eq, Hash)]
enum RasterKey {
    /// A re-rasterized image: id and pixel size.
    Sized(u64, u32, u32),
    /// A decoded `data:` URL (hash of the URL).
    Data(u64),
}

static REGISTRY: LazyLock<Mutex<Registry>> = LazyLock::new(|| {
    Mutex::new(Registry {
        docs: HashMap::new(),
        order: VecDeque::new(),
        bytes: 0,
        rasters: HashMap::new(),
        raster_order: VecDeque::new(),
        raster_pixels: 0,
    })
});

fn registry() -> std::sync::MutexGuard<'static, Registry> {
    REGISTRY.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Remembers the SVG document an image was rasterized from.
pub fn register(image: &Image, svg: Arc<SvgImage>, source_len: usize) {
    let mut r = registry();
    if r.docs.contains_key(&image.id()) {
        return;
    }
    r.docs.insert(image.id(), (svg, source_len));
    r.order.push_back(image.id());
    r.bytes += source_len;
    while r.order.len() > MAX_DOCUMENTS || r.bytes > MAX_DOCUMENT_BYTES {
        let Some(old) = r.order.pop_front() else {
            break;
        };
        if let Some((_, len)) = r.docs.remove(&old) {
            r.bytes -= len;
        }
    }
}

/// The SVG document `image` was rasterized from, if it is one.
pub fn vector_source(image: &Image) -> Option<Arc<SvgImage>> {
    registry().docs.get(&image.id()).map(|(s, _)| s.clone())
}

fn cached_raster(key: &RasterKey) -> Option<Image> {
    registry().rasters.get(key).cloned()
}

fn cache_raster(key: RasterKey, image: Image) {
    let mut r = registry();
    let px = u64::from(image.width()) * u64::from(image.height());
    if r.rasters.insert(key.clone(), image).is_none() {
        r.raster_order.push_back(key);
        r.raster_pixels += px;
    }
    while r.raster_order.len() > MAX_RASTERS || r.raster_pixels > MAX_RASTER_PIXELS {
        let Some(old) = r.raster_order.pop_front() else {
            break;
        };
        if let Some(i) = r.rasters.remove(&old) {
            r.raster_pixels -= u64::from(i.width()) * u64::from(i.height());
        }
    }
}

fn hash(s: &str) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    s.hash(&mut h);
    h.finish()
}

/// Deepest nesting of `<foreignObject>` content (inline SVG in HTML in
/// SVG …).
const MAX_FOREIGN_DEPTH: u32 = 4;

/// Natural sizes of the replaced elements inside `<foreignObject>`: from
/// the images the paint provider holds.
struct ForeignSizes<'a>(&'a dyn ImageProvider);

impl rustomium_layout::IntrinsicSizes for ForeignSizes<'_> {
    fn intrinsic_size(&self, node: NodeId) -> Option<rustomium_layout::Size> {
        let i = self.0.image(node)?;
        Some(rustomium_layout::Size::new(
            i.width() as f32,
            i.height() as f32,
        ))
    }
}

/// `<foreignObject>` content of an SVG image: laid out with the image's
/// own document and styles. Images inside are not loaded (SVG images load
/// no resources): they draw nothing, not a placeholder.
pub struct ImageForeign<'a> {
    /// The image.
    pub svg: &'a SvgImage,
    /// Fonts for the content.
    pub fonts: &'a RefCell<FontContext>,
}

impl std::fmt::Debug for ImageForeign<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ImageForeign").finish_non_exhaustive()
    }
}

impl rustomium_svg::ForeignObjects for ImageForeign<'_> {
    fn paint(&self, node: NodeId, width: f32, height: f32) -> Option<Arc<DisplayList>> {
        let tree = {
            let mut fonts = self.fonts.try_borrow_mut().ok()?;
            rustomium_layout::layout_with_options(
                self.svg.dom(),
                node,
                self.svg.styles(),
                &mut fonts,
                rustomium_layout::LayoutOptions {
                    viewport: rustomium_layout::Size::new(width, height),
                    intrinsic_sizes: None,
                },
            )
        };
        Some(Arc::new(rustomium_paint::paint_with_options(
            &tree,
            rustomium_paint::PaintOptions {
                images: Some(&NoImages),
                // (Drawn into another list at any scale: whole CSS px.)
                ..Default::default()
            },
        )))
    }
}

/// Replaced elements of SVG image content: transparent.
struct NoImages;

impl ImageProvider for NoImages {
    fn image(&self, _node: NodeId) -> Option<Image> {
        static CLEAR: LazyLock<Image> = LazyLock::new(|| Image::from_rgba(RgbaImage::new(1, 1)));
        Some(CLEAR.clone())
    }
}

impl rustomium_svg::ForeignObjects for Provider<'_> {
    fn paint(&self, node: NodeId, width: f32, height: f32) -> Option<Arc<DisplayList>> {
        let styles = self.styles?;
        let depth = self.foreign_depth.get();
        if depth >= MAX_FOREIGN_DEPTH {
            return None;
        }
        let sizes = ForeignSizes(self.base);
        let tree = {
            let mut fonts = self.fonts.try_borrow_mut().ok()?;
            rustomium_layout::layout_with_options(
                self.dom,
                node,
                styles,
                &mut fonts,
                rustomium_layout::LayoutOptions {
                    viewport: rustomium_layout::Size::new(width, height),
                    intrinsic_sizes: Some(&sizes),
                },
            )
        };
        self.foreign_depth.set(depth + 1);
        let list = rustomium_paint::paint_with_options(
            &tree,
            rustomium_paint::PaintOptions {
                images: Some(self),
                // (Drawn into another list at any scale: whole CSS px.)
                ..Default::default()
            },
        );
        self.foreign_depth.set(depth);
        Some(Arc::new(list))
    }
}

/// Most filtered HTML elements whose result is kept (repaints of an
/// unchanged element reuse it). A page that shows more than this filters
/// every one of them again in each frame (the oldest result is always the
/// next one needed), so it is well above what pages show: news sites have
/// a `filter` on each of a hundred pictures. The pixels are limited by
/// [`MAX_FILTER_CACHE_BYTES`].
const MAX_FILTER_CACHE: usize = 1024;
/// Most bytes of filter result pixels kept in all (results are images of
/// up to twice the viewport each).
const MAX_FILTER_CACHE_BYTES: usize = 64 << 20;
/// The largest part of what is filtered that is filtered again alone when
/// it changed (it is little next to the whole then, and made every frame).
const MAX_REFILTERED_PART: f32 = 0.25;

/// Bytes of the images (pixels) `list` draws, nested lists included.
fn image_bytes(list: &DisplayList) -> usize {
    list.items()
        .iter()
        .map(|item| match item {
            rustomium_gfx::DisplayItem::Image { image, .. } => {
                image.width() as usize * image.height() as usize * 4
            }
            rustomium_gfx::DisplayItem::List(l) => image_bytes(l),
            _ => 0,
        })
        .sum()
}

/// A filtered HTML element's result and what it was made from.
struct FilterEntry {
    node: NodeId,
    version: u64,
    scale: f32,
    border_box: rustomium_gfx::Rect,
    transform: rustomium_gfx::Affine,
    /// The visible area, when the result depends on it.
    viewport: Option<rustomium_gfx::Rect>,
    filters: Arc<[rustomium_style::svg::FilterFunction]>,
    content: DisplayList,
    output: DisplayList,
    /// The content after small changes, and its result (made from
    /// `output`, see [`Provider::refilter_part`]).
    patched: Option<(DisplayList, DisplayList)>,
    /// [`image_bytes`] of `output`.
    bytes: usize,
}

fn filter_cache() -> std::sync::MutexGuard<'static, VecDeque<FilterEntry>> {
    static CACHE: Mutex<VecDeque<FilterEntry>> = Mutex::new(VecDeque::new());
    CACHE.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Empties the cache of filter results.
#[cfg(test)]
pub(crate) fn forget_filter_results() {
    filter_cache().clear();
}

/// Held by tests that count on the cache of filter results (tests run at
/// the same time share it).
#[cfg(test)]
pub(crate) fn lock_filter_results() -> std::sync::MutexGuard<'static, ()> {
    static LOCK: Mutex<()> = Mutex::new(());
    LOCK.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Loads `data:` URL images for `<image>` elements.
struct DataUrls;

fn data_image(href: &str) -> Option<Image> {
    let href = href.trim();
    if !href.starts_with("data:") {
        return None;
    }
    let key = RasterKey::Data(hash(href));
    if let Some(i) = cached_raster(&key) {
        return Some(i);
    }
    let url = rustomium_url::Url::parse(href).ok()?;
    let data = rustomium_net::data_url::process(&url)?;
    // Nested SVG images are rasterized (not followed as vectors).
    let decoded = crate::image_decode::decode(&data.body).ok()?;
    let image = Image::from_rgba(decoded);
    cache_raster(key, image.clone());
    Some(image)
}

impl ImageLoader for DataUrls {
    fn image(&self, href: &str) -> Option<Image> {
        data_image(href)
    }
}

/// `<image>` sources of inline SVG: `data:` URLs, else images fetched
/// like CSS images (by the URL as written).
struct InlineImages<'a> {
    css_images: &'a HashMap<Arc<str>, Image>,
}

impl ImageLoader for InlineImages<'_> {
    fn image(&self, href: &str) -> Option<Image> {
        data_image(href).or_else(|| self.css_images.get(href.trim()).cloned())
    }
}

/// The characters of the text element scripts asked about last (see
/// [`rustomium_svg::TextCache`]), and those of its last part as scripts
/// see them.
#[derive(Debug, Default)]
pub(crate) struct TextCache {
    texts: rustomium_svg::TextCache,
    part: Option<(
        Rc<rustomium_svg::TextGeometry>,
        Rc<rustomium_script::SvgTextGeometry>,
    )>,
}

/// Where `node` is in the inline `<svg>` `root`, whose content box is
/// `content` in the document, under `transform`.
#[allow(clippy::too_many_arguments)]
pub(crate) fn element_geometry(
    dom: &Dom,
    document: NodeId,
    root: NodeId,
    node: NodeId,
    styles: &ComputedStyles,
    fonts: &Rc<RefCell<FontContext>>,
    content: rustomium_layout::Rect,
    transform: Option<[f32; 6]>,
    cache: &mut TextCache,
) -> Option<rustomium_script::SvgGeometry> {
    use rustomium_gfx::Affine;
    let ids = IdMap::lazy(document);
    let options = RenderOptions {
        fonts: Some(&**fonts),
        ..RenderOptions::default()
    };
    let g = rustomium_svg::element_geometry(
        dom,
        root,
        styles,
        &ids,
        content.width,
        content.height,
        &options,
        node,
        &mut cache.texts,
    )?;
    let outer = transform.map_or(Affine::IDENTITY, |m| Affine(m.map(f64::from)));
    let to_document = outer * Affine::translate(content.x, content.y) * g.to_root;
    let f = f64::from;
    let zoom = primary(styles, node).map_or(1.0, |s| f(s.effective_zoom));
    // The geometry properties of these are computed with the zoom.
    let zoomed = zoom > 0.0
        && dom.element(node).is_some_and(|e| {
            matches!(
                &*e.local_name,
                "rect" | "circle" | "ellipse" | "image" | "foreignObject"
            )
        });
    let unzoom = if zoomed { zoom } else { 1.0 };
    Some(rustomium_script::SvgGeometry {
        bbox: g
            .bbox
            .map(|b| [f(b.x0), f(b.y0), f(b.width()), f(b.height())].map(|v| v / unzoom)),
        zoom,
        to_viewport: g.to_viewport.0,
        to_document: to_document.0,
        rendered: g.rendered,
        text: g.text.map(|t| {
            if let Some((from, part)) = &cache.part
                && Rc::ptr_eq(from, &t)
            {
                return part.clone();
            }
            let part = Rc::new(script_text(&t));
            cache.part = Some((t, part.clone()));
            part
        }),
    })
}

/// The characters of a text, as scripts see them.
fn script_text(t: &rustomium_svg::TextGeometry) -> rustomium_script::SvgTextGeometry {
    let f = f64::from;
    rustomium_script::SvgTextGeometry {
        length: f(t.length),
        chars: t
            .chars
            .iter()
            .map(|c| {
                let e = c.extent;
                [
                    f(c.start.x),
                    f(c.start.y),
                    f(c.end.x),
                    f(c.end.y),
                    f(e.width()),
                    f(e.y0) - f(c.start.y),
                    f(e.height()),
                    f(c.rotation),
                    f(c.advance),
                ]
            })
            .collect(),
    }
}

/// The `href`s of `<image>` elements in inline SVG that need fetching
/// (not `data:` URLs), to load with the CSS image loader.
pub(crate) fn image_hrefs(dom: &Dom, document: NodeId) -> Vec<Arc<str>> {
    let mut out: Vec<Arc<str>> = Vec::new();
    for n in dom.descendants(document) {
        let Some(e) = dom.element(n) else { continue };
        if e.namespace != Some(Namespace::Svg) || &*e.local_name != "image" {
            continue;
        }
        let href = e
            .attribute_ns(None, "href")
            .or_else(|| e.attribute_ns(Some(&Namespace::XLink), "href"))
            .map(str::trim);
        if let Some(h) = href
            && !h.is_empty()
            && !h.starts_with("data:")
            && !out.iter().any(|o| &**o == h)
        {
            out.push(h.into());
        }
        if out.len() >= 256 {
            break;
        }
    }
    out
}

/// The last [`image_hrefs`] of a document: (document, DOM version, hrefs).
pub(crate) type SvgImageHrefs = Option<(NodeId, u64, Vec<Arc<str>>)>;

/// [`image_hrefs`], kept in `cache` while the DOM changes since cannot
/// change them ([`crate::layout_reuse::svg_images_may_change`]): every
/// layout asks, and a walk of the whole document after each small forced
/// layout added up.
pub(crate) fn image_hrefs_cached(
    cache: &mut SvgImageHrefs,
    dom: &Dom,
    document: NodeId,
) -> Vec<Arc<str>> {
    if let Some((d, version, hrefs)) = cache.as_mut()
        && *d == document
        && !crate::layout_reuse::svg_images_may_change(dom, *version)
    {
        // (Checked up to now: the next check reads the newer changes only.)
        *version = dom.version();
        return hrefs.clone();
    }
    let hrefs = image_hrefs(dom, document);
    *cache = Some((document, dom.version(), hrefs.clone()));
    hrefs
}

/// Vector content of inline `<svg>` elements and SVG images kept between
/// paints of a document: it is rendered again only when something it was
/// rendered from changed (a page repaints for every small change, and has
/// icons by the hundred). A list kept is the same allocation at every
/// paint, which is how [`rustomium_paint::PaintCache`] knows it.
#[derive(Debug, Default)]
pub(crate) struct VectorCache {
    inline: HashMap<NodeId, InlineVector>,
    images: HashMap<(u64, u32, u32), ImageVector>,
    /// The DOM version up to which changes were looked at.
    version: u64,
    /// What else all of it was made for (see [`VectorCache::begin`]).
    made_for: Option<(NodeId, u64, u32)>,
    /// Paints so far (what a paint does not ask for is dropped after the
    /// next).
    generation: u64,
}

#[derive(Debug)]
struct InlineVector {
    size: (u32, u32),
    /// The elements whose styles were read, with their values.
    styles: Vec<(NodeId, Option<Arc<ComputedValues>>)>,
    /// The ids looked up, with the elements they named.
    ids: Vec<rustomium_svg::IdAnswer>,
    list: Arc<DisplayList>,
    used: u64,
}

#[derive(Debug)]
struct ImageVector {
    list: Arc<DisplayList>,
    used: u64,
}

impl VectorCache {
    /// Starts a paint of `document` with fonts of `fonts` (a number that
    /// changes when they may have) at `scale`: forgets what cannot be
    /// used any more.
    pub(crate) fn begin(&mut self, dom: &Dom, document: NodeId, fonts: u64, scale: f32) {
        let made_for = Some((document, fonts, scale.to_bits()));
        if self.made_for != made_for {
            self.made_for = made_for;
            self.inline.clear();
            self.images.clear();
        }
        if !self.inline.is_empty() {
            match changed_svgs(dom, self.version) {
                None => self.inline.clear(),
                Some(changed) if changed.is_empty() => {}
                // (One that refers to no id is drawn from its own content.)
                Some(changed) => self
                    .inline
                    .retain(|n, v| v.ids.is_empty() && !changed.contains(n)),
            }
        }
        self.version = dom.version();
        self.generation += 1;
        let last = self.generation - 1;
        self.inline.retain(|_, v| v.used >= last);
        self.images.retain(|_, v| v.used >= last);
    }
}

/// The outermost `<svg>` elements whose content the DOM changes since
/// `since` may have changed (`None`: unknown).
fn changed_svgs(dom: &Dom, since: u64) -> Option<Vec<NodeId>> {
    let is_svg = |n: NodeId| {
        dom.element(n)
            .is_some_and(|e| e.namespace == Some(Namespace::Svg))
    };
    let parent = |n: NodeId| dom.parent(n).filter(|&p| dom.contains(p));
    let mut out: Vec<NodeId> = Vec::new();
    for &(_, c) in dom.changes_since(since)? {
        // (The node changed, or one of its children: a text's parent is
        // what draws it. An `<svg>` put into HTML is new, or was moved as
        // it was.)
        let n = match c {
            DomChange::Data(n) | DomChange::Children(n) | DomChange::Inserted(n) => n,
            DomChange::Removed { parent, .. } => parent,
        };
        if !dom.contains(n) {
            continue;
        }
        let Some(mut n) = Some(n)
            .filter(|&n| is_svg(n))
            .or_else(|| parent(n).filter(|&p| is_svg(p)))
        else {
            continue;
        };
        while let Some(p) = parent(n).filter(|&p| is_svg(p)) {
            n = p;
        }
        if !out.contains(&n) {
            out.push(n);
        }
        if out.len() > 64 {
            return None;
        }
    }
    Some(out)
}

/// The document's styles, recording which were read.
struct ReadStyles<'a> {
    styles: &'a ComputedStyles,
    read: RefCell<Vec<(NodeId, Option<Arc<ComputedValues>>)>>,
}

fn primary(styles: &ComputedStyles, node: NodeId) -> Option<&Arc<ComputedValues>> {
    styles.element_styles(node).map(|s| &s.primary)
}

impl StyleLookup for ReadStyles<'_> {
    fn element_styles(&self, element: NodeId) -> Option<&ElementStyles> {
        let s = self.styles.element_styles(element);
        self.read
            .borrow_mut()
            .push((element, s.map(|s| s.primary.clone())));
        s
    }
}

/// [`InlineImages`] and `<foreignObject>` content, noting that they were
/// asked for: what is drawn with them is not kept.
struct Unkept<'a, T> {
    inner: &'a T,
    asked: &'a Cell<bool>,
}

impl<T: ImageLoader> ImageLoader for Unkept<'_, T> {
    fn image(&self, href: &str) -> Option<Image> {
        self.asked.set(true);
        self.inner.image(href)
    }
}

impl<T: rustomium_svg::ForeignObjects> rustomium_svg::ForeignObjects for Unkept<'_, T> {
    fn paint(&self, node: NodeId, width: f32, height: f32) -> Option<Arc<DisplayList>> {
        self.asked.set(true);
        self.inner.paint(node, width, height)
    }
}

/// The paint-time image provider: wraps the engine's raster images and
/// adds vector content for inline `<svg>` and SVG images.
pub(crate) struct Provider<'a> {
    pub(crate) base: &'a dyn ImageProvider,
    pub(crate) dom: &'a Dom,
    pub(crate) document: NodeId,
    pub(crate) styles: Option<&'a ComputedStyles>,
    pub(crate) fonts: &'a Rc<RefCell<FontContext>>,
    pub(crate) css_images: &'a HashMap<Arc<str>, Image>,
    /// Device pixels per CSS px.
    pub(crate) scale: f32,
    ids: OnceCell<IdMap>,
    /// Nesting of `<foreignObject>` content being laid out.
    foreign_depth: std::cell::Cell<u32>,
    /// The PDF viewer of a document built from a PDF (draws its page
    /// boxes, see [`crate::pdf`]).
    pdf: Option<&'a crate::pdf::PdfView>,
    /// Vector content kept between paints.
    vectors: Option<&'a RefCell<VectorCache>>,
}

impl<'a> Provider<'a> {
    pub(crate) fn new(
        base: &'a dyn ImageProvider,
        dom: &'a Dom,
        document: NodeId,
        styles: Option<&'a ComputedStyles>,
        fonts: &'a Rc<RefCell<FontContext>>,
        css_images: &'a HashMap<Arc<str>, Image>,
        scale: f32,
    ) -> Self {
        Provider {
            base,
            dom,
            document,
            styles,
            fonts,
            css_images,
            scale,
            ids: OnceCell::new(),
            foreign_depth: std::cell::Cell::new(0),
            pdf: None,
            vectors: None,
        }
    }

    /// Keeps vector content in `vectors` (which [`VectorCache::begin`]
    /// prepared for this paint).
    pub(crate) fn with_vectors(mut self, vectors: &'a RefCell<VectorCache>) -> Self {
        self.vectors = Some(vectors);
        self
    }

    /// The content kept for inline `<svg>` `node`, if rendering it would
    /// give the same.
    fn kept_inline(&self, node: NodeId, size: (u32, u32)) -> Option<Arc<DisplayList>> {
        let styles = self.styles?;
        let mut cache = self.vectors?.try_borrow_mut().ok()?;
        let generation = cache.generation;
        let v = cache.inline.get_mut(&node)?;
        let same_style =
            |(n, old): &(NodeId, Option<Arc<ComputedValues>>)| match (old, primary(styles, *n)) {
                (Some(a), Some(b)) => Arc::ptr_eq(a, b) || **a == **b,
                (None, None) => true,
                _ => false,
            };
        let holds = v.size == size
            && v.styles.iter().all(same_style)
            && (v.ids.is_empty() || {
                let ids = self.ids.get_or_init(|| IdMap::lazy(self.document));
                v.ids.iter().all(|(id, n)| ids.get(self.dom, id) == *n)
            });
        if !holds {
            return None;
        }
        v.used = generation;
        Some(v.list.clone())
    }

    /// Renders inline `<svg>` `node`, keeping the result if it can be.
    fn render_inline(&self, node: NodeId, width: f32, height: f32) -> Option<Arc<DisplayList>> {
        let styles = ReadStyles {
            styles: self.styles?,
            read: RefCell::default(),
        };
        let ids = IdMap::recording(self.document);
        let loader = InlineImages {
            css_images: self.css_images,
        };
        let asked = Cell::new(false);
        let options = RenderOptions {
            fonts: Some(&**self.fonts),
            images: Some(&Unkept {
                inner: &loader,
                asked: &asked,
            }),
            foreign: Some(&Unkept {
                inner: self,
                asked: &asked,
            }),
            document_url: None,
            raster_scale: self.scale,
        };
        let list =
            rustomium_svg::render_inline(self.dom, node, &styles, &ids, width, height, &options);
        let list = Arc::new(list);
        if !asked.get()
            && let Some(mut cache) = self.vectors.and_then(|v| v.try_borrow_mut().ok())
        {
            let used = cache.generation;
            cache.inline.insert(
                node,
                InlineVector {
                    size: (width.to_bits(), height.to_bits()),
                    styles: styles.read.into_inner(),
                    ids: ids.into_asked(),
                    list: list.clone(),
                    used,
                },
            );
        }
        Some(list)
    }

    /// Draws the page boxes of the PDF viewer `pdf` (only for documents
    /// the renderer built from a PDF).
    pub(crate) fn with_pdf(mut self, pdf: Option<&'a crate::pdf::PdfView>) -> Self {
        self.pdf = pdf;
        self
    }

    fn is_inline_svg(&self, node: NodeId) -> bool {
        self.dom
            .element(node)
            .is_some_and(|e| e.namespace == Some(Namespace::Svg) && &*e.local_name == "svg")
    }
}

impl ImageProvider for Provider<'_> {
    fn image(&self, node: NodeId) -> Option<Image> {
        self.base.image(node)
    }

    fn video(&self, node: NodeId) -> Option<rustomium_paint::VideoPaint> {
        crate::forms::video_paint(self.dom, node).or_else(|| self.base.video(node))
    }

    fn css_image(&self, url: &str) -> Option<Image> {
        self.base.css_image(url)
    }

    fn vector_image(&self, node: NodeId, width: f32, height: f32) -> Option<Arc<DisplayList>> {
        if let Some(pdf) = self.pdf
            && self.dom.node_document(node) == self.document
            && let Some(page) = crate::pdf::page_of(self.dom, node)
        {
            return pdf.page_content(page, width, height, self.scale);
        }
        if self.is_inline_svg(node) {
            return self
                .kept_inline(node, (width.to_bits(), height.to_bits()))
                .or_else(|| self.render_inline(node, width, height));
        }
        let image = self.base.image(node)?;
        let key = (image.id(), width.to_bits(), height.to_bits());
        if let Some(mut cache) = self.vectors.and_then(|v| v.try_borrow_mut().ok()) {
            let used = cache.generation;
            if let Some(v) = cache.images.get_mut(&key) {
                v.used = used;
                return Some(v.list.clone());
            }
        }
        let svg = vector_source(&image)?;
        let loader = DataUrls;
        let foreign = ImageForeign {
            svg: &svg,
            fonts: self.fonts,
        };
        let options = RenderOptions {
            fonts: Some(&**self.fonts),
            images: Some(&loader),
            foreign: Some(&foreign),
            document_url: None,
            raster_scale: self.scale,
        };
        let list = Arc::new(svg.render(width, height, &options));
        if let Some(mut cache) = self.vectors.and_then(|v| v.try_borrow_mut().ok()) {
            let used = cache.generation;
            let list = list.clone();
            cache.images.insert(key, ImageVector { list, used });
        }
        Some(list)
    }

    fn filter(
        &self,
        node: NodeId,
        content: &DisplayList,
        border_box: rustomium_gfx::Rect,
        transform: rustomium_gfx::Affine,
        viewport: rustomium_gfx::Rect,
    ) -> Option<DisplayList> {
        let styles = self.styles?;
        let filters = rustomium_style::computed::StyleLookup::element_styles(styles, node)?
            .primary
            .svg
            .filter
            .clone()?;
        self.run_filter(
            node, filters, false, content, border_box, transform, viewport,
        )
    }

    fn backdrop_filter(
        &self,
        node: NodeId,
        backdrop: &DisplayList,
        border_box: rustomium_gfx::Rect,
        transform: rustomium_gfx::Affine,
        viewport: rustomium_gfx::Rect,
    ) -> Option<DisplayList> {
        let styles = self.styles?;
        let filters = rustomium_style::computed::StyleLookup::element_styles(styles, node)?
            .primary
            .compositing
            .backdrop_filter
            .clone()?;
        self.run_filter(
            node, filters, true, backdrop, border_box, transform, viewport,
        )
    }

    fn css_image_sized(&self, url: &str, width: f32, height: f32) -> Option<Image> {
        let image = self.base.css_image(url)?;
        let svg = vector_source(&image)?;
        let scale = if self.scale > 0.0 { self.scale } else { 1.0 };
        let pw = (width * scale).ceil();
        let ph = (height * scale).ceil();
        if !(pw >= 1.0 && ph >= 1.0 && pw.is_finite() && ph.is_finite()) {
            return None;
        }
        let key = RasterKey::Sized(image.id(), pw as u32, ph as u32);
        if let Some(i) = cached_raster(&key) {
            return Some(i);
        }
        let loader = DataUrls;
        let options = RenderOptions {
            images: Some(&loader),
            raster_scale: scale,
            ..RenderOptions::default()
        };
        // Rendered at the tile size in CSS px, rasterized at the scale.
        let raster = svg.rasterize(pw / scale, ph / scale, scale, &options)?;
        let out = Image::from_rgba(raster);
        cache_raster(key, out.clone());
        Some(out)
    }
}

impl Provider<'_> {
    /// `content` run through `filters` (`node`'s `filter`, or its
    /// `backdrop-filter`), through the cache of filter results.
    #[allow(clippy::too_many_arguments)]
    fn run_filter(
        &self,
        node: NodeId,
        filters: Arc<[rustomium_style::svg::FilterFunction]>,
        backdrop: bool,
        content: &DisplayList,
        border_box: rustomium_gfx::Rect,
        transform: rustomium_gfx::Affine,
        viewport: rustomium_gfx::Rect,
    ) -> Option<DisplayList> {
        let styles = self.styles?;
        // Only `url()` filters read the document (their `<filter>`
        // elements); a result of filter functions depends on the content
        // alone, which is compared, so DOM changes elsewhere on the page
        // keep it.
        let version = if filters
            .iter()
            .any(|f| matches!(f, rustomium_style::svg::FilterFunction::Url(_)))
        {
            self.dom.version()
        } else {
            0
        };
        {
            let mut cache = filter_cache();
            if let Some(i) = cache.iter().position(|e| {
                e.node == node
                    && e.version == version
                    && e.scale == self.scale
                    && e.border_box == border_box
                    && e.transform == transform
                    && e.viewport.is_none_or(|v| v == viewport)
                    && *e.filters == *filters
                    && e.content.same_as(content)
            }) {
                // Most recently used last.
                let hit = cache.remove(i)?;
                let out = hit.output.clone();
                cache.push_back(hit);
                return Some(out);
            }
        }
        let ids = self.ids.get_or_init(|| IdMap::lazy(self.document));
        let loader = InlineImages {
            css_images: self.css_images,
        };
        let options = RenderOptions {
            fonts: Some(&**self.fonts),
            images: Some(&loader),
            foreign: Some(self),
            document_url: None,
            raster_scale: self.scale,
        };
        if let Some(out) = self.refilter_part(
            node, &filters, backdrop, content, border_box, transform, viewport, ids, &options,
        ) {
            return Some(out);
        }
        let out = if backdrop {
            rustomium_svg::filter_html_with(
                self.dom,
                node,
                styles,
                ids,
                &filters,
                content,
                border_box,
                transform,
                Some(viewport),
                true,
                None,
                &options,
            )?
        } else {
            rustomium_svg::filter_html(
                self.dom,
                node,
                styles,
                ids,
                content,
                border_box,
                transform,
                Some(viewport),
                &options,
            )?
        };
        let (out, limited) = out;
        let bytes = image_bytes(&out);
        let mut cache = filter_cache();
        // (The same element's older results first: a changing backdrop
        // makes a new one every frame.)
        cache.retain(|e| !(e.node == node && e.border_box == border_box && *e.filters == *filters));
        let mut total: usize = cache.iter().map(|e| e.bytes).sum();
        while !cache.is_empty()
            && (cache.len() >= MAX_FILTER_CACHE || total + bytes > MAX_FILTER_CACHE_BYTES)
        {
            if let Some(e) = cache.pop_front() {
                total -= e.bytes;
            }
        }
        cache.push_back(FilterEntry {
            node,
            version,
            scale: self.scale,
            border_box,
            transform,
            viewport: limited.then_some(viewport),
            filters,
            content: content.clone(),
            output: out.clone(),
            patched: None,
            bytes,
        });
        Some(out)
    }

    /// The filter's result for `content` made from the cached one of the
    /// same element, when only a small part of the content changed since (an
    /// animation under a dialog's blurred, page-sized overlay, or inside a
    /// large element with a shadow): the cached result, with that part
    /// filtered again over it. `None` when everything has to be filtered.
    #[allow(clippy::too_many_arguments)]
    fn refilter_part(
        &self,
        node: NodeId,
        filters: &Arc<[rustomium_style::svg::FilterFunction]>,
        backdrop: bool,
        content: &DisplayList,
        border_box: rustomium_gfx::Rect,
        transform: rustomium_gfx::Affine,
        viewport: rustomium_gfx::Rect,
        ids: &IdMap,
        options: &RenderOptions<'_>,
    ) -> Option<DisplayList> {
        use rustomium_gfx::{Difference, Rect};
        let reach = rustomium_svg::partial_filter_reach(
            filters, border_box, transform, self.scale, backdrop,
        )?;
        let is_base = |e: &FilterEntry| {
            e.node == node
                && e.version == 0
                && e.scale == self.scale
                && e.border_box == border_box
                && e.transform == transform
                && e.viewport.is_none()
                && *e.filters == **filters
        };
        let (base, old) = {
            let mut cache = filter_cache();
            let i = cache.iter().position(is_base)?;
            // Most recently used last.
            let e = cache.remove(i)?;
            let found = (e.output.clone(), e.content.clone());
            let patched = e
                .patched
                .as_ref()
                .filter(|(c, _)| c.same_as(content))
                .map(|(_, out)| out.clone());
            cache.push_back(e);
            if patched.is_some() {
                return patched;
            }
            found
        };
        let inflate = |r: Rect, by: f32| Rect::new(r.x0 - by, r.y0 - by, r.x1 + by, r.y1 + by);
        // Where the content matters, and where it is filtered now. (An
        // element's own content may be anywhere.)
        const EVERYWHERE: Rect = Rect::new(-1e7, -1e7, 1e7, 1e7);
        let (read, whole) = if backdrop {
            let r = inflate(border_box, reach);
            (r, r)
        } else {
            (EVERYWHERE, rustomium_svg::list_bounds(&base)?)
        };
        let changed = match rustomium_gfx::difference(&old, content, read) {
            Difference::Anywhere => return None,
            Difference::Within(r) if r.is_empty() => return Some(base),
            Difference::Within(r) => r,
        };
        // The changed output, on whole device pixels (one more for
        // antialiased edges).
        let [a, _, _, d, e, f] = transform.0.map(|v| v * f64::from(self.scale));
        let axis = |lo: f32, hi: f32, k: f64, o: f64| {
            let (p, q) = (f64::from(lo) * k + o, f64::from(hi) * k + o);
            let (p, q) = (p.min(q).floor() - 1.0, p.max(q).ceil() + 1.0);
            let (p, q) = ((p - o) / k, (q - o) / k);
            (p.min(q) as f32, p.max(q) as f32)
        };
        let mut parts: Vec<Rect> = Vec::new();
        for r in changed {
            let r = inflate(r, reach);
            let (x0, x1) = axis(r.x0, r.x1, a, e);
            let (y0, y1) = axis(r.y0, r.y1, d, f);
            let mut part = Rect::new(x0, y0, x1, y1);
            // Parts that touch become one.
            while let Some(i) = parts.iter().position(|p| {
                p.x0 <= part.x1 && part.x0 <= p.x1 && p.y0 <= part.y1 && part.y0 <= p.y1
            }) {
                let p = parts.swap_remove(i);
                part = Rect::new(
                    part.x0.min(p.x0),
                    part.y0.min(p.y0),
                    part.x1.max(p.x1),
                    part.y1.max(p.y1),
                );
            }
            parts.push(part);
        }
        let area = |r: Rect| r.width() * r.height();
        // (The pixels filtered: what the parts read around them, too.)
        let filtered: f32 = parts.iter().map(|&p| area(inflate(p, reach))).sum();
        if filtered.is_nan() || filtered > area(whole) * MAX_REFILTERED_PART {
            return None;
        }
        // The old result around the parts, the new ones in them.
        let mut around = rustomium_gfx::Path::rect(inflate(whole, 2.0));
        for part in &parts {
            around.extend(&rustomium_gfx::Path::rect(*part));
        }
        let mut out = DisplayList::new();
        out.push_clip_with_rule(
            rustomium_gfx::Shape::Path(around),
            rustomium_gfx::FillRule::EvenOdd,
        );
        out.append(&base);
        out.pop();
        for part in parts {
            let (patch, limited) = rustomium_svg::filter_html_with(
                self.dom,
                node,
                self.styles?,
                ids,
                filters,
                content,
                border_box,
                transform,
                Some(viewport),
                backdrop,
                Some(part),
                options,
            )?;
            if limited {
                return None;
            }
            out.push_clip(rustomium_gfx::Shape::Rect(part));
            out.append(&patch);
            out.pop();
        }
        if let Some(e) = filter_cache().iter_mut().find(|e| is_base(e)) {
            e.patched = Some((content.clone(), out.clone()));
        }
        Some(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rasterizes_a_simple_icon() {
        let svg = br##"<svg xmlns="http://www.w3.org/2000/svg" width="20" height="10" viewBox="0 0 40 20">
            <rect width="20" height="20" fill="#f00"/>
            <circle cx="30" cy="10" r="8" style="fill: blue"/>
            <path d="M0 0" fill="none" stroke="lime"/>
        </svg>"##;
        assert!(sniff(svg));
        let img = rasterize(svg).expect("rasterized");
        assert_eq!((img.width, img.height), (20, 10));
        assert_eq!(img.pixel(4, 5), [255, 0, 0, 255]);
        assert_eq!(img.pixel(15, 5)[2], 255);
        assert_eq!(img.pixel(10, 0)[3], 0);
        assert!(rasterize(b"<html></html>").is_none());
        assert!(!sniff(b"\x89PNG"));
    }

    #[test]
    fn natural_dimensions() {
        let ratio = br#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 40 20"/>"#;
        assert_eq!(natural_size(ratio), (None, None, Some(2.0)));
        assert_eq!(ratio_only(ratio), Some(2.0));
        let sized = br#"<svg xmlns="http://www.w3.org/2000/svg" width="10" viewBox="0 0 40 20"/>"#;
        assert_eq!(natural_size(sized), (Some(10.0), None, Some(2.0)));
        assert_eq!(ratio_only(sized), None);
        let pct = br#"<svg xmlns="http://www.w3.org/2000/svg" width="100%" viewBox="0 0 1 4"/>"#;
        assert_eq!(ratio_only(pct), Some(0.25));
        assert_eq!(ratio_only(b"not svg"), None);
    }

    #[test]
    fn decoded_images_keep_their_vector_source() {
        let svg = br#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 4 2"><rect width="4" height="2"/></svg>"#;
        let (image, ratio) = decode(svg).expect("decoded");
        assert_eq!(ratio, Some(2.0));
        assert!(vector_source(&image).is_some());
        assert!(vector_source(&Image::from_rgba(RgbaImage::new(1, 1))).is_none());
        // `data:` images inside SVG images.
        let png = {
            let mut i = RgbaImage::new(2, 2);
            i.data.fill(255);
            i.to_png().expect("png")
        };
        let b64 = base64(&png);
        let svg = format!(
            r#"<svg xmlns="http://www.w3.org/2000/svg" width="4" height="4"><image width="4" height="4" href="data:image/png;base64,{b64}"/></svg>"#
        );
        let img = rasterize(svg.as_bytes()).expect("rasterized");
        assert_eq!(img.pixel(2, 2), [255, 255, 255, 255]);
    }

    fn base64(data: &[u8]) -> String {
        const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
        let mut out = String::new();
        for c in data.chunks(3) {
            let b = [c[0], *c.get(1).unwrap_or(&0), *c.get(2).unwrap_or(&0)];
            let n = (u32::from(b[0]) << 16) | (u32::from(b[1]) << 8) | u32::from(b[2]);
            for i in 0..4 {
                if i <= c.len() {
                    out.push(T[((n >> (18 - 6 * i)) & 63) as usize] as char);
                } else {
                    out.push('=');
                }
            }
        }
        out
    }
}
