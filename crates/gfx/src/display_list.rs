//! The display list: a flat, ordered list of drawing primitives.
//!
//! The future paint crate (walking the fragment tree in CSS painting order)
//! and the browser UI both emit a [`DisplayList`]. It is rendered by
//! [`crate::CpuRenderer`] (headless/CI) or the window renderer,
//! which share one encoder so both paths produce the same picture.
//!
//! Coordinates are logical pixels; the renderer applies the device scale factor.
//! Stack items (`PushClip`, `PushMask`, `PushOpacity`, `PushBlend`, `PushTransform`,
//! `PushScrollOffset`, `PushSticky`, `PushFixed`, `PushScroller`,
//! `PushScrollerOffsets`) must be balanced by `Pop`.

use serde::{Deserialize, Serialize};
use std::fmt;
use std::sync::{Arc, OnceLock};

use vello::kurbo;

use rustomium_text::{Font, ShapedText};

use crate::geom::{Affine, Color, CornerRadii, Insets, Point, Rect, Vec2};
use crate::image::Image;
use crate::path::Path;
use crate::scroll::{ScrollerGroup, ScrollerOffsets};
use crate::sticky::StickyConstraint;

/// A geometric shape that can be filled, stroked or used as a clip.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum Shape {
    /// An axis-aligned rectangle.
    Rect(Rect),
    /// A rectangle with per-corner radii.
    RoundedRect(Rect, CornerRadii),
    /// An ellipse inscribed in the rectangle.
    Ellipse(Rect),
    /// An arbitrary path.
    Path(Path),
}

impl Shape {
    /// Converts to a path.
    pub fn to_path(&self) -> Path {
        match self {
            Shape::Rect(r) => Path::rect(*r),
            Shape::RoundedRect(r, radii) => Path::rounded_rect(*r, *radii),
            Shape::Ellipse(r) => Path::ellipse(*r),
            Shape::Path(p) => p.clone(),
        }
    }
}

/// A colour stop of a gradient.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct GradientStop {
    /// Position along the gradient (0–1).
    pub offset: f32,
    /// Colour at this position.
    pub color: Color,
}

impl GradientStop {
    /// Creates a stop.
    pub const fn new(offset: f32, color: Color) -> Self {
        Self { offset, color }
    }
}

/// How a shape is painted.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum Brush {
    /// A solid colour.
    Solid(Color),
    /// A linear gradient between two points.
    LinearGradient {
        /// Start point (offset 0).
        start: Point,
        /// End point (offset 1).
        end: Point,
        /// Colour stops, sorted by offset.
        stops: Vec<GradientStop>,
    },
    /// A radial gradient.
    RadialGradient {
        /// Centre (offset 0).
        center: Point,
        /// Radius (offset 1).
        radius: f32,
        /// Colour stops, sorted by offset.
        stops: Vec<GradientStop>,
    },
    /// A gradient with an extend mode (CSS gradients: linear, radial,
    /// conic, and their repeating forms).
    Gradient(Box<Gradient>),
}

/// The geometry of a [`Gradient`].
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub enum GradientKind {
    /// Linear between two points (offset 0 at `start`, 1 at `end`).
    Linear {
        /// Start point.
        start: Point,
        /// End point.
        end: Point,
    },
    /// Circular, offset 0 at `center`, 1 at `radius`. Elliptical gradients
    /// are drawn under a scaling transform.
    Radial {
        /// Centre.
        center: Point,
        /// Radius.
        radius: f32,
    },
    /// Sweep (conic) around `center`; angles in radians, clockwise from the
    /// positive x axis (y down).
    Sweep {
        /// Centre.
        center: Point,
        /// Angle of offset 0.
        start_angle: f32,
        /// Angle of offset 1.
        end_angle: f32,
    },
}

/// A gradient brush.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Gradient {
    /// Geometry.
    pub kind: GradientKind,
    /// Colour stops, sorted by offset, offsets in 0–1.
    pub stops: Vec<GradientStop>,
    /// Repeat the 0–1 range outside it (otherwise the end colours extend).
    pub repeat: bool,
}

/// Sampling of scaled images.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum ImageSmoothing {
    /// Bilinear filtering.
    #[default]
    Smooth,
    /// Nearest neighbour (`image-rendering: pixelated` / `crisp-edges`).
    Pixelated,
}

