//! Display list generation in CSS painting order.
//!
//! [`paint`] walks a layout [`FragmentTree`] and emits a
//! [`rustomium_gfx::DisplayList`] following CSS 2 Appendix E
//! (<https://www.w3.org/TR/CSS2/zindex.html>):
//!
//! 1. the canvas background (root background, or `<body>`'s when the root's
//!    is transparent — CSS Backgrounds 3 §2.11.2);
//! 2. per stacking context: its own background and borders, child stacking
//!    contexts with negative `z-index`, in-flow block backgrounds/borders,
//!    floats (painted atomically), inline content (inline box backgrounds
//!    and borders, text, text decorations, inline-blocks and replaced
//!    elements atomically), positioned descendants with `z-index: auto`/`0`
//!    in tree order, then positive `z-index` stacking contexts.
//!
//! Stacking contexts are created by positioned boxes with a `z-index`
//! other than `auto`, `position: fixed` and `sticky`, and `opacity` < 1
//! (painted inside an opacity group). A sticky box stuck to the document
//! scroller (or to a user scroller, inside its scroller group) paints
//! inside a `PushSticky` group carrying its constraint
//! (`rustomium_layout::StickyView`), so the browser's compositor moves it
//! while scrolling without a new display list; a fixed box placed
//! in the viewport paints inside a `PushFixed` group for the same reason.
//! Positioned boxes with `z-index: auto` are painted as pseudo stacking
//! contexts; their positioned descendants are hoisted to
//! the enclosing stacking context. Absolutely positioned boxes paint in
//! the stacking context of their parent, in tree order, at the slot their
//! parent's fragment has for them (`BoxFragment::abspos_slots`), not where
//! their fragment is (a child of the containing block).
//!
//! Transformed boxes (`BoxFragment::transform`) create stacking contexts
//! and paint inside a gfx transform layer (CSS Transforms 1 §6). So do
//! boxes with a `clip-path` basic shape, which clips the stacking context
//! (its `position: fixed` descendants too, unlike `overflow`; CSS Masking 1
//! §5.1). Replaced
//! images honour `object-fit` / `object-position` (CSS Images 3 §5.5).
//!
//! Flex and grid items paint atomically like inline-blocks, in `order`-modified
//! document order, and `z-index` makes them stacking contexts without
//! positioning (CSS Flexbox 1 §5.4). Tables paint their part backgrounds
//! (columns, row groups, rows, cells) in the block-background phase; in the
//! collapsing border model the table paints the resolved border segments
//! above the cell backgrounds and the boxes' own borders are skipped
//! (CSS 2 §17.5.1, §17.6.2).
//!
//! Box backgrounds, borders and clips are snapped to whole pixels (edges
//! rounded, as browsers do), so abutting boxes and same-sized children do
//! not leave anti-aliased seams.
//!
//! `overflow` other than `visible` clips descendants to the padding box
//! (rounded when the box has a `border-radius`). Inside that clip, the
//! descendants of a scroll container the user can scroll (`overflow: auto`
//! / `scroll`) paint in a `PushScroller` group carrying the element and its
//! scroll offset, so the browser's compositor can scroll them without a
//! new display list (`rustomium_gfx::scroll`); hoisted descendants carry
//! the group in their clip chain, so every part of the content moves. `visibility: hidden` boxes
//! and text are skipped (their visible descendants still paint).
//!
//! Borders: `solid`, `double`, `groove`, `ridge`, `inset` and `outset` are
//! drawn with the gfx border primitive (the 3D styles use darkened/lightened
//! colours); `dashed` and `dotted` are drawn as stroked dash patterns along
//! each side's centre line (corners are not rounded for those styles).
//! Text decorations support `solid`, `double`, `dotted`, `dashed` and an
//! approximated `wavy`.

#![forbid(unsafe_code)]

mod background;
mod cache;
mod compositing;
mod flow;

pub use background::css_image_urls;
pub use cache::{PaintCache, PaintCacheStats};

use flow::Phase;
use rustomium_dom::NodeId;
use rustomium_gfx::{
    Affine, Border, Color, CornerRadii, DisplayList, FillRule, Glyph, GlyphRun, Image, Insets,
    LineCap, Path, Point as GPoint, Rect as GRect, Shape, Size as GSize, StickyConstraint,
    StrokeStyle, Vec2,
};
use rustomium_layout::{
    BoxFragment, BoxFragmentKind, Fragment, FragmentKinds, FragmentList, FragmentTree, Point, Rect,
    TextFragment,
};
use rustomium_style::compositing::BlendMode;
use rustomium_style::computed::{
    BorderStyle, ComputedValues, Position, Rgba, TextDecorationStyle, Visibility,
};

/// Supplies decoded images for replaced elements (e.g. `<img>`).
pub trait ImageProvider {
    /// The image to draw into the content box of `node`, if available.
    fn image(&self, node: NodeId) -> Option<Image>;

    /// A decoded CSS image (`background-image`, `mask-image`, …) by its
    /// computed URL (see [`css_image_urls`]), if available.
    fn css_image(&self, _url: &str) -> Option<Image> {
        None
    }

    /// Vector content for the replaced element `node` (an inline `<svg>`
    /// root, or an `<img>` showing an SVG image) rendered for a concrete
    /// object size of `width` × `height` CSS px, with its origin at
    /// (0, 0). When available it is drawn instead of
    /// [`ImageProvider::image`], so it stays crisp at any scale.
    fn vector_image(
        &self,
        _node: NodeId,
        _width: f32,
        _height: f32,
    ) -> Option<std::sync::Arc<DisplayList>> {
        None
    }

    /// A CSS image rendered for a tile of `width` × `height` CSS px (an SVG
    /// image rasterized at the provider's device scale), used instead of
    /// [`ImageProvider::css_image`] for drawing when available. Its pixel
    /// size need not match the tile.
    fn css_image_sized(&self, _url: &str, _width: f32, _height: f32) -> Option<Image> {
        None
    }

    /// How the `<video>` `node` paints (`None`: `node` is not a video).
    /// Its poster frame is [`ImageProvider::image`].
    fn video(&self, _node: NodeId) -> Option<VideoPaint> {
        None
    }

    /// `content` (document coordinates, the painting of `node` and its
    /// descendants) run through `node`'s `filter` property; `border_box`
    /// is `node`'s border box. `transform` maps these coordinates to the
    /// document's (the transforms of ancestor stacking contexts), and
    /// `viewport` is the visible part of the document (for limiting huge
    /// filter regions). `None` draws `content` unfiltered.
    fn filter(
        &self,
        _node: NodeId,
        _content: &DisplayList,
        _border_box: GRect,
        _transform: Affine,
        _viewport: GRect,
    ) -> Option<DisplayList> {
        None
    }

    /// `backdrop` (the painting behind `node` up to its backdrop root,
    /// clipped to `border_box`, in the coordinates of [`ImageProvider::filter`])
    /// run through `node`'s `backdrop-filter` property (Filter Effects 2
    /// §3). `None` draws nothing.
    fn backdrop_filter(
        &self,
        _node: NodeId,
        _backdrop: &DisplayList,
        _border_box: GRect,
        _transform: Affine,
        _viewport: GRect,
    ) -> Option<DisplayList> {
        None
    }
}

/// How a `<video>` paints (see [`ImageProvider::video`]): its poster frame
/// or a video item that the compositor fills with the player's frames,
/// placed by `object-fit` / `object-position` like an image.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VideoPaint {
    /// The player (0: none yet, nothing to show but the poster).
    pub player: u64,
    /// The video's natural size ((0, 0): not known yet).
    pub natural: (u32, u32),
    /// The element represents its poster frame (painted if it has one).
    pub poster: bool,
}

/// Paints form-control widgets: replaced boxes of kind
/// `ReplacedKind::Widget` (see `rustomium_layout::IntrinsicSizes::widget`).
pub trait WidgetPainter {
    /// Paints the control `node` whose border box and content box (in
    /// document coordinates) are given, after its CSS background and
    /// borders. Returns `false` if `node` is not a widget.
    fn paint_widget(
        &self,
        node: NodeId,
        style: &ComputedValues,
        border_box: GRect,
        content_box: GRect,
        list: &mut DisplayList,
    ) -> bool;

    /// Highlighted ranges of text node `node` (selection, find-in-page
    /// matches), painted behind its text with an optional text colour.
    fn text_highlights(&self, _node: NodeId) -> Vec<TextHighlight> {
        Vec::new()
    }

    /// Whether any text node has highlights (`false`: painting does not
    /// ask for them).
    fn has_highlights(&self) -> bool {
        true
    }
}

/// A highlighted range of a text node's data (see
/// [`WidgetPainter::text_highlights`]).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TextHighlight {
    /// Start (UTF-8 byte offset into the node's data).
    pub start: usize,
    /// End (exclusive).
    pub end: usize,
    /// The background colour.
    pub background: Color,
    /// The text colour over the highlight (`None`: unchanged).
    pub color: Option<Color>,
}

/// Options for [`paint_with_options`].
#[derive(Clone, Copy, Default)]
pub struct PaintOptions<'a> {
    /// Images for replaced elements; without one (or when it returns
    /// `None`) a placeholder outline is drawn for `<img>`.
    pub images: Option<&'a dyn ImageProvider>,
    /// Form-control widgets; without one they paint only their CSS boxes.
    pub widgets: Option<&'a dyn WidgetPainter>,
    /// Device pixels per CSS px the list will be drawn at (`0` or not
    /// finite: 1). Box edges are snapped to whole device pixels, like
    /// the border widths style computes (CSS Values 4 §6.2).
    pub device_scale: f32,
    /// Leave out background colours and images (printing without
    /// "background graphics").
    pub skip_backgrounds: bool,
}

impl PaintOptions<'_> {
    /// [`PaintOptions::device_scale`], defaulted.
    fn scale(&self) -> f32 {
        if self.device_scale.is_finite() && self.device_scale > 0.0 {
            self.device_scale
        } else {
            1.0
        }
    }
}

impl std::fmt::Debug for PaintOptions<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PaintOptions")
            .field("images", &self.images.is_some())
            .field("widgets", &self.widgets.is_some())
            .field("device_scale", &self.device_scale)
            .field("skip_backgrounds", &self.skip_backgrounds)
            .finish()
    }
}

/// Paints the whole document (document coordinates, no scrolling).
pub fn paint(tree: &FragmentTree) -> DisplayList {
    paint_with_options(tree, PaintOptions::default())
}

/// [`paint`] with options.
pub fn paint_with_options(tree: &FragmentTree, options: PaintOptions<'_>) -> DisplayList {
    let mut list = DisplayList::new();
    paint_into(tree, options, &mut list);
    list
}

/// Appends the painting of `tree` to `list`.
pub fn paint_into(tree: &FragmentTree, options: PaintOptions<'_>, list: &mut DisplayList) {
    paint_inner(tree, options, list, None);
}

/// [`paint_with_options`] reusing the display items of stacking contexts
/// kept in `cache` from earlier paints of the same document, and keeping
/// those of this one (see [`PaintCache`]). The list is the one
/// [`paint_with_options`] gives.
pub fn paint_cached(
    tree: &FragmentTree,
    options: PaintOptions<'_>,
    cache: &mut PaintCache,
) -> DisplayList {
    let highlights = options.widgets.is_some_and(WidgetPainter::has_highlights);
    let recorder = cache::Recorder {
        images: options.images,
        widgets: options.widgets,
        log: Default::default(),
        viewport: fixed_viewport(tree),
        legend_gaps: &tree.legend_gaps,
        tree,
        highlights,
    };
    let recorded = PaintOptions {
        images: options.images.map(|_| &recorder as &dyn ImageProvider),
        widgets: options.widgets.map(|_| &recorder as &dyn WidgetPainter),
        device_scale: options.device_scale,
        skip_backgrounds: options.skip_backgrounds,
    };
    let mut list = DisplayList::new();
    cache.begin(options.scale(), (highlights, options.skip_backgrounds));
    let used = paint_inner(tree, recorded, &mut list, Some((cache, &recorder)));
    cache.end(&used);
    list
}

/// The viewport at the document scroll offset `tree` is laid out for
/// (where fixed boxes are, see `rustomium_layout::apply_fixed_offsets`).
fn fixed_viewport(tree: &FragmentTree) -> Rect {
    let scroll = tree.fixed_scroll;
    Rect::new(
        scroll.x,
        scroll.y,
        tree.viewport.width,
        tree.viewport.height,
    )
}

/// Paints `tree` with `cache` and without, and describes the first
/// difference (`None`: the same lists): a check of the cache
/// (`RUSTOMIUM_VERIFY_PAINT`).
pub fn verify_cached(
    tree: &FragmentTree,
    options: PaintOptions<'_>,
    cache: &mut PaintCache,
) -> Option<String> {
    let cached = paint_cached(tree, options, cache);
    let fresh = paint_with_options(tree, options);
    first_difference(&cached, &fresh)
}

