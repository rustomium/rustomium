//! SVG rendering: inline `<svg>` in HTML documents and standalone SVG
//! images, rendered to **vector** [`rustomium_gfx::DisplayList`]s (crisp
//! at any device scale).
//!
//! The model is built from a DOM subtree plus computed styles (the same
//! [`StyleLookup`] layout uses), so author CSS applies to SVG content
//! (`.octicon { fill: currentColor }`). SVG presentation attributes reach
//! the cascade as presentational hints (`rustomium_style::svg`).
//!
//! - [`render_inline`] renders an inline `<svg>` root into a box of a given
//!   size (the replaced element's content box).
//! - [`SvgImage`] parses SVG bytes (`<img src=*.svg>`, CSS `url(*.svg)`),
//!   resolves its styles (including `<style>` sheets) and renders it at any
//!   concrete size, as vectors or rasterized.
//! - [`natural_dimensions`] gives the natural width, height and ratio of an
//!   `<svg>` root (CSS Images 3 §4.1, SVG 2 §8.2).
//!
//! Supported: `svg` (nested, `viewBox`, `preserveAspectRatio`, `width` /
//! `height` incl. percentages and `auto`), `g`, `a`, `switch`
//! (`systemLanguage`, `requiredExtensions`), `defs`, `symbol`, `use`
//! (`href` / `xlink:href`, same-document references, recursion and size
//! limits), `path` (full grammar incl. arcs), `rect` (`rx` / `ry`),
//! `circle`, `ellipse`, `line`, `polyline`, `polygon`, `image` (through an
//! [`ImageLoader`]), basic `text` / `tspan` (shaped with `rustomium-text`;
//! `x`/`y`/`dx`/`dy` lists, `text-anchor`, basic `dominant-baseline`;
//! filled only), `linearGradient` / `radialGradient` (units,
//! `spreadMethod`, `gradientTransform`, `href` inheritance), `pattern`
//! (vector tiles), `clipPath`, `mask` (luminance and alpha), `marker`,
//! `opacity` / `fill-opacity` / `stroke-opacity`, the `transform`
//! attribute and CSS transforms, `display`, `visibility`, `currentColor`,
//! `fill-rule` / `clip-rule`, strokes (width, caps, joins, miter limit, dashes
//! with offset, `vector-effect: non-scaling-stroke`) and `paint-order`.
//!
//! Also: filters (the `filter` property with all filter primitives and
//! the CSS filter functions, see `filter`), `textPath`, `textLength` and
//! `foreignObject` (HTML content laid out by the embedder through
//! [`ForeignObjects`]).
//!
//! Not supported: focal points of radial gradients (`fx`/`fy`), text
//! strokes, animation.
//!
//! Robustness: hostile documents cannot make rendering unbounded: every
//! rendered element (including `<use>` instances) costs from a budget of
//! [`MAX_ELEMENTS`], references nest at most [`MAX_USE_DEPTH`] deep, cycles
//! are detected, and coordinates are clamped and checked for NaN.

#![forbid(unsafe_code)]

mod filter;
mod geometry;
mod image;
mod paint;
mod parse;
mod path;
mod render;
mod text;

use std::cell::RefCell;
use std::collections::HashMap;

use rustomium_dom::{Dom, ElementData, Namespace, NodeId};
use rustomium_gfx::{DisplayList, Image};
use rustomium_style::computed::StyleLookup;
use rustomium_text::FontContext;

pub use geometry::{CharGeometry, ElementGeometry, TextGeometry, element_geometry, outermost_svg};
pub use image::{SvgImage, sniff};
pub use path::parse_path;
pub use text::TextCache;

/// Most elements rendered for one root (all `<use>` instances included).
pub const MAX_ELEMENTS: usize = 100_000;
/// Deepest nesting of `<use>`, paint server, clip path, mask, marker and
/// pattern references.
pub const MAX_USE_DEPTH: usize = 24;