impl From<Color> for Brush {
    fn from(c: Color) -> Self {
        Brush::Solid(c)
    }
}

/// Fill rule for paths.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum FillRule {
    /// Non-zero winding.
    #[default]
    NonZero,
    /// Even-odd.
    EvenOdd,
}

/// How a group's colours combine with what is under it: the blend modes
/// of Compositing and Blending Level 1 (the same sixteen as PDF's), and
/// `plus-lighter`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum BlendMode {
    /// The group's colour (plain source-over).
    #[default]
    Normal,
    /// Multiply.
    Multiply,
    /// Screen.
    Screen,
    /// Overlay.
    Overlay,
    /// Darken.
    Darken,
    /// Lighten.
    Lighten,
    /// Colour dodge.
    ColorDodge,
    /// Colour burn.
    ColorBurn,
    /// Hard light.
    HardLight,
    /// Soft light.
    SoftLight,
    /// Difference.
    Difference,
    /// Exclusion.
    Exclusion,
    /// Hue of the group, saturation and luminosity of the backdrop.
    Hue,
    /// Saturation of the group.
    Saturation,
    /// Hue and saturation of the group.
    Color,
    /// Luminosity of the group.
    Luminosity,
    /// The sum of the group and the backdrop, clamped (Porter-Duff
    /// plus-lighter, Compositing and Blending 2).
    PlusLighter,
}

/// Line cap style.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum LineCap {
    /// Flat ends at the endpoints.
    #[default]
    Butt,
    /// Rounded ends.
    Round,
    /// Square ends extending past the endpoints.
    Square,
}

/// Line join style.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum LineJoin {
    /// Mitered joins.
    #[default]
    Miter,
    /// Rounded joins.
    Round,
    /// Bevelled joins.
    Bevel,
}

/// Stroke parameters.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct StrokeStyle {
    /// Line width.
    pub width: f32,
    /// Cap style.
    pub cap: LineCap,
    /// Join style.
    pub join: LineJoin,
    /// Dash pattern (on/off lengths); empty for solid lines.
    pub dashes: Vec<f32>,
    /// Distance into the dash pattern at the start of the path.
    pub dash_offset: f32,
    /// Miter length limit, as a multiple of the width (miter joins beyond
    /// it are drawn bevelled).
    pub miter_limit: f32,
}

impl StrokeStyle {
    /// A solid stroke of the given width with butt caps and miter joins.
    pub fn new(width: f32) -> Self {
        Self {
            width,
            cap: LineCap::Butt,
            join: LineJoin::Miter,
            dashes: Vec::new(),
            dash_offset: 0.0,
            miter_limit: 4.0,
        }
    }

    /// A solid stroke with round caps and joins (good for icons).
    pub fn round(width: f32) -> Self {
        Self {
            width,
            cap: LineCap::Round,
            join: LineJoin::Round,
            dashes: Vec::new(),
            dash_offset: 0.0,
            miter_limit: 4.0,
        }
    }
}

/// A CSS-like solid border.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Border {
    /// Border box (outer edge).
    pub rect: Rect,
    /// Outer corner radii.
    pub radii: CornerRadii,
    /// Width of each side.
    pub widths: Insets,
    /// Colours in CSS order: top, right, bottom, left.
    pub colors: [Color; 4],
}

/// A CSS box shadow.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct BoxShadow {
    /// The box casting the shadow (border box).
    pub rect: Rect,
    /// Corner radii of the box.
    pub radii: CornerRadii,
    /// Shadow offset.
    pub offset: Vec2,
    /// CSS blur radius (twice the Gaussian standard deviation).
    pub blur: f32,
    /// Spread distance.
    pub spread: f32,
    /// Shadow colour.
    pub color: Color,
    /// Inset shadow (drawn inside the box) instead of a drop shadow.
    pub inset: bool,
}

/// A positioned glyph of a [`GlyphRun`].
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct Glyph {
    /// Glyph id in the run's font.
    pub id: u32,
    /// X offset from the run origin.
    pub x: f32,
    /// Y offset from the run origin (baseline), positive is down.
    pub y: f32,
}