/// Where two display lists first differ, described (`None`: they are
/// the same). Images compare by their pixels (providers may decode or
/// rasterize an image anew for each paint).
pub fn first_difference(a: &DisplayList, b: &DisplayList) -> Option<String> {
    let (a, b) = (&*a.without_runs(), &*b.without_runs());
    if a == b {
        return None;
    }
    let (x, y) = (a.items(), b.items());
    let i = x
        .iter()
        .zip(y)
        .position(|(p, q)| !same_item(p, q))
        .unwrap_or(x.len().min(y.len()));
    if i == x.len() && x.len() == y.len() {
        return None;
    }
    let cut = |v: Option<&rustomium_gfx::DisplayItem>| {
        let mut s = format!("{v:?}");
        if s.len() > 200 {
            let mut end = 200;
            while !s.is_char_boundary(end) {
                end -= 1;
            }
            s.truncate(end);
            s.push_str("...");
        }
        s
    };
    Some(format!(
        "item {i} of {} vs {}: {} vs {}",
        x.len(),
        y.len(),
        cut(x.get(i)),
        cut(y.get(i))
    ))
}

/// Whether two display items draw the same (see [`first_difference`]).
fn same_item(a: &rustomium_gfx::DisplayItem, b: &rustomium_gfx::DisplayItem) -> bool {
    use rustomium_gfx::DisplayItem as D;
    if a == b {
        return true;
    }
    let same_pixels = |i: &Image, j: &Image| {
        i.width() == j.width()
            && i.height() == j.height()
            && i.is_premultiplied() == j.is_premultiplied()
            && i.straight_rgba() == j.straight_rgba()
    };
    match (a, b) {
        (D::Image { image: i, dest: d }, D::Image { image: j, dest: e }) => {
            d == e && same_pixels(i, j)
        }
        (
            D::TiledImage {
                image: i,
                tile: t,
                area: r,
                smoothing: s,
            },
            D::TiledImage {
                image: j,
                tile: u,
                area: q,
                smoothing: z,
            },
        ) => t == u && r == q && s == z && same_pixels(i, j),
        (D::List(p), D::List(q)) => {
            p.len() == q.len()
                && p.items()
                    .iter()
                    .zip(q.items())
                    .all(|(m, n)| same_item(m, n))
        }
        // (NaN in a transform is not equal to itself.)
        _ => format!("{a:?}") == format!("{b:?}"),
    }
}

fn paint_inner(
    tree: &FragmentTree,
    options: PaintOptions<'_>,
    list: &mut DisplayList,
    cache: Option<(&mut PaintCache, &cache::Recorder<'_>)>,
) -> Vec<flow::Key> {
    let viewport = fixed_viewport(tree);
    // (The root element's backdrop is all of the page: the canvas too.)
    let backdrop_start = (list.len(), list.depth());
    let mut p = Painter {
        list,
        options,
        top_layer: &tree.top_layer,
        tree,
        viewport,
        legend_gaps: &tree.legend_gaps,
        inline_shadows: background::InlineFragments::new(tree),
        stash: std::collections::HashMap::new(),
        stash_ops: 0,
        moving: false,
        ctm: Affine::IDENTITY,
        backdrop: compositing::BackdropRoot {
            start: backdrop_start.0,
            depth: backdrop_start.1,
            ctm: Affine::IDENTITY,
            page: true,
        },
        // (Not while the top layer is in use: its boxes are hoisted
        // across contexts.)
        cache: cache.filter(|_| tree.top_layer.is_empty()),
        runs: 0,
        work: 0,
        used: Vec::new(),
    };
    let size = tree.document_size;
    let canvas = Rect::new(
        0.0,
        0.0,
        size.width.max(tree.viewport.width),
        size.height.max(tree.viewport.height),
    );
    let backgrounds = !p.options.skip_backgrounds;
    if backgrounds && !tree.canvas_background.is_transparent() {
        p.list
            .fill_rect(grect(canvas), color(tree.canvas_background));
    }
    let bg = p.bg();
    if backgrounds {
        background::paint_canvas(p.list, tree, canvas, &bg);
    }
    p.stacking_context(&tree.root, Point::ZERO, Clip::default(), 0);
    let used = std::mem::take(&mut p.used);
    // With a blend under a clip at the top the page is a group of its own,
    // over the white the browser draws pages on (Compositing and Blending 1
    // §3.3).
    let start = backdrop_start.0;
    if compositing::blends_at_top(&list.items()[start..]) == Some(true) {
        list.wrap_since(
            start,
            rustomium_gfx::DisplayItem::PushBlend(rustomium_gfx::BlendMode::Normal),
        );
        if tree.canvas_background.a < 1.0 {
            list.insert(
                start + 1,
                rustomium_gfx::DisplayItem::Fill {
                    shape: Shape::Rect(grect(canvas)),
                    brush: Color::WHITE.into(),
                    rule: FillRule::NonZero,
                },
            );
        }
    }
    used
}

/// Maximum fragment nesting painted (layout already bounds box depth).
const MAX_PAINT_DEPTH: usize = 2048;

fn color(c: Rgba) -> Color {
    let ch = |v: f32| (v.clamp(0.0, 1.0) * 255.0).round() as u8;
    Color::rgba(ch(c.r), ch(c.g), ch(c.b), ch(c.a))
}

/// Snaps a rectangle's edges to whole device pixels (`scale` device px per
/// CSS px), as browsers do when painting boxes, so abutting boxes and
/// backgrounds under same-sized children do not leave anti-aliased seams.
/// Snapping to the device grid (not whole CSS px) keeps an overflow clip
/// (the snapped border box less its border, whose widths are whole device
/// pixels) on the same edge as a box placed at the padding box's top, such
/// as a sticky header, at fractional scales: otherwise the scrolled content
/// shows through a seam between them.
fn snap(r: Rect, scale: f32) -> Rect {
    if !(r.x.is_finite() && r.y.is_finite() && r.width.is_finite() && r.height.is_finite()) {
        return r;
    }
    let s = if scale.is_finite() && scale > 0.0 {
        scale
    } else {
        1.0
    };
    let round = |v: f32| (v * s).round() / s;
    let x0 = round(r.x);
    let y0 = round(r.y);
    let x1 = round(r.right());
    let y1 = round(r.bottom());
    Rect::new(x0, y0, (x1 - x0).max(0.0), (y1 - y0).max(0.0))
}

fn grect(r: Rect) -> GRect {
    GRect::new(r.x, r.y, r.right(), r.bottom())
}

/// The rectangle a replaced element's image is drawn into: `object-fit`
/// and `object-position` (CSS Images 3 §5.5–5.6) against the content box,
/// for an image of natural size `iw`×`ih`.
fn object_rect(style: &ComputedValues, content: Rect, iw: f32, ih: f32) -> Rect {
    use rustomium_style::computed::ObjectFit;
    let fit = style.object_fit;
    if fit == ObjectFit::Fill || !(iw > 0.0 && ih > 0.0) {
        return content;
    }
    let (cw, ch) = (content.width, content.height);
    let contain = (cw / iw).min(ch / ih);
    let cover = (cw / iw).max(ch / ih);
    let scale = match fit {
        ObjectFit::Contain => contain,
        ObjectFit::Cover => cover,
        ObjectFit::None => 1.0,
        ObjectFit::ScaleDown => contain.min(1.0),
        ObjectFit::Fill => 1.0,
    };
    if !scale.is_finite() {
        return content;
    }
    let (w, h) = (iw * scale, ih * scale);
    let (px, py) = style.object_position;
    Rect::new(
        content.x + px.resolve(cw - w),
        content.y + py.resolve(ch - h),
        w,
        h,
    )
}

/// A video frame of natural size `nw`×`nh` placed in `content` by
/// `object-fit` / `object-position`: the destination inside the content
/// box and the matching source rectangle in frame coordinates (`None`:
/// nothing visible).
fn video_rects(style: &ComputedValues, content: Rect, nw: u32, nh: u32) -> Option<(Rect, Rect)> {
    let (fw, fh) = (nw as f32, nh as f32);
    let full = object_rect(style, content, fw, fh);
    if !(full.width > 0.0 && full.height > 0.0) {
        return None;
    }
    let x0 = full.x.max(content.x);
    let y0 = full.y.max(content.y);
    let x1 = full.right().min(content.right());
    let y1 = full.bottom().min(content.bottom());
    if x1 <= x0 || y1 <= y0 {
        return None;
    }
    let (sx, sy) = (fw / full.width, fh / full.height);
    let dest = Rect::new(x0, y0, x1 - x0, y1 - y0);
    let src = Rect::new(
        ((x0 - full.x) * sx).clamp(0.0, fw),
        ((y0 - full.y) * sy).clamp(0.0, fh),
        ((x1 - x0) * sx).min(fw),
        ((y1 - y0) * sy).min(fh),
    );
    Some((dest, src))
}

/// The `clip: rect()` of an absolutely positioned box at absolute border
/// box `abs` (CSS 2 §11.1.2; `auto` edges are the border edges).
fn css_clip(b: &BoxFragment, abs: Rect) -> Option<GRect> {
    let c = b.style.clip?;
    if !b.is_abspos {
        return None;
    }
    let x0 = abs.x + c.left.unwrap_or(0.0);
    let y0 = abs.y + c.top.unwrap_or(0.0);
    let x1 = c.right.map_or(abs.right(), |r| abs.x + r);
    let y1 = c.bottom.map_or(abs.bottom(), |v| abs.y + v);
    Some(GRect::new(x0, y0, x1.max(x0), y1.max(y0)))
}

/// The `clip-path` basic shape (or reference box) of a box at absolute
/// border box `abs` (CSS Masking 1 §5.1). It clips the box and all its
/// descendants, `position: fixed` ones included (they paint inside the
/// stacking context it creates).
fn clip_path(b: &BoxFragment, abs: Rect) -> Option<(Shape, FillRule)> {
    use rustomium_style::shape::ResolvedShape;
    Some(match b.clip_path_shape(abs)? {
        ResolvedShape::Rect {
            rect: (x, y, w, h),
            radii,
        } => {
            let rect = GRect::new(x, y, x + w, y + h);
            // Corners are circular in gfx: the horizontal radii, as for
            // `border-radius` (see `radii`).
            let rad = CornerRadii::new(radii[0].0, radii[1].0, radii[2].0, radii[3].0);
            let shape = if rad.is_zero() {
                Shape::Rect(rect)
            } else {
                Shape::RoundedRect(rect, rad)
            };
            (shape, FillRule::NonZero)
        }
        ResolvedShape::Ellipse { cx, cy, rx, ry } => (
            Shape::Ellipse(GRect::new(cx - rx, cy - ry, cx + rx, cy + ry)),
            FillRule::NonZero,
        ),
        ResolvedShape::Polygon { rule, points } => {
            let pts: Vec<GPoint> = points.iter().map(|&(x, y)| GPoint::new(x, y)).collect();
            let rule = match rule {
                rustomium_style::svg::SvgFillRule::NonZero => FillRule::NonZero,
                rustomium_style::svg::SvgFillRule::EvenOdd => FillRule::EvenOdd,
            };
            (Shape::Path(Path::polygon(&pts)), rule)
        }
    })
}

/// The gfx transform of a transformed box at absolute border-box `abs`.
fn box_transform(b: &BoxFragment, abs: Rect) -> Option<Affine> {
    let m = *b.transform.as_deref()?;
    // T(abs) · M · T(-abs), as `rustomium_layout` defines the matrix
    // relative to the border-box origin.
    let e = m[4] + abs.x - (m[0] * abs.x + m[2] * abs.y);
    let f = m[5] + abs.y - (m[1] * abs.x + m[3] * abs.y);
    Some(Affine([
        f64::from(m[0]),
        f64::from(m[1]),
        f64::from(m[2]),
        f64::from(m[3]),
        f64::from(e),
        f64::from(f),
    ]))
}

/// The compositor's constraint for a sticky box stuck to the document
/// scroller or to a user scroller (painted inside that scroller's group)
/// at absolute border box `abs` (see `rustomium_gfx::sticky`).
fn sticky_constraint(b: &BoxFragment, abs: Rect, viewport: Rect) -> Option<StickyConstraint> {
    let s = b.sticky.as_deref()?;
    let v = s.view?;
    let port = match v.scroller {
        None => GSize::new(viewport.width, viewport.height),
        Some(_) => GSize::new(v.viewport.width, v.viewport.height),
    };
    Some(StickyConstraint {
        rect: grect(abs.translate(-s.offset.x, -s.offset.y)),
        limit: grect(v.limit),
        limit_moves: v.limit_moves,
        insets: v.insets,
        viewport: port,
        painted_scroll: Vec2::new(v.scroll.x, v.scroll.y),
        port_origin: Vec2::new(v.port_origin.x, v.port_origin.y),
        scroller: v.scroller.map(NodeId::to_bits),
    })
}

fn creates_stacking_context(b: &BoxFragment) -> bool {
    b.kind != BoxFragmentKind::Inline
        && (b.style.opacity < 1.0
            || b.transform.is_some()
            || b.style.svg.filter.is_some()
            || b.style.svg.clip_shape.is_some()
            || b.style.compositing.creates_stacking_context()
            || background::has_mask(&b.style)
            || matches!(b.style.position, Position::Fixed | Position::Sticky)
            || ((b.style.position != Position::Static || b.is_flex_or_grid_item())
                && (b.style.z_index.is_some() || b.style.compositing.will_change("z-index"))))
}

fn is_positioned(b: &BoxFragment) -> bool {
    b.style.position != Position::Static
}

/// Whether `children` or fragments below them paint apart from the flow:
/// what [`FragmentKinds::LAYERS`] stands for.
fn holds_layers(children: &[Fragment]) -> bool {
    children.iter().any(|f| match f {
        Fragment::Box(b) => {
            creates_stacking_context(b)
                || is_positioned(b)
                || b.abspos_slots.is_some()
                || holds_layers(&b.children)
        }
        Fragment::Line(l) => holds_layers(&l.children),
        Fragment::Text(_) => false,
    })
}

/// An absolutely positioned box painted at its slot: its node and pseudo.
type SlotKey = (NodeId, Option<rustomium_layout::PseudoElement>);

/// What collecting a stacking context's layers yields, in tree order: a
/// layer, or the slot of an absolutely positioned box (filled with the
/// layers collected where its fragment is).
enum Entry<'a> {
    Layer(Layer<'a>),
    Slot(SlotKey),
}

/// Clips from ancestors between a stacking context root and a box: the
/// intersection of their rectangles, and their rounded shapes (overflow
/// clips of boxes with `border-radius`). Up to the innermost user
/// scroller, the clips and scroller groups are kept in order (`steps`):
/// rectangles inside a scroller move with it, so they are not intersected
/// with those outside.
#[derive(Clone, Default, PartialEq)]
struct Clip {
    steps: Option<std::rc::Rc<Vec<ClipStep>>>,
    rect: Option<Rect>,
    rounded: Option<std::rc::Rc<Vec<Shape>>>,
}

/// A push of [`Clip::steps`].
#[derive(Clone, PartialEq)]
enum ClipStep {
    Clip(Shape),
    /// A scroller group: the element's id and painted offset.
    Scroller(u64, Vec2),
}

impl Clip {
    /// Pushes the clips; returns how many were pushed.
    fn push(&self, list: &mut DisplayList) -> usize {
        let mut n = 0;
        for step in self.steps.iter().flat_map(|s| s.iter()) {
            match step {
                ClipStep::Clip(shape) => list.push_clip(shape.clone()),
                ClipStep::Scroller(id, painted) => list.push_scroller(*id, *painted),
            }
            n += 1;
        }
        if let Some(c) = self.rect {
            list.push_clip(Shape::Rect(grect(c)));
            n += 1;
        }
        for s in self.rounded.iter().flat_map(|r| r.iter()) {
            list.push_clip(s.clone());
            n += 1;
        }
        n
    }
}

/// A box painted later at stacking-context level.
struct Layer<'a> {
    frag: &'a BoxFragment,
    /// Absolute origin of the fragment's parent.
    origin: Point,
    /// Clip from ancestors between the stacking context root and the box.
    clip: Clip,
    z: i32,
    real: bool,
    /// Not clipped by the overflow of the stacking context's root (see
    /// [`BoxFragment::confines_escaping`]).
    escapes: bool,
}