/// Lays out and paints the HTML content of `<foreignObject>` elements.
pub trait ForeignObjects {
    /// The painting of the children of the `<foreignObject>` `node` laid
    /// out in a `width` × `height` box with its origin at (0, 0), if
    /// available.
    fn paint(&self, node: NodeId, width: f32, height: f32) -> Option<std::sync::Arc<DisplayList>>;
}

/// Supplies raster images for `<image>` elements.
pub trait ImageLoader {
    /// The decoded image for an `href` as written (a `data:` URL, or a URL
    /// the embedder fetched), if available.
    fn image(&self, href: &str) -> Option<Image>;
}

/// Options for rendering.
#[derive(Clone, Copy, Default)]
pub struct RenderOptions<'a> {
    /// Fonts for `<text>` (without them text is not drawn).
    pub fonts: Option<&'a RefCell<FontContext>>,
    /// Images for `<image>`.
    pub images: Option<&'a dyn ImageLoader>,
    /// HTML content of `<foreignObject>` (not drawn without).
    pub foreign: Option<&'a dyn ForeignObjects>,
    /// The document URL: `url(doc#id)` references to it are followed like
    /// `url(#id)` (other documents are not loaded).
    pub document_url: Option<&'a str>,
    /// Device pixels per user unit used when content must be rasterized
    /// (luminance masks with dark content); 0 means 2.
    pub raster_scale: f32,
}

impl std::fmt::Debug for RenderOptions<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RenderOptions")
            .field("fonts", &self.fonts.is_some())
            .field("images", &self.images.is_some())
            .field("foreign", &self.foreign.is_some())
            .field("document_url", &self.document_url)
            .field("raster_scale", &self.raster_scale)
            .finish()
    }
}

/// Element ids of a document (first element in tree order wins), for
/// resolving `href="#id"` and `url(#id)`. Build once per document state
/// and reuse it for every `<svg>` root; [`IdMap::lazy`] asks the index
/// that the document keeps.
#[derive(Debug, Default)]
pub struct IdMap {
    root: Option<NodeId>,
    /// `None`: a lazy map.
    ids: Option<HashMap<Box<str>, NodeId>>,
    /// What was asked, for [`IdMap::recording`] maps.
    asked: Option<std::sync::Mutex<Vec<IdAnswer>>>,
}

/// An id asked of an [`IdMap`] and the element it named.
pub type IdAnswer = (Box<str>, Option<NodeId>);

impl IdMap {
    /// Indexes the `id` attributes of the elements under `root` (inclusive).
    pub fn build(dom: &Dom, root: NodeId) -> IdMap {
        IdMap {
            root: Some(root),
            ids: Some(Self::index(dom, root)),
            asked: None,
        }
    }

    /// The map of the elements under `root` (inclusive), from the index of
    /// the document (nothing to build for a page that paints a frame).
    pub fn lazy(root: NodeId) -> IdMap {
        IdMap {
            root: Some(root),
            ids: None,
            asked: None,
        }
    }

    /// [`IdMap::lazy`] that remembers what it is asked
    /// ([`IdMap::into_asked`]), for keeping what was rendered with it.
    pub fn recording(root: NodeId) -> IdMap {
        IdMap {
            asked: Some(Default::default()),
            ..Self::lazy(root)
        }
    }

    /// The ids asked of a [`IdMap::recording`] map, with the answers.
    pub fn into_asked(self) -> Vec<IdAnswer> {
        self.asked
            .and_then(|a| a.into_inner().ok())
            .unwrap_or_default()
    }

    fn index(dom: &Dom, root: NodeId) -> HashMap<Box<str>, NodeId> {
        let mut ids = HashMap::new();
        for n in dom.descendants(root) {
            if let Some(id) = dom.element(n).and_then(|e| e.attribute_ns(None, "id"))
                && !id.is_empty()
            {
                ids.entry(id.into()).or_insert(n);
            }
        }
        ids
    }