/// A run of glyphs in one font and size.
#[derive(Clone, Debug, PartialEq)]
pub struct GlyphRun {
    /// The font face (data, index and variation coordinates).
    pub font: Font,
    /// Font size in pixels.
    pub size: f32,
    /// Baseline origin of the run.
    pub origin: Point,
    /// The glyphs.
    pub glyphs: Vec<Glyph>,
    /// Paint for the glyphs.
    pub brush: Brush,
}

/// One display item.
#[derive(Clone, Debug, PartialEq)]
pub enum DisplayItem {
    /// Fill a shape.
    Fill {
        /// Shape to fill.
        shape: Shape,
        /// Paint.
        brush: Brush,
        /// Fill rule.
        rule: FillRule,
    },
    /// Stroke a shape outline.
    Stroke {
        /// Shape to stroke.
        shape: Shape,
        /// Paint.
        brush: Brush,
        /// Stroke parameters.
        style: StrokeStyle,
    },
    /// A solid border.
    Border(Border),
    /// A box shadow.
    BoxShadow(BoxShadow),
    /// A glyph run.
    Glyphs(GlyphRun),
    /// An image scaled into `dest`.
    Image {
        /// The image.
        image: Image,
        /// Destination rectangle.
        dest: Rect,
    },
    /// A video player's current frame (docs/design-media.md §5.3): the
    /// browser's compositor puts the newest due frame of `player` here at
    /// present time, so a playing video needs no new display list per
    /// frame. `src` is the part of the frame shown (in frame pixels of a
    /// frame scaled to `natural`), `dest` where it goes; nothing is drawn
    /// before the player has a frame (the renderer paints the poster or
    /// black underneath).
    Video {
        /// The player (a `PlayerKey` the browser allocated for this
        /// renderer; validated when the list is decoded).
        player: u64,
        /// Destination rectangle.
        dest: Rect,
        /// Source rectangle in the coordinate space of a frame of
        /// `natural` size.
        src: Rect,
        /// The video's natural size the renderer laid out with.
        natural: (u32, u32),
        /// Sampling.
        smoothing: ImageSmoothing,
    },
    /// An out-of-process iframe's content box (docs/design-oopif.md §7):
    /// draws nothing itself. The browser replaces it with the newest
    /// display list of the frame's renderer (`frame` is the frame's window
    /// id, allocated by the renderer that painted the item) before the
    /// list reaches the compositor.
    RemoteFrame {
        /// The frame's window id.
        frame: u64,
        /// The iframe's content box.
        rect: Rect,
    },
    /// An image tiled over `area`: one copy is scaled into `tile`, and
    /// copies repeat from there (CSS background tiling). Along an axis where
    /// `area` lies within `tile` the image is not repeated, so its edge
    /// pixels are not filtered with the opposite edge.
    TiledImage {
        /// The image.
        image: Image,
        /// Position and size of one tile.
        tile: Rect,
        /// The area painted.
        area: Rect,
        /// Sampling.
        smoothing: ImageSmoothing,
    },
    /// Start clipping subsequent items to a shape, filled with the rule
    /// (only paths with several subpaths or self-intersections differ).
    PushClip(Shape, FillRule),
    /// Start a mask layer: items until the matching `Pop` form an alpha
    /// mask applied (destination-in) to what was drawn before in the
    /// enclosing group, within `Shape`; outside `Shape` the group is
    /// unchanged. The enclosing group should be an isolated layer
    /// (`PushClip`/`PushOpacity`), so the mask only affects its content.
    PushMask(Shape),
    /// Start a group composited with the given opacity.
    PushOpacity(f32),
    /// Start an isolated group (drawn into a transparent layer) blended
    /// with what was drawn before it in the enclosing group with the
    /// mode.
    PushBlend(BlendMode),
    /// Apply a transform to subsequent items.
    PushTransform(Affine),
    /// The document scroll offset that the items up to the matching `Pop`
    /// are drawn at (the browser's compositor scrolls the page's list by
    /// it): [`DisplayItem::PushSticky`] groups inside resolve against it.
    /// Draws nothing. Without one, sticky groups draw as painted.
    PushScrollOffset(Vec2),
    /// Translate subsequent items by the scroll-dependent offset of a
    /// `position: sticky` box (see [`crate::sticky`]), resolved against the
    /// innermost [`DisplayItem::PushScrollOffset`], or for a box stuck to
    /// an `overflow` scroller against that scroller's offset in the
    /// innermost [`DisplayItem::PushScrollerOffsets`].
    PushSticky(Box<StickyConstraint>),
    /// Keep subsequent items in place in the viewport while the document
    /// scrolls (a `position: fixed` box placed in the viewport, painted at
    /// document scroll offset `painted_scroll`): translated by the
    /// difference between the innermost [`DisplayItem::PushScrollOffset`]
    /// and `painted_scroll`, less what the enclosing sticky and fixed
    /// groups moved. Without a scroll offset, drawn as painted.
    PushFixed(Vec2),
    /// The content of an `overflow` scroller (inside its clip), painted at
    /// the scroller's offset `painted`: translated by `painted` minus the
    /// scroller's offset in the innermost
    /// [`DisplayItem::PushScrollerOffsets`], so the browser's compositor
    /// scrolls it without a new list (see [`crate::scroll`]). Without an
    /// offset for the scroller, drawn as painted.
    PushScroller(ScrollerGroup),
    /// The current offsets of the scrollers whose
    /// [`DisplayItem::PushScroller`] groups are inside. Draws nothing.
    PushScrollerOffsets(Arc<ScrollerOffsets>),
    /// End the innermost `Push*`.
    Pop,
    /// Draw another (balanced) display list with the current transform,
    /// clips and opacity. The list is shared, so embedding a large list
    /// (e.g. a web page in the browser UI) does not copy it.
    List(Arc<DisplayList>),
}