struct Painter<'l, 'o> {
    list: &'l mut DisplayList,
    options: PaintOptions<'o>,
    /// The top layer (see [`FragmentTree::top_layer`]).
    top_layer: &'o [NodeId],
    /// The fragment tree painted.
    tree: &'o FragmentTree,
    /// The viewport at the document scroll offset the tree is laid out for
    /// (for `background-attachment: fixed`).
    viewport: Rect,
    /// Fieldsets whose legend interrupts the top border.
    legend_gaps: &'o std::collections::HashMap<NodeId, rustomium_layout::LegendGap>,
    /// Inline boxes with box shadows: fragment count and fragments seen so
    /// far (`box-decoration-break: slice`).
    inline_shadows: background::InlineFragments,
    /// Layers of absolutely positioned boxes painted at a slot that was
    /// not reached yet (it is in a stacking context painted later).
    stash: std::collections::HashMap<SlotKey, Vec<Entry<'o>>>,
    /// Changes of `stash` so far (contexts that change it are not kept).
    stash_ops: u64,
    /// Painting a layer that keeps moving (see
    /// [`cache::PaintCache::keeps_moving`]).
    moving: bool,
    /// The transforms of the stacking contexts being painted, composed
    /// (for filters, which rasterize at the resulting scale).
    ctm: Affine,
    /// Where the backdrop of a `backdrop-filter` starts.
    backdrop: compositing::BackdropRoot,
    /// Contexts kept between paints, and the providers recording what
    /// painting asks them.
    cache: Option<(&'l mut PaintCache, &'o cache::Recorder<'o>)>,
    /// Runs painted so far, and fragments painted in the flow (what is
    /// kept counts as one).
    runs: usize,
    work: usize,
    /// The in-flow content kept or used so far (what is inside it left
    /// out).
    used: Vec<flow::Key>,
}

/// How much a [`Painter`] has painted.
#[derive(Clone, Copy)]
struct Mark {
    items: usize,
    deps: usize,
    used: usize,
    runs: usize,
    work: usize,
}

/// Resolved corner radii of a box (CSS Backgrounds 3 §5.5, horizontal radii).
fn radii(style: &ComputedValues, r: Rect) -> CornerRadii {
    let c = &style.border_radius;
    let res = |v: (
        rustomium_style::computed::LengthPercentage,
        rustomium_style::computed::LengthPercentage,
    )| {
        let h = v.0.resolve(r.width);
        let w = v.1.resolve(r.height);
        let x = h.min(w.max(h));
        if x.is_finite() { x.max(0.0) } else { 0.0 }
    };
    let mut rad = CornerRadii::new(
        res(c.top_left),
        res(c.top_right),
        res(c.bottom_right),
        res(c.bottom_left),
    );
    let mut f: f32 = 1.0;
    let check = |sum: f32, len: f32, f: &mut f32| {
        if sum > len && sum > 0.0 {
            *f = f.min(len / sum);
        }
    };
    check(rad.top_left + rad.top_right, r.width, &mut f);
    check(rad.bottom_left + rad.bottom_right, r.width, &mut f);
    check(rad.top_left + rad.bottom_left, r.height, &mut f);
    check(rad.top_right + rad.bottom_right, r.height, &mut f);
    if f < 1.0 {
        rad = CornerRadii::new(
            rad.top_left * f,
            rad.top_right * f,
            rad.bottom_right * f,
            rad.bottom_left * f,
        );
    }
    rad
}

fn shade(c: Color, factor: f32) -> Color {
    let s = |v: u8| ((f32::from(v) * factor).clamp(0.0, 255.0)).round() as u8;
    Color::rgba(s(c.r), s(c.g), s(c.b), c.a)
}

impl<'o> Painter<'_, 'o> {
    fn bg(&self) -> background::BgContext<'o> {
        background::BgContext {
            images: self.options.images,
            viewport: self.viewport,
            scale: self.options.scale(),
        }
    }
}

/// The scroller group of `b`'s content, if the user can scroll it: the
/// element's id and its scroll offset.
fn scroller(b: &BoxFragment) -> Option<(u64, Vec2)> {
    let node = b.node?;
    rustomium_layout::is_user_scroller(b).then(|| {
        (
            node.to_bits(),
            Vec2::new(b.scroll_offset.x, b.scroll_offset.y),
        )
    })
}

/// Padding box `pr` of `b` as its overflow clip: unbounded along an axis
/// whose `overflow` is `visible` (beside `clip` on the other axis).
fn clip_axes(b: &BoxFragment, pr: Rect) -> Rect {
    use rustomium_style::computed::Overflow;
    const FAR: f32 = 1e7;
    let mut r = pr;
    if b.style.overflow_x == Overflow::Visible {
        r.x = -FAR;
        r.width = 2.0 * FAR;
    }
    if b.style.overflow_y == Overflow::Visible {
        r.y = -FAR;
        r.height = 2.0 * FAR;
    }
    r
}