    /// The element with id `id` (`dom`: the document the map indexes).
    pub fn get(&self, dom: &Dom, id: &str) -> Option<NodeId> {
        let found = self.find(dom, id);
        if let Some(asked) = &self.asked
            && let Ok(mut asked) = asked.lock()
        {
            asked.push((id.into(), found));
        }
        found
    }

    fn find(&self, dom: &Dom, id: &str) -> Option<NodeId> {
        if let Some(ids) = &self.ids {
            return ids.get(id).copied();
        }
        let root = self.root.filter(|&r| dom.contains(r) && !id.is_empty())?;
        let own = dom
            .element(root)
            .is_some_and(|e| e.attribute_ns(None, "id") == Some(id));
        if own {
            return Some(root);
        }
        dom.first_element_with_id(root, id)
    }
}

/// Natural dimensions: width, height and aspect ratio, each if known.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct NaturalSize {
    /// Natural width in CSS px.
    pub width: Option<f32>,
    /// Natural height in CSS px.
    pub height: Option<f32>,
    /// Natural aspect ratio (width / height).
    pub ratio: Option<f32>,
}

/// The natural dimensions of an `<svg>` root element: its `width` and
/// `height` attributes when they are absolute lengths (not percentages or
/// `auto`), and the aspect ratio from both, else from the `viewBox`
/// (SVG 2 §8.2; CSS Images 3 §4.1).
pub fn natural_dimensions(e: &ElementData) -> NaturalSize {
    let absolute = |name: &str| {
        let v = e.attribute_ns(None, name)?;
        let l = parse::length(v)?;
        (l.unit == parse::Unit::Px && l.value >= 0.0).then_some(l.value)
    };
    let width = absolute("width");
    let height = absolute("height");
    let vb = e.attribute_ns(None, "viewBox").and_then(parse::view_box);
    let ratio = match (width, height, vb) {
        (Some(w), Some(h), _) if w > 0.0 && h > 0.0 => Some(w / h),
        (Some(_), Some(_), _) => None,
        (_, _, Some(vb)) => Some(vb.width() / vb.height()),
        _ => None,
    };
    NaturalSize {
        width,
        height,
        ratio,
    }
}

/// Renders the inline `<svg>` element `root` (an SVG-namespace `svg`
/// element) into a `width` × `height` box with its origin at (0, 0), in
/// CSS px. `styles` are the document's computed styles and `ids` its id
/// map. Returns an empty list if `root` is not an `<svg>` element.
pub fn render_inline(
    dom: &Dom,
    root: NodeId,
    styles: &dyn StyleLookup,
    ids: &IdMap,
    width: f32,
    height: f32,
    options: &RenderOptions<'_>,
) -> DisplayList {
    let is_svg = dom
        .element(root)
        .is_some_and(|e| e.namespace == Some(Namespace::Svg) && &*e.local_name == "svg");
    if !is_svg {
        return DisplayList::new();
    }
    render::Renderer::new(dom, styles, ids, options).render_root(root, width, height)
}

/// Runs `content` (the painting of the HTML element `node` and its
/// descendants, in document coordinates) through `node`'s `filter`
/// property: CSS filter functions and `url()` references to SVG
/// `<filter>` elements of the document (Filter Effects 1). The user space
/// has its origin at the top left of `border_box` (the element's border
/// box, also its object bounding box). `transform` maps document
/// coordinates to the device-independent output space (ancestor
/// transforms; the raster resolution follows it) and `visible` is the part
/// of that space shown, which limits filter regions too large to
/// rasterize. `raster_scale` is the device scale. Returns `None` when the
/// element has no filter, else the result and whether it depends on
/// `visible` (a region was limited to it).
#[allow(clippy::too_many_arguments)]
pub fn filter_html(
    dom: &Dom,
    node: NodeId,
    styles: &dyn StyleLookup,
    ids: &IdMap,
    content: &DisplayList,
    border_box: rustomium_gfx::Rect,
    transform: rustomium_gfx::Affine,
    visible: Option<rustomium_gfx::Rect>,
    options: &RenderOptions<'_>,
) -> Option<(DisplayList, bool)> {
    let mut r = render::Renderer::new(dom, styles, ids, options);
    r.filter_limit = visible;
    let out = r.filter_html(node, content, border_box, transform)?;
    Some((out, r.filter_limited))
}