impl DisplayItem {
    /// Whether the item starts a group (a `Push*`, ended by a `Pop`).
    pub fn is_push(&self) -> bool {
        matches!(
            self,
            DisplayItem::PushClip(..)
                | DisplayItem::PushMask(_)
                | DisplayItem::PushOpacity(_)
                | DisplayItem::PushBlend(_)
                | DisplayItem::PushTransform(_)
                | DisplayItem::PushScrollOffset(_)
                | DisplayItem::PushSticky(_)
                | DisplayItem::PushFixed(_)
                | DisplayItem::PushScroller(_)
                | DisplayItem::PushScrollerOffsets(_)
        )
    }
}

/// `items` with the items of runs in their place.
pub(crate) fn expand_runs(items: &[DisplayItem]) -> Vec<DisplayItem> {
    let mut out = Vec::with_capacity(items.len());
    for item in items {
        match item {
            DisplayItem::List(l) if l.is_run() => out.extend(expand_runs(l.items())),
            other => out.push(other.clone()),
        }
    }
    out
}

/// An ordered list of display items.
#[derive(Clone, Default)]
pub struct DisplayList {
    items: Vec<DisplayItem>,
    depth: usize,
    /// Set for a run (see [`DisplayList::fold_run`]).
    run: Option<Arc<RunInfo>>,
    /// Where the items draw (see [`DisplayList::bounds`]); emptied by
    /// every change.
    bounds: OnceLock<ListBounds>,
}

/// Where a list draws, in its own coordinates.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum ListBounds {
    /// Maybe anywhere.
    Unknown,
    Nowhere,
    Within(kurbo::Rect),
}

/// What is known of a run without looking at its items.
struct RunInfo {
    /// An item for each font and image its items use.
    resources: Box<[DisplayItem]>,
    /// 1, or one more than the runs in it.
    level: u8,
}

impl PartialEq for DisplayList {
    fn eq(&self, other: &Self) -> bool {
        self.depth == other.depth && self.items == other.items
    }
}

impl fmt::Debug for DisplayList {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DisplayList")
            .field("items", &self.items)
            .field("depth", &self.depth)
            .finish()
    }
}

/// Whether `item` draws the same embedded in a list of its own as beside
/// the items around it, whatever they are: not groups that blend with or
/// mask what is around them, or that the browser looks for.
fn stands_alone(item: &DisplayItem) -> bool {
    !matches!(
        item,
        DisplayItem::PushMask(_)
            | DisplayItem::PushScrollOffset(_)
            | DisplayItem::PushScrollerOffsets(_)
            | DisplayItem::Video { .. }
            | DisplayItem::RemoteFrame { .. }
    ) && !matches!(item, DisplayItem::PushBlend(m) if *m != BlendMode::Normal)
}

/// Most runs in one another (every one is a list embedded in a list).
const MAX_RUN_LEVELS: u8 = 2;