impl<'o> Painter<'_, 'o> {
    /// Pushes `b`'s overflow clip (if it clips) and its scroller group (if
    /// the user can scroll it); returns how many items were pushed.
    fn push_overflow_clip(&mut self, b: &BoxFragment, abs: Rect) -> usize {
        if !b.clips_overflow() {
            return 0;
        }
        self.list
            .push_clip(Self::clip_shape(b, abs, self.options.scale()));
        match scroller(b) {
            Some((id, painted)) => {
                self.list.push_scroller(id, painted);
                2
            }
            None => 1,
        }
    }

    fn clip_shape(b: &BoxFragment, abs: Rect, scale: f32) -> Shape {
        let abs = snap(abs, scale);
        let pr = clip_axes(b, abs.deflate(b.border));
        let rad = radii(&b.style, abs);
        if rad.is_zero() || pr != abs.deflate(b.border) {
            Shape::Rect(grect(pr))
        } else {
            let bw = b.border;
            Shape::RoundedRect(
                grect(pr),
                rad.shrink(Insets::new(bw.top, bw.right, bw.bottom, bw.left)),
            )
        }
    }

    /// Paints a stacking context rooted at `sc` (whose parent's absolute
    /// origin is `origin`).
    fn stacking_context(&mut self, sc: &'o BoxFragment, origin: Point, clip: Clip, depth: usize) {
        if depth > MAX_PAINT_DEPTH {
            return;
        }
        let abs = sc.rect.translate(origin.x, origin.y);
        let start = self.list.len();
        let start_depth = self.list.depth();
        let mut pushes = 0;
        // A fixed box placed in the viewport stays there while the
        // compositor scrolls the page.
        let fixed = sc.style.position == Position::Fixed && self.tree.is_viewport_fixed(sc);
        if let Some((_, rec)) = &self.cache {
            if sc.style.position == Position::Fixed {
                rec.note(match sc.node {
                    Some(n) => cache::Dep::ViewportFixed(n, sc.pseudo, fixed),
                    None => cache::Dep::Opaque,
                });
            }
            if fixed || sc.sticky.is_some() {
                rec.note(cache::Dep::Viewport(self.viewport));
            }
        }
        if fixed {
            self.list
                .push_fixed(Vec2::new(self.viewport.x, self.viewport.y));
            pushes += 1;
        }
        pushes += clip.push(self.list);
        if let Some(c) = sticky_constraint(sc, abs, self.viewport) {
            self.list.push_sticky(c);
            pushes += 1;
        }
        let comp = &sc.style.compositing;
        let is_root = sc.kind == BoxFragmentKind::Viewport;
        let blend = if is_root {
            BlendMode::Normal
        } else {
            comp.mix_blend_mode
        };
        // Compositing and Blending 1 §3.2: the element's group (after its
        // clips, filter, mask and opacity) blends with what is under it.
        if blend != BlendMode::Normal {
            self.list.push_blend(compositing::blend(blend));
            pushes += 1;
        }
        // CSS Transforms 1 §6: the box and its descendants paint in the
        // transformed coordinate space.
        let saved_ctm = self.ctm;
        if sc.kind != BoxFragmentKind::Viewport
            && let Some(t) = box_transform(sc, abs)
        {
            // CSS Transforms 1 §6: a box whose transform is not invertible
            // (`scale(0)`) is not displayed, nor is its content.
            let [a, b, c, d, ..] = t.0;
            let det = a * d - b * c;
            if det == 0.0 || !det.is_finite() {
                self.list.truncate(start);
                return;
            }
            self.list.push_transform(t);
            self.ctm = self.ctm * t;
            pushes += 1;
        }
        // Whether the context's own groups isolate its content.
        let mut isolated = blend != BlendMode::Normal;
        // (Clips do not isolate, see `compositing::blends_at_top`.)
        if let Some(c) = css_clip(sc, abs) {
            self.list.push_clip(Shape::Rect(c));
            pushes += 1;
        }
        let clipped_path = clip_path(sc, abs);
        if let Some((shape, rule)) = clipped_path.clone() {
            self.list.push_clip_with_rule(shape, rule);
            pushes += 1;
        }
        let opacity = sc.style.opacity;
        if sc.kind != BoxFragmentKind::Viewport && opacity < 1.0 {
            if opacity <= 0.0 {
                self.list.truncate(start);
                self.ctm = saved_ctm;
                return;
            }
            self.list.push_opacity(opacity);
            pushes += 1;
        }
        let masked = sc.kind != BoxFragmentKind::Viewport && background::has_mask(&sc.style);
        if masked {
            background::begin_mask(self.list, sc, abs, self.options.scale());
            pushes += 1;
        }
        // (Filter Effects 2 §3: not on the root element.)
        let backdrop_filter = comp
            .backdrop_filter
            .as_deref()
            .filter(|_| !is_root && !self.is_root_element(sc));
        // (Drawn under the content, inside the element's `filter`.)
        let backdrop = backdrop_filter
            .and_then(|filters| self.backdrop_image(sc, abs, filters, start, start_depth));
        isolated |= opacity < 1.0 && !is_root;
        // Compositing and Blending 1 §2.1: `isolation: isolate`.
        if !is_root && comp.isolate && !isolated {
            self.list.push_blend(rustomium_gfx::BlendMode::Normal);
            pushes += 1;
            isolated = true;
        }
        // Filter Effects 2 §3.1: backdrop roots.
        let saved_backdrop = self.backdrop;
        if !is_root
            && (opacity < 1.0
                || masked
                || clipped_path.is_some()
                || sc.style.svg.filter.is_some()
                || comp.backdrop_root())
        {
            self.backdrop = compositing::BackdropRoot {
                start: self.list.len(),
                depth: self.list.depth(),
                ctm: self.ctm,
                page: false,
            };
        }
        // Filter Effects 1 §4: the filter applies to the stacking context's
        // painting, before clipping, masking and opacity.
        let filtered = match (sc.kind, sc.style.svg.filter.is_some(), sc.node) {
            (BoxFragmentKind::Viewport, ..) | (_, false, _) | (_, _, None) => None,
            (_, true, Some(node)) => self.options.images.map(|p| (p, node)),
        };
        let saved = filtered.map(|_| std::mem::take(&mut *self.list));
        if saved.is_some() {
            self.backdrop.start = 0;
            self.backdrop.depth = 0;
        }
        let content_start = self.list.len();
        if let Some((shape, image)) = backdrop {
            self.list.push_clip(shape);
            self.list.push_list(image);
            self.list.pop();
        }
        // (Kept between paints: real contexts with a node, unfiltered.)
        let key = match (sc.kind, sc.node, filtered.is_some(), &self.cache) {
            (BoxFragmentKind::Viewport, ..) | (_, None, ..) | (_, _, true, _) | (.., None) => None,
            (_, Some(node), false, Some(_)) => Some((node, sc.pseudo)),
        };
        match key {
            Some(key) => self.cached_content(key, sc, abs, origin, depth),
            None => self.context_content(sc, abs, origin, depth),
        }
        self.backdrop = saved_backdrop;
        // Compositing and Blending 1 §3.1: a stacking context is an
        // isolated group, so children blend only with its content.
        if !is_root
            && !isolated
            && filtered.is_none()
            && compositing::blends_at_top(&self.list.items()[content_start..]).is_some()
        {
            self.list.wrap_since(
                content_start,
                rustomium_gfx::DisplayItem::PushBlend(rustomium_gfx::BlendMode::Normal),
            );
        }
        if let (Some((provider, node)), Some(saved)) = (filtered, saved) {
            let mut content = std::mem::replace(&mut *self.list, saved);
            while content.depth() > 0 {
                content.pop();
            }
            let content = content.without_runs().into_owned();
            match provider.filter(node, &content, grect(abs), self.ctm, grect(self.viewport)) {
                Some(out) => self.list.push_list(std::sync::Arc::new(out)),
                None => self.list.push_list(std::sync::Arc::new(content)),
            }
        }
        if masked {
            let bg = self.bg();
            background::end_mask(self.list, sc, abs, &bg);
        }
        for _ in 0..pushes {
            self.list.pop();
        }
        self.ctm = saved_ctm;
        // Groups around nothing (a `visibility: hidden` box that animates
        // its opacity or transform) are left out: the list stays the same
        // while such values change, and no new frame is drawn for them.
        if sc.kind != BoxFragmentKind::Viewport && !self.list.draws_since(start) {
            self.list.truncate(start);
        }
    }

    /// Whether `b` is the root element's box (the first box in the
    /// viewport; absolutely positioned boxes follow it there).
    fn is_root_element(&self, b: &BoxFragment) -> bool {
        let first = self.tree.root.children.iter().find_map(|c| match c {
            Fragment::Box(r) => Some(r),
            _ => None,
        });
        first.is_some_and(|r| b.node.is_some() && r.node == b.node)
    }

    /// The backdrop of `sc` (border box `abs`) run through its
    /// `backdrop-filter` (Filter Effects 2 §3): what the closest backdrop
    /// root painted before item `end` (at stack depth `depth`), with the
    /// border box shape (and radii) it is clipped to.
    fn backdrop_image(
        &mut self,
        sc: &BoxFragment,
        abs: Rect,
        filters: &[rustomium_style::svg::FilterFunction],
        end: usize,
        depth: usize,
    ) -> Option<(Shape, std::sync::Arc<DisplayList>)> {
        let (Some(provider), Some(node)) = (self.options.images, sc.node) else {
            return None;
        };
        let abs = snap(abs, self.options.scale());
        let bb = grect(abs);
        let content = compositing::backdrop(self.list, self.backdrop, end, depth, self.ctm, bb)?;
        let mut kept = compositing::KeptBackdrop {
            content: std::sync::Arc::new(content),
            page: self.backdrop.page,
            border_box: bb,
            ctm: self.ctm,
            viewport: grect(self.viewport),
            filters: filters.to_vec(),
            color: sc.style.color,
            out: Default::default(),
            used: 0,
        };
        // (What an SVG filter gives depends on its elements.)
        let keep = !filters
            .iter()
            .any(|f| matches!(f, rustomium_style::svg::FilterFunction::Url(_)));
        let key = (node, sc.pseudo);
        let found = match &mut self.cache {
            Some((cache, rec)) if keep => {
                // (What is around it is no part of a context.)
                rec.note(cache::Dep::Opaque);
                cache.backdrop(key, &kept)
            }
            _ => None,
        };
        let out = match found {
            Some(out) => out,
            None => {
                let input =
                    compositing::filter_input(&kept.content, self.backdrop.page, bb, filters);
                let out =
                    provider.backdrop_filter(node, &input, bb, self.ctm, grect(self.viewport))?;
                let out = std::sync::Arc::new(out);
                if keep && let Some((cache, _)) = &mut self.cache {
                    kept.out = out.clone();
                    cache.keep_backdrop(key, kept);
                }
                out
            }
        };
        let rad = radii(&sc.style, abs);
        let shape = if rad.is_zero() {
            Shape::Rect(bb)
        } else {
            Shape::RoundedRect(bb, rad)
        };
        Some((shape, out))
    }

    /// The content of stacking context `sc` at `abs` (inside the effects
    /// its parent paints around it): its decorations, descendants and
    /// child contexts.
    fn context_content(&mut self, sc: &'o BoxFragment, abs: Rect, origin: Point, depth: usize) {
        if sc.kind != BoxFragmentKind::Viewport {
            self.box_decorations(sc, abs);
        }
        let mut entries = Vec::new();
        let own_clip = sc.clips_overflow();
        // Boxes whose containing block is outside `sc`.
        let escaping: Vec<SlotKey> = if sc.confines_escaping() {
            self.stash.keys().copied().collect()
        } else {
            Vec::new()
        };
        self.collect(sc, origin, Clip::default(), &mut entries, depth);
        let mut layers = Vec::new();
        self.fill_slots(entries, &escaping, &mut layers, depth);
        let own_pushes = if own_clip {
            self.push_overflow_clip(sc, abs)
        } else {
            0
        };
        let mut negative: Vec<&Layer<'_>> = layers.iter().filter(|l| l.real && l.z < 0).collect();
        negative.sort_by_key(|l| l.z);
        self.own_layers(sc, abs, &negative, depth);
        self.contents(sc, abs, depth);
        let level: Vec<&Layer<'_>> = layers.iter().filter(|l| !l.real || l.z == 0).collect();
        self.own_layers(sc, abs, &level, depth);
        let mut positive: Vec<&Layer<'_>> = layers.iter().filter(|l| l.real && l.z > 0).collect();
        positive.sort_by_key(|l| l.z);
        self.own_layers(sc, abs, &positive, depth);
        for _ in 0..own_pushes {
            self.list.pop();
        }
    }

    /// [`Painter::layers`] of stacking context `sc`, inside its overflow
    /// clip: those that escape it are painted outside.
    fn own_layers(&mut self, sc: &BoxFragment, abs: Rect, seq: &[&Layer<'o>], depth: usize) {
        for run in seq.chunk_by(|a, b| a.escapes == b.escapes) {
            if !run[0].escapes {
                self.layers(run, depth);
                continue;
            }
            // (They only escape a box that clips.)
            for _ in 0..1 + usize::from(scroller(sc).is_some()) {
                self.list.pop();
            }
            self.layers(run, depth);
            self.push_overflow_clip(sc, abs);
        }
    }

    /// [`Painter::context_content`] through the cache: the kept items when
    /// they are still what it paints, else painted (and kept).
    fn cached_content(
        &mut self,
        key: cache::ContextKey,
        sc: &'o BoxFragment,
        abs: Rect,
        origin: Point,
        depth: usize,
    ) {
        let Some((cache, rec)) = self.cache.as_mut() else {
            return self.context_content(sc, abs, origin, depth);
        };
        let rec: &cache::Recorder<'_> = rec;
        if cache.resting(&key) {
            return self.context_content(sc, abs, origin, depth);
        }
        if let Some(items) = cache.lookup(key, sc, abs, rec, &mut self.used) {
            for item in items.iter() {
                self.list.push(item.clone());
            }
            return;
        }
        let start = self.list.len();
        let logged = rec.log.borrow().len();
        let stash_ops = self.stash_ops;
        let used = self.used.len();
        self.context_content(sc, abs, origin, depth);
        let stashed = self.stash_ops != stash_ops;
        let Some((cache, rec)) = self.cache.as_mut() else {
            return;
        };
        let deps = (!stashed).then(|| rec.log.borrow()[logged..].to_vec());
        let items = &self.list.items()[start..];
        cache.store(key, sc, abs, deps, items, &self.used[used..]);
    }

    fn mark(&self) -> Mark {
        Mark {
            items: self.list.len(),
            deps: self
                .cache
                .as_ref()
                .map_or(0, |(_, rec)| rec.log.borrow().len()),
            used: self.used.len(),
            runs: self.runs,
            work: self.work,
        }
    }

    /// Paints the fragments of `children` (whose parent's absolute origin
    /// is `origin`) in `phase`, through what is kept (see [`flow`]).
    fn flow(&mut self, phase: Phase, children: &FragmentList, origin: Point, depth: usize) {
        if depth > MAX_PAINT_DEPTH || children.is_empty() {
            return;
        }
        let rec = match &self.cache {
            Some((_, rec)) if !rec.highlights && !self.moving => *rec,
            _ => {
                for c in children.iter() {
                    self.flow_child(phase, c, origin, depth);
                }
                return;
            }
        };
        let kept = |p: &Self| -> Option<flow::Hit> {
            p.cache.as_ref()?.0.flow.list(phase, children, origin, rec)
        };
        if let Some(hit) = kept(self) {
            self.reuse(hit);
            return;
        }
        let start = self.mark();
        // The run being painted: where it starts, and its first fragment.
        let mut open = (start, 0);
        let mut i = 0;
        while let Some(c) = children.get(i) {
            let rest = &children[i..];
            let kept = self
                .cache
                .as_ref()
                .and_then(|(cache, _)| cache.flow.run(phase, rest, origin, rec));
            if let Some(hit) = kept {
                self.end_run(phase, &children[open.1..i], origin, open.0, self.mark());
                i += hit.fragments;
                self.reuse(hit);
                open = (self.mark(), i);
                continue;
            }
            let before = self.mark();
            self.flow_child(phase, c, origin, depth);
            i += 1;
            // What cannot be in a run ends it.
            let apart = self.runs != before.runs
                || rec.log.borrow()[before.deps..].contains(&cache::Dep::Opaque)
                || !self.list.may_fold_since(before.items);
            if apart {
                self.end_run(phase, &children[open.1..i - 1], origin, open.0, before);
                open = (self.mark(), i);
            } else if self.list.len() - open.0.items >= flow::RUN_ITEMS {
                self.end_run(phase, &children[open.1..i], origin, open.0, self.mark());
                open = (self.mark(), i);
            }
        }
        // (Without a run here, what is painted may be part of one of the
        // enclosing list.)
        if self.runs != start.runs {
            self.end_run(phase, &children[open.1..], origin, open.0, self.mark());
        }
        let runs = self.runs != start.runs;
        if !runs && self.work - start.work < flow::LIST_WORK {
            return;
        }
        let log = rec.log.borrow();
        let deps = &log[start.deps..];
        if deps.contains(&cache::Dep::Opaque) {
            return;
        }
        let Some((cache, _)) = self.cache.as_mut() else {
            return;
        };
        if !cache.flow.keeps() {
            return;
        }
        let items = &self.list.items()[start.items..];
        let used = &self.used[start.used..];
        let key = (cache.flow).keep_list(phase, children, origin, items, runs, deps, used);
        self.used.truncate(start.used);
        self.used.push(key);
        self.work = start.work + 1;
    }

    /// Paints what is kept.
    fn reuse(&mut self, hit: flow::Hit) {
        for item in hit.items.iter() {
            self.list.push(item.clone());
        }
        self.runs += usize::from(hit.runs);
        self.work += 1;
        self.used.push(hit.key);
    }

    /// Paints consecutive layers of a context through what is kept.
    fn layers(&mut self, seq: &[&Layer<'o>], depth: usize) {
        let rec = match &self.cache {
            Some((_, rec)) if !rec.highlights && !self.moving && depth < MAX_PAINT_DEPTH => *rec,
            _ => {
                for l in seq {
                    self.layer(l, depth);
                }
                return;
            }
        };
        let mut open = (self.mark(), 0);
        let mut i = 0;
        while i < seq.len() {
            let kept = self
                .cache
                .as_ref()
                .and_then(|(cache, _)| cache.flow.layers(&seq[i..], rec));
            if let Some(hit) = kept {
                self.end_layers(&seq[open.1..i], open.0, self.mark());
                if let Some((cache, _)) = &mut self.cache {
                    let contexts = seq[i..i + hit.fragments].iter().filter(|l| l.real);
                    cache.stats.hits += contexts.count() as u64;
                    cache.stats.items_reused += hit.items.len() as u64;
                }
                i += hit.fragments;
                self.reuse(hit);
                open = (self.mark(), i);
                continue;
            }
            let before = self.mark();
            let stash_ops = self.stash_ops;
            let l = seq[i];
            let at = Point::new(l.origin.x + l.frag.rect.x, l.origin.y + l.frag.rect.y);
            self.moving = match (&mut self.cache, l.frag.node) {
                (Some((cache, _)), Some(n)) => cache.keeps_moving((n, l.frag.pseudo), at),
                _ => false,
            };
            self.layer(l, depth);
            let moving = std::mem::take(&mut self.moving);
            self.work += 1;
            i += 1;
            // (Boxes painted for another context are not this one's.)
            let alone = moving
                || self.stash_ops != stash_ops
                || rec.log.borrow()[before.deps..].contains(&cache::Dep::Opaque);
            if alone || self.runs != before.runs {
                let end = self.mark();
                let mut from = before;
                self.end_layers(&seq[open.1..i - 1], open.0, before);
                // (What follows moved with the run made.)
                from.items -= end.items - self.list.len();
                from.used = self.used.len() - (end.used - before.used);
                if !alone {
                    self.end_layers(&seq[i - 1..i], from, self.mark());
                }
                open = (self.mark(), i);
            } else if self.list.len() - open.0.items >= flow::RUN_ITEMS {
                self.end_layers(&seq[open.1..i], open.0, self.mark());
                open = (self.mark(), i);
            }
        }
        self.end_layers(&seq[open.1..], open.0, self.mark());
    }

    /// Keeps what the layers `seq` painted between two marks, as a run if
    /// it can be one.
    fn end_layers(&mut self, seq: &[&Layer<'o>], from: Mark, to: Mark) {
        let n = to.items - from.items;
        if n < flow::MIN_RUN_ITEMS && to.work - from.work < flow::LIST_WORK {
            return;
        }
        let Some((cache, rec)) = self.cache.as_mut() else {
            return;
        };
        let mut range = from.items..to.items;
        let mut runs = to.runs != from.runs;
        if n >= flow::MIN_RUN_ITEMS
            && self.list.may_fold(range.clone())
            && self.list.draws_in(range.clone())
        {
            self.list.fold_run(range);
            range = from.items..from.items + 1;
            self.runs += 1;
            runs = true;
        }
        if !cache.flow.keeps() {
            return;
        }
        let items = &self.list.items()[range];
        let deps = &rec.log.borrow()[from.deps..to.deps];
        let used = &self.used[from.used..to.used];
        if let Some(key) = cache.flow.keep_layers(seq, items, runs, deps, used) {
            self.used.splice(from.used..to.used, [key]);
        }
    }

    /// Makes what `of` painted between two marks a run, if it is worth it.
    fn end_run(&mut self, phase: Phase, of: &[Fragment], origin: Point, from: Mark, to: Mark) {
        if to.items - from.items < flow::MIN_RUN_ITEMS || !self.list.draws_in(from.items..to.items)
        {
            return;
        }
        let Some((cache, rec)) = self.cache.as_mut() else {
            return;
        };
        let run = self.list.fold_run(from.items..to.items);
        self.runs += 1;
        if !cache.flow.keeps() {
            return;
        }
        let deps = &rec.log.borrow()[from.deps..to.deps];
        let used = &self.used[from.used..to.used];
        if let Some(key) = cache.flow.keep_run(phase, of, origin, run, deps, used) {
            self.used.splice(from.used..to.used, [key]);
        }
    }

    fn flow_child(&mut self, phase: Phase, c: &Fragment, origin: Point, depth: usize) {
        self.work += 1;
        match phase {
            Phase::Backgrounds => self.block_background(c, origin, depth),
            Phase::Floats => self.float(c, origin, depth),
            Phase::Inlines => self.inline_level(c, origin, depth),
            Phase::Line => self.line_child(c, origin, depth),
            Phase::Layers => {}
        }
    }

    fn layer(&mut self, l: &Layer<'o>, depth: usize) {
        if l.real {
            self.stacking_context(l.frag, l.origin, l.clip.clone(), depth + 1);
            return;
        }
        let abs = l.frag.rect.translate(l.origin.x, l.origin.y);
        let clips = l.clip.push(self.list);
        let own = css_clip(l.frag, abs);
        if let Some(c) = own {
            self.list.push_clip(Shape::Rect(c));
        }
        self.atomic(l.frag, abs, depth + 1);
        if own.is_some() {
            self.list.pop();
        }
        for _ in 0..clips {
            self.list.pop();
        }
    }

    /// Collects positioned descendants and child stacking contexts of `f`.
    fn collect(
        &mut self,
        f: &'o BoxFragment,
        origin: Point,
        clip: Clip,
        out: &mut Vec<Entry<'o>>,
        depth: usize,
    ) {
        if depth > MAX_PAINT_DEPTH || !self.has_layers(f) {
            return;
        }
        let abs = f.rect.translate(origin.x, origin.y);
        let slots = f.abspos_slots.as_deref().map_or(&[][..], Vec::as_slice);
        self.collect_children(&f.children, slots, abs.origin(), clip, out, depth);
    }

    /// Whether [`Painter::collect`] may find something in `f`. (Elements
    /// of the top layer are layers whatever their style.)
    fn has_layers(&self, f: &BoxFragment) -> bool {
        let found = !self.top_layer.is_empty()
            || f.abspos_slots.is_some()
            || f.children.has(FragmentKinds::LAYERS);
        debug_assert!(found || !holds_layers(&f.children), "layers unknown");
        found
    }

    fn collect_children(
        &mut self,
        children: &'o [Fragment],
        slots: &[rustomium_layout::AbsposSlot],
        origin: Point,
        clip: Clip,
        out: &mut Vec<Entry<'o>>,
        depth: usize,
    ) {
        let push_slots = |at: &dyn Fn(usize) -> bool, out: &mut Vec<Entry<'o>>| {
            for s in slots {
                if at(s.index as usize) {
                    out.push(Entry::Slot((s.node, s.pseudo)));
                }
            }
        };
        for (i, c) in children.iter().enumerate() {
            push_slots(&|index| index == i, out);
            match c {
                Fragment::Box(b) => {
                    if b.in_slot
                        && b.is_abspos
                        && let Some(node) = b.node
                        && self.top_layer_index(b).is_none()
                    {
                        // Painted at its slot (stashed until it is reached).
                        let mut own = Vec::new();
                        self.collect_box(b, origin, clip.clone(), &mut own, depth);
                        self.stash.insert((node, b.pseudo), own);
                        self.stash_ops += 1;
                        continue;
                    }
                    self.collect_box(b, origin, clip.clone(), out, depth);
                }
                Fragment::Line(l) => {
                    if self.top_layer.is_empty() && !l.children.has(FragmentKinds::LAYERS) {
                        continue;
                    }
                    let abs = l.rect.translate(origin.x, origin.y);
                    self.collect_children(
                        &l.children,
                        &[],
                        abs.origin(),
                        clip.clone(),
                        out,
                        depth + 1,
                    );
                }
                Fragment::Text(_) => {}
            }
        }
        push_slots(&|index| index >= children.len(), out);
    }

    fn collect_box(
        &mut self,
        b: &'o BoxFragment,
        origin: Point,
        clip: Clip,
        out: &mut Vec<Entry<'o>>,
        depth: usize,
    ) {
        // Top-layer boxes paint last, bottom-most first, each `::backdrop`
        // just below its element, unclipped.
        if let Some(i) = self.top_layer_index(b) {
            out.push(Entry::Layer(Layer {
                frag: b,
                origin,
                clip: Clip::default(),
                z: i,
                real: true,
                escapes: false,
            }));
            return;
        }
        if creates_stacking_context(b) {
            out.push(Entry::Layer(Layer {
                frag: b,
                origin,
                clip,
                z: b.style.z_index.unwrap_or(0),
                real: true,
                escapes: false,
            }));
            return;
        }
        if is_positioned(b) && b.kind != BoxFragmentKind::Inline {
            out.push(Entry::Layer(Layer {
                frag: b,
                origin,
                clip: clip.clone(),
                z: 0,
                real: false,
                escapes: false,
            }));
        }
        if !self.has_layers(b) {
            return;
        }
        let abs = b.rect.translate(origin.x, origin.y);
        let child_clip = if let Some((id, painted)) = scroller(b) {
            // The clips so far, then the scroller's own, then its group.
            let pr = snap(abs, self.options.scale()).deflate(b.border);
            let mut steps = clip.steps.as_deref().cloned().unwrap_or_default();
            let rect = clip.rect.map_or(pr, |c| c.intersect(&pr));
            steps.push(ClipStep::Clip(Shape::Rect(grect(rect))));
            for s in clip.rounded.iter().flat_map(|r| r.iter()) {
                steps.push(ClipStep::Clip(s.clone()));
            }
            if let shape @ Shape::RoundedRect(..) = Self::clip_shape(b, abs, self.options.scale()) {
                steps.push(ClipStep::Clip(shape));
            }
            steps.push(ClipStep::Scroller(id, painted));
            Clip {
                steps: Some(std::rc::Rc::new(steps)),
                rect: None,
                rounded: None,
            }
        } else if b.clips_overflow() {
            let pr = clip_axes(b, snap(abs, self.options.scale()).deflate(b.border));
            let mut c = Clip {
                steps: clip.steps,
                rect: Some(clip.rect.map_or(pr, |c| c.intersect(&pr))),
                rounded: clip.rounded,
            };
            if let shape @ Shape::RoundedRect(..) = Self::clip_shape(b, abs, self.options.scale()) {
                let mut v = c.rounded.as_deref().cloned().unwrap_or_default();
                v.push(shape);
                c.rounded = Some(std::rc::Rc::new(v));
            }
            c
        } else {
            clip
        };
        self.collect(b, origin, child_clip, out, depth + 1);
    }

    /// The layers of `entries`, slots replaced by the stashed layers of
    /// their boxes (the slot of a box not painted at its slot is dropped).
    /// A box's fragment is in its containing block, which is collected
    /// before or with the box's parent (the slot).
    fn fill_slots(
        &mut self,
        entries: Vec<Entry<'o>>,
        escaping: &[SlotKey],
        out: &mut Vec<Layer<'o>>,
        depth: usize,
    ) {
        for e in entries {
            match e {
                Entry::Layer(l) => out.push(l),
                Entry::Slot(key) => {
                    if depth < MAX_PAINT_DEPTH
                        && let Some(own) = self.stash.remove(&key)
                    {
                        self.stash_ops += 1;
                        let start = out.len();
                        self.fill_slots(own, escaping, out, depth + 1);
                        if escaping.contains(&key) {
                            out[start..].iter_mut().for_each(|l| l.escapes = true);
                        }
                    }
                }
            }
        }
    }

    /// The paint order of a top-layer box (`None` for other boxes).
    fn top_layer_index(&self, b: &BoxFragment) -> Option<i32> {
        if self.top_layer.is_empty() {
            return None;
        }
        let node = b.node?;
        let backdrop = match b.pseudo {
            None => false,
            Some(rustomium_layout::PseudoElement::Backdrop) => true,
            Some(_) => return None,
        };
        let i = self.top_layer.iter().position(|&n| n == node)?;
        let i = i32::try_from(i).unwrap_or(0).min(1 << 20);
        Some(i32::MAX - (1 << 22) + i * 2 + i32::from(!backdrop))
    }

    /// Paints a box atomically (as for floats and inline-blocks): its
    /// decorations and contents; positioned descendants are hoisted.
    fn atomic(&mut self, b: &BoxFragment, abs: Rect, depth: usize) {
        if depth > MAX_PAINT_DEPTH {
            return;
        }
        self.box_decorations(b, abs);
        let pushes = self.push_overflow_clip(b, abs);
        self.contents(b, abs, depth);
        for _ in 0..pushes {
            self.list.pop();
        }
    }

    /// The three in-flow phases for the descendants of `b` (at `abs`).
    fn contents(&mut self, b: &BoxFragment, abs: Rect, depth: usize) {
        if b.kind == BoxFragmentKind::Replaced {
            self.replaced(b, abs);
        }
        self.flow(Phase::Backgrounds, &b.children, abs.origin(), depth);
        self.collapsed_borders(b, abs);
        self.flow(Phase::Floats, &b.children, abs.origin(), depth);
        self.flow(Phase::Inlines, &b.children, abs.origin(), depth);
    }

    fn skip(b: &BoxFragment) -> bool {
        creates_stacking_context(b) || (is_positioned(b) && b.kind != BoxFragmentKind::Inline)
    }

    fn block_background(&mut self, c: &Fragment, origin: Point, depth: usize) {
        let Fragment::Box(b) = c else {
            return;
        };
        if Self::skip(b)
            || b.is_float
            || b.is_atomic_inline
            || b.is_flex_or_grid_item()
            || b.kind == BoxFragmentKind::Inline
        {
            return;
        }
        let abs = b.rect.translate(origin.x, origin.y);
        self.box_decorations(b, abs);
        if b.kind == BoxFragmentKind::Replaced {
            self.replaced(b, abs);
        }
        let pushes = self.push_overflow_clip(b, abs);
        self.flow(Phase::Backgrounds, &b.children, abs.origin(), depth + 1);
        self.collapsed_borders(b, abs);
        for _ in 0..pushes {
            self.list.pop();
        }
    }

    fn float(&mut self, c: &Fragment, origin: Point, depth: usize) {
        let Fragment::Box(b) = c else {
            return;
        };
        if Self::skip(b)
            || b.is_atomic_inline
            || b.is_flex_or_grid_item()
            || b.kind == BoxFragmentKind::Inline
        {
            return;
        }
        let abs = b.rect.translate(origin.x, origin.y);
        if b.is_float {
            self.atomic(b, abs, depth + 1);
            return;
        }
        let pushes = self.push_overflow_clip(b, abs);
        self.flow(Phase::Floats, &b.children, abs.origin(), depth + 1);
        for _ in 0..pushes {
            self.list.pop();
        }
    }

    fn inline_level(&mut self, c: &Fragment, origin: Point, depth: usize) {
        match c {
            Fragment::Box(b) => {
                if Self::skip(b)
                    || b.is_float
                    || b.is_atomic_inline
                    || b.kind == BoxFragmentKind::Inline
                {
                    return;
                }
                let abs = b.rect.translate(origin.x, origin.y);
                if b.is_flex_or_grid_item() {
                    // Flex items paint like inline-blocks (CSS Flexbox 1 §5.4).
                    self.atomic(b, abs, depth + 1);
                    return;
                }
                let pushes = self.push_overflow_clip(b, abs);
                self.flow(Phase::Inlines, &b.children, abs.origin(), depth + 1);
                for _ in 0..pushes {
                    self.list.pop();
                }
            }
            Fragment::Line(l) => {
                let abs = l.rect.translate(origin.x, origin.y);
                self.flow(Phase::Line, &l.children, abs.origin(), depth + 1);
            }
            Fragment::Text(_) => {}
        }
    }

    fn line_child(&mut self, c: &Fragment, origin: Point, depth: usize) {
        match c {
            Fragment::Text(t) => self.text(t, origin),
            Fragment::Box(b) => {
                if Self::skip(b) {
                    return;
                }
                let abs = b.rect.translate(origin.x, origin.y);
                if b.kind == BoxFragmentKind::Inline {
                    self.box_decorations(b, abs);
                    self.flow(Phase::Line, &b.children, abs.origin(), depth + 1);
                } else {
                    self.atomic(b, abs, depth + 1);
                }
            }
            Fragment::Line(l) => {
                let abs = l.rect.translate(origin.x, origin.y);
                self.flow(Phase::Line, &l.children, abs.origin(), depth + 1);
            }
        }
    }

    fn replaced(&mut self, b: &BoxFragment, abs: Rect) {
        if b.style.visibility != Visibility::Visible {
            return;
        }
        let content = snap(abs, self.options.scale())
            .deflate(b.border)
            .deflate(b.padding);
        if content.is_empty() {
            return;
        }
        if let (Some(provider), Some(node)) = (self.options.images, b.node)
            && let Some(video) = provider.video(node)
        {
            self.video(b, abs, content, video, provider.image(node));
            // `<video controls>`: the control bar over the video.
            if let Some(widgets) = self.options.widgets {
                widgets.paint_widget(
                    node,
                    &b.style,
                    grect(snap(abs, self.options.scale())),
                    grect(content),
                    self.list,
                );
            }
            return;
        }
        if let (Some(widgets), Some(node)) = (self.options.widgets, b.node)
            && widgets.paint_widget(
                node,
                &b.style,
                grect(snap(abs, self.options.scale())),
                grect(content),
                self.list,
            )
        {
            return;
        }
        if let (Some(provider), Some(node)) = (self.options.images, b.node) {
            // Vector content (inline SVG, SVG images): an image's natural
            // size (from its raster) places it with `object-fit`.
            let raster = provider.image(node);
            let dest = raster.as_ref().map_or(content, |i| {
                object_rect(&b.style, content, i.width() as f32, i.height() as f32)
            });
            if let Some(v) = provider.vector_image(node, dest.width, dest.height) {
                // Images are clipped to the content box; inline SVG clips
                // itself according to `overflow`.
                if raster.is_some() {
                    self.list.push_clip(Shape::Rect(grect(content)));
                }
                self.list.push_transform(Affine::translate(dest.x, dest.y));
                self.list.push_list(v);
                self.list.pop();
                if raster.is_some() {
                    self.list.pop();
                }
                return;
            }
        }
        if let (Some(provider), Some(node)) = (self.options.images, b.node)
            && let Some(image) = provider.image(node)
        {
            let dest = object_rect(
                &b.style,
                content,
                image.width() as f32,
                image.height() as f32,
            );
            let clipped = dest.x < content.x - 0.01
                || dest.y < content.y - 0.01
                || dest.right() > content.right() + 0.01
                || dest.bottom() > content.bottom() + 0.01;
            if clipped {
                self.list.push_clip(Shape::Rect(grect(content)));
            }
            if matches!(
                b.style.image_rendering,
                rustomium_style::computed::ImageRendering::Pixelated
                    | rustomium_style::computed::ImageRendering::CrispEdges
            ) {
                let r = grect(dest);
                self.list
                    .tiled_image(image, r, r, rustomium_gfx::ImageSmoothing::Pixelated);
            } else {
                self.list.image(image, grect(dest));
            }
            if clipped {
                self.list.pop();
            }
            return;
        }
        let is_img = b.node.is_some()
            && b.style.display != rustomium_style::computed::Display::None
            && content.width > 2.0
            && content.height > 2.0;
        if is_img {
            // Placeholder: a light outline until images are decoded.
            let r = GRect::new(
                content.x + 0.5,
                content.y + 0.5,
                content.right() - 0.5,
                content.bottom() - 0.5,
            );
            self.list.stroke(
                Shape::Rect(r),
                Color::rgb(0xbb, 0xbb, 0xbb),
                StrokeStyle::new(1.0),
            );
        }
    }

    /// A `<video>`'s content (docs/design-media.md §5.3): the poster frame
    /// while the element represents it, else a video item for its player
    /// with `dest`/`src` from `object-fit` / `object-position` (the part
    /// outside the content box cut from both), clipped to the rounded
    /// content box. Nothing is drawn behind it (browsers paint no black
    /// bars: letterboxing shows the background).
    fn video(
        &mut self,
        b: &BoxFragment,
        abs: Rect,
        content: Rect,
        video: VideoPaint,
        poster: Option<Image>,
    ) {
        let smoothing = if matches!(
            b.style.image_rendering,
            rustomium_style::computed::ImageRendering::Pixelated
                | rustomium_style::computed::ImageRendering::CrispEdges
        ) {
            rustomium_gfx::ImageSmoothing::Pixelated
        } else {
            rustomium_gfx::ImageSmoothing::Smooth
        };
        let rad = radii(&b.style, snap(abs, self.options.scale()));
        let rounded = !rad.is_zero();
        if rounded {
            let (bw, p) = (b.border, b.padding);
            let inner = rad.shrink(Insets::new(
                bw.top + p.top,
                bw.right + p.right,
                bw.bottom + p.bottom,
                bw.left + p.left,
            ));
            self.list
                .push_clip(Shape::RoundedRect(grect(content), inner));
        }
        let (nw, nh) = video.natural;
        let poster = poster.filter(|_| video.poster || video.player == 0 || nw == 0 || nh == 0);
        if let Some(image) = poster {
            let dest = object_rect(
                &b.style,
                content,
                image.width() as f32,
                image.height() as f32,
            );
            let clipped = !rounded
                && (dest.x < content.x - 0.01
                    || dest.y < content.y - 0.01
                    || dest.right() > content.right() + 0.01
                    || dest.bottom() > content.bottom() + 0.01);
            if clipped {
                self.list.push_clip(Shape::Rect(grect(content)));
            }
            if smoothing == rustomium_gfx::ImageSmoothing::Pixelated {
                let r = grect(dest);
                self.list.tiled_image(image, r, r, smoothing);
            } else {
                self.list.image(image, grect(dest));
            }
            if clipped {
                self.list.pop();
            }
        } else if video.player != 0
            && nw > 0
            && nh > 0
            && let Some((dest, src)) = video_rects(&b.style, content, nw, nh)
        {
            self.list
                .video(video.player, grect(dest), grect(src), (nw, nh), smoothing);
        }
        if rounded {
            self.list.pop();
        }
    }

    /// Records what the decorations of `b` depend on besides itself.
    fn note_decorations(&self, b: &BoxFragment) {
        let Some((_, rec)) = &self.cache else { return };
        let layers = &b.style.backgrounds.background;
        if !layers.is_none() && layers.any_fixed() {
            rec.note(cache::Dep::Viewport(self.viewport));
        }
        if let Some(n) = b.node
            && !self.legend_gaps.is_empty()
            && let gap @ Some(_) = self.legend_gaps.get(&n).copied()
        {
            rec.note(cache::Dep::Legend(n, gap));
        }
        // (How the shadows of an inline box are sliced depends on its
        // other fragments.)
        if self.inline_shadows.slices(b) {
            rec.note(cache::Dep::Opaque);
        }
    }

    /// Background and borders of a box.
    fn box_decorations(&mut self, b: &BoxFragment, abs: Rect) {
        self.note_decorations(b);
        if let Some(gap) = b.node.and_then(|n| self.legend_gaps.get(&n).copied()) {
            // A fieldset with a rendered legend: the box starts at the
            // border line, and the top border is interrupted by the legend.
            let shifted = Rect::new(
                abs.x,
                abs.y + gap.border_offset,
                abs.width,
                (abs.height - gap.border_offset).max(0.0),
            );
            let band = shifted.y + b.border.top;
            let (gx0, gx1) = (abs.x + gap.x0, abs.x + gap.x1);
            let mut clip = Path::new();
            for r in [
                GRect::new(abs.x - 1.0, abs.y - 1.0, gx0, abs.bottom() + 1.0),
                GRect::new(gx1, abs.y - 1.0, abs.right() + 1.0, abs.bottom() + 1.0),
                GRect::new(gx0, band, gx1, abs.bottom() + 1.0),
            ] {
                if r.width() > 0.0 && r.height() > 0.0 {
                    clip.extend(&Path::rect(r));
                }
            }
            self.list.push_clip(Shape::Path(clip));
            self.box_decorations_plain(b, shifted);
            self.list.pop();
            return;
        }
        self.box_decorations_plain(b, abs);
    }

    /// Background and borders of a box (no fieldset legend gap).
    fn box_decorations_plain(&mut self, b: &BoxFragment, abs: Rect) {
        let abs = snap(abs, self.options.scale());
        let style = &b.style;
        if style.visibility != Visibility::Visible || abs.width < 0.0 || abs.height < 0.0 {
            return;
        }
        let rad = if b.kind == BoxFragmentKind::Inline {
            CornerRadii::ZERO
        } else {
            radii(style, abs)
        };
        let slice = self.inline_shadows.next(b);
        background::paint_outer_shadows(self.list, b, abs, rad, slice);
        if !b.background_propagated && !abs.is_empty() && !self.options.skip_backgrounds {
            let bg = self.bg();
            background::paint_background(self.list, b, abs, rad, &bg);
        }
        background::paint_inset_shadows(self.list, b, abs, rad);
        if !b.borders_collapsed {
            self.borders(b, abs, rad);
        }
        self.outline(b, abs, rad);
    }

    /// The outline (CSS UI 4 §5.1): a border-style line around the border
    /// box, outset by `outline-offset`. `outline-style: auto` is the focus
    /// ring, drawn by the embedder.
    fn outline(&mut self, b: &BoxFragment, abs: Rect, rad: CornerRadii) {
        let o = b.style.outline;
        let rustomium_style::outline::OutlineStyle::Border(st) = o.style else {
            return;
        };
        let w = o.used_width();
        if w <= 0.0 || b.kind == BoxFragmentKind::Inline && abs.is_empty() {
            return;
        }
        let c = color(o.color.unwrap_or(b.style.color));
        let grow = o.offset + w / 2.0;
        let r = grect(abs).inflate(grow, grow);
        if r.width() <= 0.0 || r.height() <= 0.0 {
            return;
        }
        let g = grow.max(0.0);
        let radii = CornerRadii {
            top_left: rad.top_left + g,
            top_right: rad.top_right + g,
            bottom_right: rad.bottom_right + g,
            bottom_left: rad.bottom_left + g,
        };
        let mut stroke = StrokeStyle::new(w);
        match st {
            BorderStyle::Dotted => {
                stroke.cap = LineCap::Round;
                stroke.dashes = vec![w * 0.01, w * 2.0];
            }
            BorderStyle::Dashed => stroke.dashes = vec![w * 3.0, w * 3.0],
            _ => {}
        }
        let has_radius = rad.top_left > 0.0
            || rad.top_right > 0.0
            || rad.bottom_right > 0.0
            || rad.bottom_left > 0.0;
        let shape = if has_radius {
            Shape::RoundedRect(r, radii)
        } else {
            Shape::Rect(r)
        };
        self.list.stroke(shape, c, stroke);
    }

    fn borders(&mut self, b: &BoxFragment, abs: Rect, rad: CornerRadii) {
        let w = b.border;
        if w.top <= 0.0 && w.right <= 0.0 && w.bottom <= 0.0 && w.left <= 0.0 {
            return;
        }
        let s = &b.style.border;
        let sides = [
            (w.top, s.top.style, s.top.color),
            (w.right, s.right.style, s.right.color),
            (w.bottom, s.bottom.style, s.bottom.color),
            (w.left, s.left.style, s.left.color),
        ];
        // Solid-like sides go through the border primitive; dashed/dotted are stroked.
        let mut widths = [0.0f32; 4];
        let mut colors = [Color::TRANSPARENT; 4];
        let mut inner: Option<([f32; 4], [Color; 4])> = None;
        for (i, &(width, st, c)) in sides.iter().enumerate() {
            if width <= 0.0 {
                continue;
            }
            let base = color(c);
            // Top/left are the "upper-left" sides for 3D styles.
            let upper = i == 0 || i == 3;
            match st {
                BorderStyle::Solid | BorderStyle::Hidden | BorderStyle::None => {
                    widths[i] = width;
                    colors[i] = base;
                }
                BorderStyle::Inset | BorderStyle::Outset => {
                    let dark = (st == BorderStyle::Inset) == upper;
                    widths[i] = width;
                    colors[i] = if dark { shade(base, 0.6) } else { base };
                }
                BorderStyle::Double => {
                    if width >= 3.0 {
                        let third = width / 3.0;
                        widths[i] = third;
                        colors[i] = base;
                        let e = inner.get_or_insert(([0.0; 4], [Color::TRANSPARENT; 4]));
                        e.0[i] = third;
                        e.1[i] = base;
                    } else {
                        widths[i] = width;
                        colors[i] = base;
                    }
                }
                BorderStyle::Groove | BorderStyle::Ridge => {
                    let half = width / 2.0;
                    let dark_outer = (st == BorderStyle::Groove) == upper;
                    widths[i] = half;
                    colors[i] = if dark_outer { shade(base, 0.6) } else { base };
                    let e = inner.get_or_insert(([0.0; 4], [Color::TRANSPARENT; 4]));
                    e.0[i] = half;
                    e.1[i] = if dark_outer { base } else { shade(base, 0.6) };
                }
                BorderStyle::Dashed | BorderStyle::Dotted => {}
            }
        }
        if widths.iter().any(|&v| v > 0.0) {
            self.list.border(Border {
                rect: grect(abs),
                radii: rad,
                widths: Insets::new(widths[0], widths[1], widths[2], widths[3]),
                colors,
            });
        }
        if let Some((iw, ic)) = inner {
            // Inner ring: inset by the full width minus the inner part.
            let inset = |i: usize| sides[i].0 - iw[i];
            let r = abs.deflate(rustomium_layout::Edges::new(
                inset(0),
                inset(1),
                inset(2),
                inset(3),
            ));
            let rr = rad.shrink(Insets::new(inset(0), inset(1), inset(2), inset(3)));
            self.list.border(Border {
                rect: grect(r),
                radii: rr,
                widths: Insets::new(iw[0], iw[1], iw[2], iw[3]),
                colors: ic,
            });
        }
        // Dashed and dotted sides: stroke along the centre line.
        for (i, &(width, st, c)) in sides.iter().enumerate() {
            if width <= 0.0 || !matches!(st, BorderStyle::Dashed | BorderStyle::Dotted) {
                continue;
            }
            let half = width / 2.0;
            let (x0, y0, x1, y1) = match i {
                0 => (abs.x, abs.y + half, abs.right(), abs.y + half),
                1 => (abs.right() - half, abs.y, abs.right() - half, abs.bottom()),
                2 => (abs.x, abs.bottom() - half, abs.right(), abs.bottom() - half),
                _ => (abs.x + half, abs.y, abs.x + half, abs.bottom()),
            };
            let mut path = Path::new();
            path.move_to(x0, y0).line_to(x1, y1);
            let mut stroke = StrokeStyle::new(width);
            if st == BorderStyle::Dotted {
                stroke.cap = LineCap::Round;
                stroke.dashes = vec![width * 0.01, width * 2.0];
            } else {
                stroke.dashes = vec![width * 3.0, width * 3.0];
            }
            self.list.stroke(Shape::Path(path), color(c), stroke);
        }
    }

    /// The resolved borders of a table in the collapsing border model,
    /// painted above the table's cell backgrounds (CSS 2 §17.6.2).
    fn collapsed_borders(&mut self, b: &BoxFragment, abs: Rect) {
        if b.collapsed_border_segments().is_empty() || b.style.visibility != Visibility::Visible {
            return;
        }
        for seg in b.collapsed_border_segments() {
            let r = snap(seg.rect.translate(abs.x, abs.y), self.options.scale());
            if r.is_empty() {
                continue;
            }
            let c = color(seg.color);
            let thickness = if seg.horizontal { r.height } else { r.width };
            match seg.style {
                BorderStyle::None | BorderStyle::Hidden => {}
                BorderStyle::Dashed | BorderStyle::Dotted => {
                    let mut path = Path::new();
                    if seg.horizontal {
                        let y = r.y + r.height / 2.0;
                        path.move_to(r.x, y).line_to(r.right(), y);
                    } else {
                        let x = r.x + r.width / 2.0;
                        path.move_to(x, r.y).line_to(x, r.bottom());
                    }
                    let mut stroke = StrokeStyle::new(thickness);
                    if seg.style == BorderStyle::Dotted {
                        stroke.cap = LineCap::Round;
                        stroke.dashes = vec![thickness * 0.01, thickness * 2.0];
                    } else {
                        stroke.dashes = vec![thickness * 3.0, thickness * 3.0];
                    }
                    self.list.stroke(Shape::Path(path), c, stroke);
                }
                BorderStyle::Double if thickness >= 3.0 => {
                    let t = thickness / 3.0;
                    let (a, b2) = if seg.horizontal {
                        (
                            Rect::new(r.x, r.y, r.width, t),
                            Rect::new(r.x, r.bottom() - t, r.width, t),
                        )
                    } else {
                        (
                            Rect::new(r.x, r.y, t, r.height),
                            Rect::new(r.right() - t, r.y, t, r.height),
                        )
                    };
                    self.list.fill_rect(grect(a), c);
                    self.list.fill_rect(grect(b2), c);
                }
                BorderStyle::Inset | BorderStyle::Groove => {
                    self.list.fill_rect(grect(r), shade(c, 0.8));
                }
                _ => self.list.fill_rect(grect(r), c),
            }
        }
    }

    fn text(&mut self, t: &TextFragment, origin: Point) {
        if t.style.visibility != Visibility::Visible {
            return;
        }
        let abs = t.rect.translate(origin.x, origin.y);
        if t.style.writing_mode.is_vertical() {
            self.vertical_text(t, abs);
            return;
        }
        self.text_in(t, abs, None);
    }

    /// Text on a vertical line (CSS Writing Modes 4 §5): laid out as a
    /// horizontal run along the line, painted turned 90° clockwise
    /// (counter-clockwise for `sideways-lr`), with typographic-upright
    /// characters (`text-orientation: upright`, or CJK and the like with
    /// `mixed`) standing upright in the column.
    fn vertical_text(&mut self, t: &TextFragment, abs: Rect) {
        use rustomium_style::computed::{TextCombineUpright, TextOrientation, WritingMode};
        let wm = t.style.writing_mode;
        let sideways = matches!(wm, WritingMode::SidewaysRl | WritingMode::SidewaysLr);
        let (x, y, r, b) = (
            f64::from(abs.x),
            f64::from(abs.y),
            f64::from(abs.right()),
            f64::from(abs.bottom()),
        );
        let ccw = wm == WritingMode::SidewaysLr;
        let turn = if ccw {
            Affine([0.0, -1.0, 1.0, 0.0, x, b])
        } else {
            Affine([0.0, 1.0, -1.0, 0.0, r, y])
        };
        if !sideways && t.style.text_combine_upright == TextCombineUpright::All {
            // Combined horizontally in one em of the column, centred.
            let width = t
                .runs
                .iter()
                .flat_map(|run| run.glyphs.last().map(|g| g.x))
                .fold(0.0f32, f32::max)
                + t.style.font.size * 0.5;
            let natural = t.offsets.stops.last().map_or(width, |s| s.1).max(1.0);
            let room = abs.width.max(1.0);
            let sx = (room / natural).min(1.0);
            let w = natural * sx;
            let m = Affine::translate(abs.x + (abs.width - w) / 2.0, abs.y)
                * Affine::scale_non_uniform(sx, 1.0);
            self.list.push_transform(m);
            let base =
                (abs.height - (t.metrics.ascent + t.metrics.descent)) / 2.0 + t.metrics.ascent;
            self.glyphs(
                t,
                Rect::new(0.0, 0.0, natural, abs.height),
                base,
                color(t.style.color),
            );
            self.list.pop();
            return;
        }
        let upright_all = !sideways && t.style.text_orientation == TextOrientation::Upright;
        let mixed = !sideways && t.style.text_orientation == TextOrientation::Mixed;
        // Which glyphs stand upright (by the character they start).
        let char_at = |gx: f32| -> Option<char> {
            let stop = t
                .offsets
                .stops
                .iter()
                .filter(|s| s.1 <= gx + 0.01)
                .max_by(|a, b| a.1.total_cmp(&b.1))?;
            t.text.get(stop.0 as usize..)?.chars().next()
        };
        let upright = |gx: f32| upright_all || (mixed && char_at(gx).is_some_and(is_upright_char));
        // Turned glyphs stand on their alphabetic baseline: below the
        // central one by half the difference of ascent and descent.
        let shift = if wm == WritingMode::VerticalRl || wm == WritingMode::VerticalLr {
            if t.style.text_orientation == TextOrientation::Sideways {
                0.0
            } else {
                (t.metrics.ascent - t.metrics.descent) / 2.0
            }
        } else {
            0.0
        };
        let logical = Rect::new(0.0, shift, abs.height, abs.width);
        if !upright_all && !(mixed && t.text.chars().any(is_upright_char)) {
            self.list.push_transform(turn);
            self.text_in(t, logical, Some(ccw));
            self.list.pop();
            return;
        }
        let mut turned = t.clone();
        let mut xs: Vec<f32> = Vec::new();
        for run in &mut turned.runs {
            run.glyphs.retain(|g| {
                xs.push(g.x);
                !upright(g.x)
            });
        }
        xs.sort_by(f32::total_cmp);
        if turned.runs.iter().any(|r| !r.glyphs.is_empty()) {
            self.list.push_transform(turn);
            self.text_in(&turned, logical, Some(ccw));
            self.list.pop();
        }
        let brush = color(t.style.color);
        let (asc, desc) = (t.metrics.ascent, t.metrics.descent);
        for run in &t.runs {
            for g in run.glyphs.iter().filter(|g| upright(g.x)) {
                let next = xs.iter().copied().find(|&x| x > g.x + 0.01);
                let adv = next.unwrap_or(abs.height) - g.x;
                let gy = abs.y + g.x + (adv - (asc + desc)) / 2.0 + asc;
                let gx = abs.x + (abs.width - adv) / 2.0;
                for sh in t.style.text_shadow.iter().rev() {
                    if sh.color.is_transparent() {
                        continue;
                    }
                    self.list.glyph_run(GlyphRun {
                        font: run.font.clone(),
                        size: run.size,
                        origin: GPoint::new(gx + sh.offset_x, gy + sh.offset_y),
                        glyphs: vec![Glyph {
                            id: g.id,
                            x: 0.0,
                            y: 0.0,
                        }],
                        brush: color(sh.color).into(),
                    });
                }
                self.list.glyph_run(GlyphRun {
                    font: run.font.clone(),
                    size: run.size,
                    origin: GPoint::new(gx, gy),
                    glyphs: vec![Glyph {
                        id: g.id,
                        x: 0.0,
                        y: 0.0,
                    }],
                    brush: brush.into(),
                });
            }
        }
    }

    /// `turned`: painted turned clockwise (`Some(false)`) or
    /// counter-clockwise: shadow offsets stay physical.
    fn text_in(&mut self, t: &TextFragment, abs: Rect, turned: Option<bool>) {
        let baseline = abs.y + t.baseline;
        background::paint_text_shadows(self.list, t, abs.x, baseline, turned);
        // Underlines and overlines are painted below the text, line-through above.
        for d in t.decorations.iter() {
            if d.line.underline {
                let off = t.metrics.underline_offset.max(1.0);
                self.decoration_line(abs.x, abs.width, baseline + off, t, d.style, d.color);
            }
            if d.line.overline {
                self.decoration_line(
                    abs.x,
                    abs.width,
                    baseline - t.metrics.ascent,
                    t,
                    d.style,
                    d.color,
                );
            }
        }
        // Highlights (selection, find matches): backgrounds below the text,
        // recoloured glyphs above it.
        let highlights: Vec<(GRect, Option<Color>)> = match (self.options.widgets, t.node) {
            (Some(w), Some(node)) if t.pseudo.is_none() && !t.offsets.stops.is_empty() => {
                let (d0, d1) = t.offsets.data_range();
                w.text_highlights(node)
                    .into_iter()
                    .filter(|h| h.end > d0 && h.start < d1)
                    .filter_map(|h| {
                        let s = t.offsets.text_offset(h.start.max(d0)).unwrap_or(0);
                        let e = t.offsets.text_offset(h.end.min(d1)).unwrap_or(t.text.len());
                        let (x0, x1) = (t.offsets.caret_x(s), t.offsets.caret_x(e));
                        let (x0, x1) = (x0.min(x1), x0.max(x1));
                        (x1 > x0).then(|| {
                            let r = GRect::new(abs.x + x0, abs.y, abs.x + x1, abs.bottom());
                            self.list.fill_rect(r, h.background);
                            (r, h.color)
                        })
                    })
                    .collect()
            }
            _ => Vec::new(),
        };
        self.glyphs(t, abs, baseline, color(t.style.color));
        self.text_stroke(t, abs, baseline);
        for (r, c) in highlights {
            if let Some(c) = c {
                self.list.push_clip(Shape::Rect(r));
                self.glyphs(t, abs, baseline, c);
                self.list.pop();
            }
        }
        for d in t.decorations.iter() {
            if d.line.line_through {
                let y = baseline - t.metrics.x_height / 2.0;
                self.decoration_line(abs.x, abs.width, y, t, d.style, d.color);
            }
        }
    }

    /// `-webkit-text-stroke`: the glyph outlines stroked (centred) over
    /// the fill.
    fn text_stroke(&mut self, t: &TextFragment, abs: Rect, baseline: f32) {
        let width = t.style.text_stroke_width;
        if !(width > 0.0 && width.is_finite()) {
            return;
        }
        let c = color(t.style.text_stroke_color.unwrap_or(t.style.color));
        for run in &t.runs {
            if run.glyphs.is_empty() || run.font.is_unseen() {
                continue;
            }
            let mut path = Path::new();
            run.font.glyph_outlines(
                run.size,
                run.glyphs
                    .iter()
                    .map(|g| (g.id, abs.x + g.x, baseline + g.y)),
                &mut |cmd| {
                    use rustomium_text::OutlineCommand as O;
                    match cmd {
                        O::MoveTo(x, y) => {
                            path.move_to(x, y);
                        }
                        O::LineTo(x, y) => {
                            path.line_to(x, y);
                        }
                        O::QuadTo(cx, cy, x, y) => {
                            path.quad_to(cx, cy, x, y);
                        }
                        O::CurveTo(c1x, c1y, c2x, c2y, x, y) => {
                            path.curve_to(c1x, c1y, c2x, c2y, x, y);
                        }
                        O::Close => {
                            path.close();
                        }
                    }
                },
            );
            if path.is_empty() {
                continue;
            }
            let skew = run
                .font
                .synthetic_skew()
                .filter(|s| s.is_finite() && *s != 0.0);
            if let Some(deg) = skew {
                let o = Affine::translate(abs.x, baseline)
                    * Affine::skew(-deg.to_radians(), 0.0)
                    * Affine::translate(-abs.x, -baseline);
                self.list.push_transform(o);
            }
            let mut style = StrokeStyle::new(width);
            style.join = rustomium_gfx::LineJoin::Round;
            self.list.stroke(Shape::Path(path), c, style);
            if skew.is_some() {
                self.list.pop();
            }
        }
    }

    fn glyphs(&mut self, t: &TextFragment, abs: Rect, baseline: f32, brush: Color) {
        for run in &t.runs {
            if run.glyphs.is_empty() {
                continue;
            }
            // Synthetic oblique (no italic face available): skew about the baseline.
            let skew = run
                .font
                .synthetic_skew()
                .filter(|s| s.is_finite() && *s != 0.0);
            if let Some(deg) = skew {
                let o = Affine::translate(abs.x, baseline)
                    * Affine::skew(-deg.to_radians(), 0.0)
                    * Affine::translate(-abs.x, -baseline);
                self.list.push_transform(o);
            }
            self.list.glyph_run(GlyphRun {
                font: run.font.clone(),
                size: run.size,
                origin: GPoint::new(abs.x, baseline),
                glyphs: run
                    .glyphs
                    .iter()
                    .map(|g| Glyph {
                        id: g.id,
                        x: g.x,
                        y: g.y,
                    })
                    .collect(),
                brush: brush.into(),
            });
            if skew.is_some() {
                self.list.pop();
            }
        }
    }

    fn decoration_line(
        &mut self,
        x: f32,
        width: f32,
        y: f32,
        t: &TextFragment,
        style: TextDecorationStyle,
        c: Rgba,
    ) {
        if width <= 0.0 {
            return;
        }
        let th = t.metrics.underline_thickness.max(1.0);
        let c = color(c);
        match style {
            TextDecorationStyle::Solid => {
                self.list
                    .fill_rect(GRect::new(x, y - th / 2.0, x + width, y + th / 2.0), c);
            }
            TextDecorationStyle::Double => {
                self.list
                    .fill_rect(GRect::new(x, y - th / 2.0, x + width, y + th / 2.0), c);
                let y2 = y + th * 2.0;
                self.list
                    .fill_rect(GRect::new(x, y2 - th / 2.0, x + width, y2 + th / 2.0), c);
            }
            TextDecorationStyle::Dotted | TextDecorationStyle::Dashed => {
                let mut path = Path::new();
                path.move_to(x, y).line_to(x + width, y);
                let mut stroke = StrokeStyle::new(th);
                if style == TextDecorationStyle::Dotted {
                    stroke.cap = LineCap::Round;
                    stroke.dashes = vec![th * 0.01, th * 2.0];
                } else {
                    stroke.dashes = vec![th * 3.0, th * 2.0];
                }
                self.list.stroke(Shape::Path(path), c, stroke);
            }
            TextDecorationStyle::Wavy => {
                let amp = th * 1.5;
                let step = th * 3.0;
                let mut path = Path::new();
                path.move_to(x, y);
                let mut cx = x;
                let mut up = true;
                let mut guard = 0;
                while cx < x + width && guard < 100_000 {
                    let nx = (cx + step).min(x + width);
                    let cy = if up { y - amp } else { y + amp };
                    path.quad_to((cx + nx) / 2.0, cy, nx, y);
                    cx = nx;
                    up = !up;
                    guard += 1;
                }
                self.list.stroke(Shape::Path(path), c, StrokeStyle::new(th));
            }
        }
    }
}

/// Whether `c` is typographically upright in vertical text with
/// `text-orientation: mixed` (Unicode UTR #50 `U` / `Tu`, simplified to
/// the main blocks).
fn is_upright_char(c: char) -> bool {
    matches!(c as u32,
        0x00A7 | 0x00A9 | 0x00AE | 0x00B1 | 0x00BC..=0x00BE | 0x00D7 | 0x00F7
        | 0x02EA..=0x02EB
        | 0x1100..=0x11FF
        | 0x1401..=0x167F
        | 0x18B0..=0x18FF
        | 0x2016 | 0x2020..=0x2021 | 0x2030..=0x2031 | 0x203B..=0x203C | 0x2042
        | 0x2047..=0x2049 | 0x2051
        | 0x20DD..=0x20E0 | 0x20E2..=0x20E4
        | 0x2100..=0x2101 | 0x2103..=0x2109 | 0x210F | 0x2113..=0x2114 | 0x2116..=0x2117
        | 0x211E..=0x2123 | 0x2125 | 0x2127 | 0x2129 | 0x212E | 0x2135..=0x213F
        | 0x2145..=0x214A | 0x214C..=0x214D | 0x214F..=0x2189
        | 0x2300..=0x2307 | 0x230C..=0x231F | 0x2324..=0x2328 | 0x232B
        | 0x237D..=0x239A | 0x23BE..=0x23CD | 0x23CF | 0x23D1..=0x23DB | 0x23E2..=0x2422
        | 0x2424..=0x24FF
        | 0x25A0..=0x2619 | 0x2620..=0x2767 | 0x2776..=0x2793
        | 0x2B12..=0x2B2F | 0x2B50..=0x2B59 | 0x2BB8..=0x2BFF
        | 0x2E80..=0x3007 | 0x3012..=0x3013 | 0x3020..=0x302F | 0x3031..=0x309F
        | 0x30A1..=0x30FB | 0x30FD..=0xA4CF
        | 0xA960..=0xA97F | 0xAC00..=0xD7FF
        | 0xE000..=0xFAFF | 0xFE10..=0xFE1F | 0xFE30..=0xFE48 | 0xFE50..=0xFE57
        | 0xFE5F..=0xFE62 | 0xFE67..=0xFE6F
        | 0xFF01..=0xFF07 | 0xFF0A..=0xFF0C | 0xFF0E..=0xFF19 | 0xFF1F..=0xFF3A
        | 0xFF3C | 0xFF3E | 0xFF40..=0xFF5A | 0xFFE0..=0xFFE2 | 0xFFE4..=0xFFE7
        | 0x1F000..=0x1FAFF | 0x20000..=0x3FFFD
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn colour_conversion() {
        assert_eq!(color(Rgba::rgb8(10, 20, 30)), Color::rgb(10, 20, 30));
        assert_eq!(color(Rgba::TRANSPARENT).a, 0);
    }

    #[test]
    fn video_rects_follow_object_fit() {
        use rustomium_style::computed::ObjectFit;
        let content = Rect::new(10.0, 20.0, 400.0, 300.0);
        let mut style = ComputedValues::initial();
        // `contain` (the UA default for video): letterboxed, centred.
        style.object_fit = ObjectFit::Contain;
        let (dest, src) = video_rects(&style, content, 1600, 900).unwrap();
        assert_eq!(dest, Rect::new(10.0, 57.5, 400.0, 225.0));
        assert_eq!(src, Rect::new(0.0, 0.0, 1600.0, 900.0));
        // `cover`: fills the box, the frame's sides cut off.
        style.object_fit = ObjectFit::Cover;
        let (dest, src) = video_rects(&style, content, 1600, 900).unwrap();
        assert_eq!(dest, content);
        assert!((src.x - 200.0).abs() < 0.01, "{src:?}");
        assert!((src.width - 1200.0).abs() < 0.01, "{src:?}");
        assert_eq!((src.y, src.height), (0.0, 900.0));
        // `fill`: stretched.
        style.object_fit = ObjectFit::Fill;
        let (dest, src) = video_rects(&style, content, 1600, 900).unwrap();
        assert_eq!((dest, src), (content, Rect::new(0.0, 0.0, 1600.0, 900.0)));
        // `none`: natural size, centred, cut to the box.
        style.object_fit = ObjectFit::None;
        let (dest, src) = video_rects(&style, content, 800, 200).unwrap();
        assert_eq!(dest, Rect::new(10.0, 70.0, 400.0, 200.0));
        assert_eq!(src, Rect::new(200.0, 0.0, 400.0, 200.0));
    }
}