/// [`filter_html`] with the filter functions `filters` instead of `node`'s
/// `filter` (its `backdrop-filter`, run on its backdrop `content`, when
/// `backdrop`), or only the `part` of it (in document coordinates) that is needed: what is
/// drawn outside the part is then wrong, to be clipped away.
#[allow(clippy::too_many_arguments)]
pub fn filter_html_with(
    dom: &Dom,
    node: NodeId,
    styles: &dyn StyleLookup,
    ids: &IdMap,
    filters: &[rustomium_style::svg::FilterFunction],
    content: &DisplayList,
    border_box: rustomium_gfx::Rect,
    transform: rustomium_gfx::Affine,
    visible: Option<rustomium_gfx::Rect>,
    backdrop: bool,
    part: Option<rustomium_gfx::Rect>,
    options: &RenderOptions<'_>,
) -> Option<(DisplayList, bool)> {
    let mut r = render::Renderer::new(dom, styles, ids, options);
    r.filter_limit = visible;
    let out = r.filter_html_with(
        node, filters, content, border_box, transform, backdrop, part,
    )?;
    Some((out, r.filter_limited))
}

/// How far around a pixel `filters` read, in the units of the element, if
/// a part filtered alone gives the same pixels as the whole (see
/// [`filter_html_with`]), which for a `filter` that is no `backdrop` must be
/// at full resolution; `None` if it may not (`url()` filters, a rotated
/// element, a backdrop at a reduced resolution), or nothing is filtered.
pub fn partial_filter_reach(
    filters: &[rustomium_style::svg::FilterFunction],
    border_box: rustomium_gfx::Rect,
    transform: rustomium_gfx::Affine,
    raster_scale: f32,
    backdrop: bool,
) -> Option<f32> {
    let url = |f| matches!(f, &rustomium_style::svg::FilterFunction::Url(_));
    (!filters.iter().any(url)
        && !filters.iter().all(filter::is_identity)
        && filter::on_device_grid(transform)
        && (!backdrop || filter::at_full_resolution(border_box, filters, transform, raster_scale)))
    .then(|| filter::reach(filters))
}

/// The bounds of what `list` draws (approximate, clips left out); `None`
/// if nothing.
pub fn list_bounds(list: &DisplayList) -> Option<rustomium_gfx::Rect> {
    filter::list_bounds(list)
}

/// The length of a path (`SVGGeometryElement.getTotalLength()`).
pub fn path_length(path: &rustomium_gfx::Path) -> f32 {
    text::PathMeasure::new(path).length
}

/// The point at `distance` along a path, clamped to its ends
/// (`SVGGeometryElement.getPointAtLength()`); `None` for an empty path.
pub fn path_point(path: &rustomium_gfx::Path, distance: f32) -> Option<rustomium_gfx::Point> {
    let m = text::PathMeasure::new(path);
    m.at(distance.clamp(0.0, m.length))
        .map(|(p, _)| p)
        .or_else(|| match path.elements().first() {
            Some(rustomium_gfx::PathEl::MoveTo(p)) => Some(*p),
            _ => None,
        })
}

/// The bounding boxes (in the root's coordinate space, i.e. relative to the
/// box the root is rendered into) of the rendered shape elements of an
/// inline `<svg>`, topmost last; for hit testing individual shapes.
pub fn shape_boxes(
    dom: &Dom,
    root: NodeId,
    styles: &dyn StyleLookup,
    ids: &IdMap,
    width: f32,
    height: f32,
) -> Vec<(NodeId, rustomium_gfx::Rect)> {
    let options = RenderOptions::default();
    let mut r = render::Renderer::new(dom, styles, ids, &options);
    r.collect_boxes = true;
    let _ = r.render_root(root, width, height);
    r.boxes
}