/// How many runs deep `item` is.
fn run_level(item: &DisplayItem) -> u8 {
    match item {
        DisplayItem::List(l) => l.run.as_deref().map_or(0, |r| r.level),
        _ => 0,
    }
}

/// Adds an item for each font and image `items` use to `out`, once.
fn add_resources(
    items: &[DisplayItem],
    seen: &mut std::collections::HashSet<(bool, u64)>,
    out: &mut Vec<DisplayItem>,
) {
    for item in items {
        match item {
            DisplayItem::Glyphs(run) => {
                if seen.insert((false, run.font.id())) {
                    out.push(DisplayItem::Glyphs(GlyphRun {
                        glyphs: Vec::new(),
                        ..run.clone()
                    }));
                }
            }
            DisplayItem::Image { image, .. } | DisplayItem::TiledImage { image, .. } => {
                if seen.insert((true, image.id())) {
                    out.push(item.clone());
                }
            }
            DisplayItem::List(l) => add_resources(l.items(), seen, out),
            _ => {}
        }
    }
}

impl DisplayList {
    /// An empty list.
    pub fn new() -> Self {
        Self::default()
    }

    /// The items, in painting order.
    pub fn items(&self) -> &[DisplayItem] {
        &self.items
    }

    /// Number of items.
    pub fn len(&self) -> usize {
        self.items.len()
    }

    /// Whether every item from `start` on may be part of a run (see
    /// [`DisplayList::fold_run`]).
    pub fn may_fold_since(&self, start: usize) -> bool {
        self.may_fold(start..self.items.len())
    }

    /// Whether the items of `range` may be part of a run (see
    /// [`DisplayList::fold_run`]).
    pub fn may_fold(&self, range: std::ops::Range<usize>) -> bool {
        self.items.get(range).is_some_and(|items| {
            (items.iter()).all(|i| stands_alone(i) && run_level(i) < MAX_RUN_LEVELS)
        })
    }

    /// Whether any item of `range` draws.
    pub fn draws_in(&self, range: std::ops::Range<usize>) -> bool {
        self.items
            .get(range)
            .is_some_and(|items| (items.iter()).any(|i| !i.is_push() && *i != DisplayItem::Pop))
    }

    /// Makes the items `range` a *run*: a [`DisplayItem::List`] that
    /// stands for them in this list. A painter that knows it paints the
    /// same items again gives the same run, so what compares lists (the
    /// transfer, damage) sees at once that nothing changed in it. The
    /// items draw as before; they must be balanced, draw something and
    /// pass [`DisplayList::may_fold`]. Returns the run.
    pub fn fold_run(&mut self, range: std::ops::Range<usize>) -> Arc<DisplayList> {
        let at = range.start;
        self.bounds.take();
        let items: Vec<DisplayItem> = self.items.drain(range).collect();
        debug_assert!(items.iter().all(stands_alone));
        let level = 1 + items.iter().map(run_level).max().unwrap_or(0);
        let mut resources = Vec::new();
        add_resources(&items, &mut Default::default(), &mut resources);
        let run = Arc::new(DisplayList {
            items,
            depth: 0,
            run: Some(Arc::new(RunInfo {
                resources: resources.into(),
                level,
            })),
            bounds: OnceLock::new(),
        });
        self.items.insert(at, DisplayItem::List(run.clone()));
        run
    }

    /// Whether the list is a run of the list it is embedded in (see
    /// [`DisplayList::fold_run`]).
    pub fn is_run(&self) -> bool {
        self.run.is_some()
    }

    /// For a run: an item for each font and image it uses.
    pub(crate) fn run_resources(&self) -> Option<&[DisplayItem]> {
        self.run.as_deref().map(|r| &*r.resources)
    }

    /// Where the items draw: found once for a list that does not change (one
    /// embedded in others).
    pub(crate) fn bounds(&self) -> ListBounds {
        *(self.bounds).get_or_init(|| crate::encode::list_bounds(&self.items))
    }

    /// The list with the items of its runs in their place.
    pub fn without_runs(&self) -> std::borrow::Cow<'_, DisplayList> {
        let is_run = |i: &DisplayItem| matches!(i, DisplayItem::List(l) if l.is_run());
        if !self.items.iter().any(is_run) {
            return std::borrow::Cow::Borrowed(self);
        }
        std::borrow::Cow::Owned(DisplayList {
            items: expand_runs(&self.items),
            depth: self.depth,
            run: None,
            bounds: OnceLock::new(),
        })
    }

    /// Whether there are no items.
    pub fn is_empty(&self) -> bool {
        self.items.is_empty()
    }

    /// Current stack depth (number of unbalanced pushes).
    pub fn depth(&self) -> usize {
        self.depth
    }

    /// Removes all items.
    pub fn clear(&mut self) {
        self.bounds.take();
        self.items.clear();
        self.depth = 0;
    }

    /// Appends a raw item.
    pub fn push(&mut self, item: DisplayItem) {
        match item {
            DisplayItem::Pop => {
                assert!(self.depth > 0, "unbalanced DisplayItem::Pop");
                self.depth -= 1;
            }
            ref i if i.is_push() => self.depth += 1,
            _ => {}
        }
        self.bounds.take();
        self.items.push(item);
    }

    /// Removes the items from index `len` on (the stack depth follows).
    pub fn truncate(&mut self, len: usize) {
        // In reverse: each removed `Pop` reopens a group before the push
        // that started it is removed.
        self.bounds.take();
        while self.items.len() > len {
            match self.items.pop() {
                Some(DisplayItem::Pop) => self.depth += 1,
                Some(ref i) if i.is_push() => self.depth -= 1,
                _ => {}
            }
        }
    }

    /// Whether the items from index `start` on draw something: anything
    /// but groups (`Push*` and `Pop`), which draw nothing by themselves.
    pub fn draws_since(&self, start: usize) -> bool {
        self.items
            .get(start..)
            .is_some_and(|items| items.iter().any(|i| !i.is_push() && *i != DisplayItem::Pop))
    }

    /// Embeds `other` (which must be balanced) by reference, see
    /// [`DisplayItem::List`].
    pub fn push_list(&mut self, other: Arc<DisplayList>) {
        assert_eq!(other.depth, 0, "embedded display list must be balanced");
        self.bounds.take();
        self.items.push(DisplayItem::List(other));
    }

    /// A copy without its images (nested lists included): what a page
    /// shows while its pictures are not held (see the renderer's hidden
    /// pages). Lists without images are shared, not copied.
    pub fn without_images(self: &Arc<Self>) -> Arc<DisplayList> {
        fn has_images(list: &DisplayList) -> bool {
            list.items.iter().any(|i| match i {
                DisplayItem::Image { .. } | DisplayItem::TiledImage { .. } => true,
                DisplayItem::List(l) => has_images(l),
                _ => false,
            })
        }
        if !has_images(self) {
            return self.clone();
        }
        let items = self
            .items
            .iter()
            .filter_map(|i| match i {
                DisplayItem::Image { .. } | DisplayItem::TiledImage { .. } => None,
                DisplayItem::List(l) => Some(DisplayItem::List(l.without_images())),
                other => Some(other.clone()),
            })
            .collect();
        Arc::new(DisplayList {
            items,
            depth: self.depth,
            run: None,
            bounds: OnceLock::new(),
        })
    }

    /// Whether `other` draws exactly what this list draws (like `==`, but
    /// nested lists that are the same allocation are not compared item by
    /// item: cheap for the browser UI's list embedding an unchanged page).
    pub fn same_as(&self, other: &DisplayList) -> bool {
        self.depth == other.depth
            && self.items.len() == other.items.len()
            && self
                .items
                .iter()
                .zip(&other.items)
                .all(|(a, b)| match (a, b) {
                    (DisplayItem::List(a), DisplayItem::List(b)) => {
                        Arc::ptr_eq(a, b) || a.same_as(b)
                    }
                    (a, b) => a == b,
                })
    }

    /// The players of the [`DisplayItem::Video`] items, nested lists
    /// included, each once, in painting order.
    pub fn video_players(&self) -> Vec<u64> {
        fn walk(list: &DisplayList, out: &mut Vec<u64>, nesting: usize) {
            for item in &list.items {
                match item {
                    DisplayItem::Video { player, .. } if !out.contains(player) => {
                        out.push(*player);
                    }
                    DisplayItem::List(l) if nesting < 24 => walk(l, out, nesting + 1),
                    _ => {}
                }
            }
        }
        let mut out = Vec::new();
        walk(self, &mut out, 0);
        out
    }

    /// Puts the items from index `start` on (which must be balanced) into
    /// a group started by `push` (a `Push*` item).
    pub fn wrap_since(&mut self, start: usize, push: DisplayItem) {
        assert!(push.is_push(), "wrapping needs a push");
        let start = start.min(self.items.len());
        self.bounds.take();
        self.items.insert(start, push);
        self.items.push(DisplayItem::Pop);
    }

    /// Inserts `item` (one that draws, not a push or `Pop`) at `index`.
    pub fn insert(&mut self, index: usize, item: DisplayItem) {
        assert!(
            !item.is_push() && item != DisplayItem::Pop,
            "only drawing items are inserted"
        );
        self.bounds.take();
        self.items.insert(index.min(self.items.len()), item);
    }

    /// Appends all items of `other` (which must be balanced).
    pub fn append(&mut self, other: &DisplayList) {
        assert_eq!(other.depth, 0, "appended display list must be balanced");
        self.bounds.take();
        self.items.extend_from_slice(&other.items);
    }

    /// Fills a shape.
    pub fn fill(&mut self, shape: Shape, brush: impl Into<Brush>) {
        self.push(DisplayItem::Fill {
            shape,
            brush: brush.into(),
            rule: FillRule::NonZero,
        });
    }

    /// Fills a rectangle.
    pub fn fill_rect(&mut self, rect: Rect, brush: impl Into<Brush>) {
        self.fill(Shape::Rect(rect), brush);
    }

    /// Fills a rounded rectangle with a uniform radius.
    pub fn fill_rounded_rect(&mut self, rect: Rect, radius: f32, brush: impl Into<Brush>) {
        self.fill(
            Shape::RoundedRect(rect, CornerRadii::uniform(radius)),
            brush,
        );
    }

    /// Fills a path with the given rule.
    pub fn fill_path(&mut self, path: Path, rule: FillRule, brush: impl Into<Brush>) {
        self.push(DisplayItem::Fill {
            shape: Shape::Path(path),
            brush: brush.into(),
            rule,
        });
    }

    /// Strokes a shape.
    pub fn stroke(&mut self, shape: Shape, brush: impl Into<Brush>, style: StrokeStyle) {
        self.push(DisplayItem::Stroke {
            shape,
            brush: brush.into(),
            style,
        });
    }

    /// Draws a border.
    pub fn border(&mut self, border: Border) {
        self.push(DisplayItem::Border(border));
    }

    /// Draws a uniform border of one colour.
    pub fn uniform_border(&mut self, rect: Rect, radii: CornerRadii, width: f32, color: Color) {
        self.border(Border {
            rect,
            radii,
            widths: Insets::uniform(width),
            colors: [color; 4],
        });
    }

    /// Draws a box shadow.
    pub fn box_shadow(&mut self, shadow: BoxShadow) {
        self.push(DisplayItem::BoxShadow(shadow));
    }

    /// Draws a glyph run (nothing in a font that is not drawn, see
    /// [`rustomium_text::Font::is_unseen`]).
    pub fn glyph_run(&mut self, run: GlyphRun) {
        if run.font.is_unseen() {
            return;
        }
        self.push(DisplayItem::Glyphs(run));
    }

    /// Draws shaped text with its baseline starting at `origin`.
    pub fn text(&mut self, text: &ShapedText, origin: Point, brush: impl Into<Brush>) {
        let brush = brush.into();
        for run in &text.runs {
            if run.glyphs.is_empty() {
                continue;
            }
            self.glyph_run(GlyphRun {
                font: run.font.clone(),
                size: run.size,
                origin,
                glyphs: run
                    .positioned_glyphs()
                    .map(|(id, x, y)| Glyph { id, x, y })
                    .collect(),
                brush: brush.clone(),
            });
        }
    }

    /// Draws an image scaled into `dest`.
    pub fn image(&mut self, image: Image, dest: Rect) {
        self.push(DisplayItem::Image { image, dest });
    }

    /// Draws a video player's current frame (see [`DisplayItem::Video`]).
    pub fn video(
        &mut self,
        player: u64,
        dest: Rect,
        src: Rect,
        natural: (u32, u32),
        smoothing: ImageSmoothing,
    ) {
        self.push(DisplayItem::Video {
            player,
            dest,
            src,
            natural,
            smoothing,
        });
    }

    /// Marks an out-of-process iframe's content box (see
    /// [`DisplayItem::RemoteFrame`]).
    pub fn remote_frame(&mut self, frame: u64, rect: Rect) {
        self.push(DisplayItem::RemoteFrame { frame, rect });
    }

    /// The window ids of the [`DisplayItem::RemoteFrame`] items, nested
    /// lists included, each once, in painting order.
    pub fn remote_frames(&self) -> Vec<u64> {
        fn walk(list: &DisplayList, out: &mut Vec<u64>, nesting: usize) {
            for item in &list.items {
                match item {
                    DisplayItem::RemoteFrame { frame, .. } if !out.contains(frame) => {
                        out.push(*frame);
                    }
                    DisplayItem::List(l) if nesting < 16 => walk(l, out, nesting + 1),
                    _ => {}
                }
            }
        }
        let mut out = Vec::new();
        walk(self, &mut out, 0);
        out
    }

    /// Tiles an image over `area` (see [`DisplayItem::TiledImage`]).
    pub fn tiled_image(&mut self, image: Image, tile: Rect, area: Rect, smoothing: ImageSmoothing) {
        self.push(DisplayItem::TiledImage {
            image,
            tile,
            area,
            smoothing,
        });
    }

    /// Starts a mask layer (see [`DisplayItem::PushMask`]).
    pub fn push_mask(&mut self, shape: Shape) {
        self.push(DisplayItem::PushMask(shape));
    }

    /// Clips subsequent items to `shape` until the matching [`pop`](Self::pop).
    pub fn push_clip(&mut self, shape: Shape) {
        self.push(DisplayItem::PushClip(shape, FillRule::NonZero));
    }

    /// Clips subsequent items to `shape` filled with `rule` until the
    /// matching [`pop`](Self::pop).
    pub fn push_clip_with_rule(&mut self, shape: Shape, rule: FillRule) {
        self.push(DisplayItem::PushClip(shape, rule));
    }

    /// Composites subsequent items as a group with `opacity`.
    pub fn push_opacity(&mut self, opacity: f32) {
        self.push(DisplayItem::PushOpacity(opacity));
    }

    /// Blends subsequent items, as a group, with what is under them (see
    /// [`DisplayItem::PushBlend`]).
    pub fn push_blend(&mut self, mode: BlendMode) {
        self.push(DisplayItem::PushBlend(mode));
    }

    /// Transforms subsequent items.
    pub fn push_transform(&mut self, transform: Affine) {
        self.push(DisplayItem::PushTransform(transform));
    }

    /// Draws subsequent items at document scroll offset `scroll` (see
    /// [`DisplayItem::PushScrollOffset`]).
    pub fn push_scroll_offset(&mut self, scroll: Vec2) {
        self.push(DisplayItem::PushScrollOffset(scroll));
    }

    /// Moves subsequent items with a sticky box (see
    /// [`DisplayItem::PushSticky`]).
    pub fn push_sticky(&mut self, constraint: StickyConstraint) {
        self.push(DisplayItem::PushSticky(Box::new(constraint)));
    }

    /// Keeps subsequent items in the viewport, painted at document scroll
    /// offset `painted_scroll` (see [`DisplayItem::PushFixed`]).
    pub fn push_fixed(&mut self, painted_scroll: Vec2) {
        self.push(DisplayItem::PushFixed(painted_scroll));
    }

    /// Scrolls subsequent items with scroller `id`, painted at its offset
    /// `painted` (see [`DisplayItem::PushScroller`]).
    pub fn push_scroller(&mut self, id: u64, painted: Vec2) {
        self.push(DisplayItem::PushScroller(ScrollerGroup { id, painted }));
    }

    /// Draws the scroller groups of subsequent items at `offsets` (see
    /// [`DisplayItem::PushScrollerOffsets`]).
    pub fn push_scroller_offsets(&mut self, offsets: Arc<ScrollerOffsets>) {
        self.push(DisplayItem::PushScrollerOffsets(offsets));
    }

    /// Ends the innermost push.
    pub fn pop(&mut self) {
        self.push(DisplayItem::Pop);
    }
}
