//! Damage tracking: which device pixels of a window a frame changes, so
//! that only those are rasterized again (docs/design-gpu-process.md,
//! "Damage").
//!
//! A frame is lowered by the shared encoder to raster operations (fills,
//! strokes, glyph runs, images, layers), exactly as the renderers draw it.
//! [`DamageTracker`] records each operation as a key (a hash of everything
//! that decides its pixels: geometry, paint, device transform) and its
//! device-pixel bounds, clipped by the layers around it. Layer pushes and
//! pops are operations too, bounded by their clip. Two frames' operation
//! sequences are compared with a shortest edit script (Myers); the damage
//! is the union of the bounds of the operations only one of them has.
//!
//! Why that is enough: a pixel outside the damage is touched, in both
//! frames, only by operations they share (an operation's bounds include
//! every pixel it can change; a layer whose clip misses a pixel leaves it
//! alone, and so does everything inside it). Shared operations are in the
//! same order with the same keys and bounds, so the pixel is computed from
//! the same sequence of operations, to the same value.
//!
//! Because the encoder resolves compositor scrolling (document and
//! scroller offsets), sticky and fixed groups, transforms, clips, opacity
//! and blend groups, masks and shadows into the operations, all of those
//! are covered without special cases: a scrolled scroller changes the
//! device transform of the operations inside its clip, an opacity change
//! changes its layer's key. Video and WebGL surfaces change without the
//! list changing, so their operations are damaged in every frame.
//!
//! Anything the tracker cannot reason about makes a full redraw: the first
//! frame, a new size, scale or background, more edits than
//! [`MAX_EDITS`], damage over [`FULL_FRACTION`] of the window, and
//! `RUSTOMIUM_FULL_REDRAW=1` (for A/B comparisons).
//! `RUSTOMIUM_SHOW_DAMAGE=1` tints the regions drawn again.

use std::collections::HashSet;
use std::fmt::Write as _;
use std::hash::Hasher;
use std::sync::OnceLock;

use serde::{Deserialize, Serialize};
use vello::kurbo::{self, BezPath, PathEl, Shape as _, Stroke};
use vello::peniko::{self, Color as PColor, Fill};

use crate::display_list::{DisplayList, GlyphRun, ImageSmoothing};
use crate::encode::{self, Backend};
use crate::geom::Color;
use crate::image::Image;

/// Edits (operations added or removed) beyond which a frame is drawn
/// whole: past this the comparison costs more than it saves.
pub const MAX_EDITS: usize = 512;
/// Damage covering more than this fraction of the window draws it whole.
pub const FULL_FRACTION: f64 = 0.5;
/// Most regions drawn separately (each costs a rasterizer pass); more are
/// merged.
pub const MAX_RECTS: usize = 4;
/// Damaged regions are widened to this grid (Vello's tile size), which
/// keeps them aligned with the tiles of a whole frame.
pub const GRID: u32 = 16;

/// A rectangle of device pixels.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct DamageRect {
    /// Left edge.
    pub x: u32,
    /// Top edge.
    pub y: u32,
    /// Width.
    pub width: u32,
    /// Height.
    pub height: u32,
}

impl DamageRect {
    /// Creates a rectangle.
    pub const fn new(x: u32, y: u32, width: u32, height: u32) -> Self {
        Self {
            x,
            y,
            width,
            height,
        }
    }

    /// Pixels covered.
    pub fn area(&self) -> u64 {
        u64::from(self.width) * u64::from(self.height)
    }

    /// Whether `other` lies within this rectangle.
    pub fn contains(&self, other: &DamageRect) -> bool {
        other.x >= self.x
            && other.y >= self.y
            && other.x + other.width <= self.x + self.width
            && other.y + other.height <= self.y + self.height
    }

    fn from_box(b: IBox) -> DamageRect {
        DamageRect::new(
            b[0] as u32,
            b[1] as u32,
            (b[2] - b[0]) as u32,
            (b[3] - b[1]) as u32,
        )
    }
}

/// What a frame changes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Damage {
    /// Nothing: the window already shows the frame.
    None,
    /// Everything (or the tracker could not tell).
    Full,
    /// These rectangles (at most [`MAX_RECTS`], within the window, not
    /// overlapping each other).
    Rects(Vec<DamageRect>),
}

impl Damage {
    /// Pixels damaged in a `size` window.
    pub fn area(&self, size: (u32, u32)) -> u64 {
        match self {
            Damage::None => 0,
            Damage::Full => u64::from(size.0) * u64::from(size.1),
            Damage::Rects(r) => r.iter().map(DamageRect::area).sum(),
        }
    }
}

/// Counters of a window's frames (for automation and tests).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DamageStats {
    /// Frames rendered.
    pub frames: u64,
    /// Frames drawn whole.
    pub full: u64,
    /// Frames of which only damaged regions were drawn.
    pub partial: u64,
    /// Frames that changed nothing (not drawn).
    pub unchanged: u64,
    /// Pixels drawn by the last frame.
    pub last_px: u64,
    /// Pixels drawn by all frames.
    pub total_px: u64,
}

impl DamageStats {
    /// Counts a frame with `damage` in a `size` window.
    pub fn count(&mut self, damage: &Damage, size: (u32, u32)) {
        self.frames += 1;
        match damage {
            Damage::None => self.unchanged += 1,
            Damage::Full => self.full += 1,
            Damage::Rects(_) => self.partial += 1,
        }
        self.last_px = damage.area(size);
        self.total_px += self.last_px;
    }
}

fn env_flag(name: &str) -> bool {
    std::env::var(name).is_ok_and(|v| !v.is_empty() && v != "0")
}

/// `RUSTOMIUM_FULL_REDRAW=1`: every frame is drawn whole.
pub fn full_redraw_forced() -> bool {
    static FORCED: OnceLock<bool> = OnceLock::new();
    *FORCED.get_or_init(|| env_flag("RUSTOMIUM_FULL_REDRAW"))
}

/// `RUSTOMIUM_SHOW_DAMAGE=1`: the regions drawn again are tinted (until
/// the next frame).
pub fn show_damage() -> bool {
    static SHOW: OnceLock<bool> = OnceLock::new();
    *SHOW.get_or_init(|| env_flag("RUSTOMIUM_SHOW_DAMAGE"))
}

/// The tint of regions drawn again with [`show_damage`].
pub const DAMAGE_TINT: Color = Color::rgba(255, 0, 255, 72);
/// The tint of the window edge after a whole frame with [`show_damage`].
pub const FULL_TINT: Color = Color::rgba(255, 64, 0, 200);
/// Width of that edge, in device pixels.
const FULL_EDGE: u32 = 6;

/// Device-pixel box `[x0, y0, x1, y1)`.
type IBox = [i32; 4];

/// One raster operation of a frame.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Op {
    key: u64,
    bounds: IBox,
}

/// Follows a window's frames and tells what each changes (see the module
/// documentation).
#[derive(Debug, Default)]
pub struct DamageTracker {
    ops: Vec<Op>,
    /// What `ops` was recorded for (`None`: nothing yet, or invalidated).
    frame: Option<FrameKey>,
    /// Frames recorded (makes video operations unique).
    serial: u64,
    /// Regions tinted by the last frame ([`show_damage`]).
    flashed: Vec<DamageRect>,
    stats: DamageStats,
    forced: Option<bool>,
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct FrameKey {
    scale: f32,
    size: (u32, u32),
    background: Color,
}

impl DamageTracker {
    /// A tracker whose first frame is drawn whole.
    pub fn new() -> Self {
        Self::default()
    }

    /// A tracker that always (`true`) or never (`false`, also ignoring
    /// `RUSTOMIUM_FULL_REDRAW`) draws whole frames; tests.
    pub fn with_full_redraw(full: bool) -> Self {
        Self {
            forced: Some(full),
            ..Self::default()
        }
    }

    /// The next frame is drawn whole (the window's pixels were lost, or
    /// the last frame was not drawn).
    pub fn invalidate(&mut self) {
        self.frame = None;
        self.flashed.clear();
    }

    /// The frames counted so far.
    pub fn stats(&self) -> DamageStats {
        self.stats
    }

    /// Records `list` as drawn at `scale` into a `size` window cleared to
    /// `background`, and returns what changed since the last frame.
    pub fn update(
        &mut self,
        list: &DisplayList,
        scale: f32,
        size: (u32, u32),
        background: Color,
    ) -> Damage {
        let damage = self.compute(list, scale, size, background);
        self.stats.count(&damage, size);
        damage
    }

    /// `damage` and the regions the last frame tinted ([`show_damage`]):
    /// what to draw so that no tint stays behind.
    pub fn with_flashed(&mut self, damage: Damage, size: (u32, u32)) -> Damage {
        if self.flashed.is_empty() {
            return damage;
        }
        let flashed = std::mem::take(&mut self.flashed);
        let mut rects = match damage {
            Damage::Full => return Damage::Full,
            Damage::None => Vec::new(),
            Damage::Rects(r) => r,
        };
        rects.extend(flashed);
        let boxes = rects
            .iter()
            .map(|r| {
                [
                    r.x as i32,
                    r.y as i32,
                    (r.x + r.width) as i32,
                    (r.y + r.height) as i32,
                ]
            })
            .collect();
        merge(boxes, size).map_or(Damage::Full, Damage::Rects)
    }

    /// The regions to tint after drawing `damage` ([`show_damage`]): the
    /// damaged rectangles, or the window's edge after a whole frame.
    /// They are drawn again with the next frame.
    pub fn flash(&mut self, damage: &Damage, size: (u32, u32)) -> Vec<(DamageRect, Color)> {
        let (w, h) = size;
        let e = FULL_EDGE.min(w / 2).min(h / 2);
        let out: Vec<(DamageRect, Color)> = match damage {
            Damage::None => Vec::new(),
            Damage::Rects(r) => r.iter().map(|r| (*r, DAMAGE_TINT)).collect(),
            Damage::Full if e == 0 => Vec::new(),
            Damage::Full => [
                DamageRect::new(0, 0, w, e),
                DamageRect::new(0, h - e, w, e),
                DamageRect::new(0, e, e, h - 2 * e),
                DamageRect::new(w - e, e, e, h - 2 * e),
            ]
            .into_iter()
            .filter(|r| r.area() > 0)
            .map(|r| (r, FULL_TINT))
            .collect(),
        };
        self.flashed = out.iter().map(|(r, _)| *r).collect();
        out
    }

    fn compute(
        &mut self,
        list: &DisplayList,
        scale: f32,
        size: (u32, u32),
        background: Color,
    ) -> Damage {
        self.serial += 1;
        let key = FrameKey {
            scale,
            size,
            background,
        };
        if self.forced.unwrap_or_else(full_redraw_forced) {
            // (Nothing to compare with: skip the recording.)
            self.ops.clear();
            self.frame = None;
            return Damage::Full;
        }
        let mut ops = Vec::with_capacity(self.ops.len());
        record(list, scale, size, self.serial, &mut ops);
        let old = std::mem::replace(&mut self.ops, ops);
        let previous = self.frame.replace(key);
        if previous != Some(key) {
            return Damage::Full;
        }
        if size.0 == 0 || size.1 == 0 {
            return Damage::None;
        }
        let Some(boxes) = diff(&old, &self.ops) else {
            return Damage::Full;
        };
        if boxes.is_empty() {
            return Damage::None;
        }
        merge(boxes, size).map_or(Damage::Full, Damage::Rects)
    }
}

/// Records the operations of `list` (see [`DamageTracker`]).
fn record(list: &DisplayList, scale: f32, size: (u32, u32), serial: u64, ops: &mut Vec<Op>) {
    let mut recorder = Recorder {
        ops,
        stack: Vec::new(),
        window: kurbo::Rect::new(0.0, 0.0, f64::from(size.0), f64::from(size.1)),
        size,
        serial,
        videos: 0,
    };
    // The image only gives the video operation a size: video operations
    // are damaged in every frame whatever they show.
    let frame = Image::from_rgba(crate::RgbaImage::new(1, 1));
    encode::encode_with_videos(
        list,
        kurbo::Affine::scale(f64::from(scale)),
        size,
        &mut recorder,
        &mut |_| Some(frame.clone()),
    );
}

/// A [`Backend`] that records operations instead of drawing.
struct Recorder<'a> {
    ops: &'a mut Vec<Op>,
    /// Per open layer: its push operation (`None`: clipped out entirely)
    /// and the device area it leaves visible.
    stack: Vec<(Option<Op>, kurbo::Rect)>,
    window: kurbo::Rect,
    size: (u32, u32),
    serial: u64,
    videos: u64,
}

const POP: u64 = 0x9e37_79b9_7f4a_7c15;

impl Recorder<'_> {
    fn visible(&self) -> kurbo::Rect {
        self.stack.last().map_or(self.window, |(_, r)| *r)
    }

    /// The device box of local `bounds` mapped by `transform`, within
    /// the visible area, a pixel wider on each side for antialiasing.
    fn device(&self, bounds: kurbo::Rect, transform: kurbo::Affine) -> (Option<IBox>, kurbo::Rect) {
        let visible = self.visible();
        let b = transform.transform_rect_bbox(bounds);
        let finite = b.x0.is_finite() && b.y0.is_finite() && b.x1.is_finite() && b.y1.is_finite();
        // Unknown extent: all that is visible.
        let b = if finite {
            b.intersect(visible)
        } else {
            visible
        };
        if !(b.width() > 0.0 && b.height() > 0.0) {
            return (None, b);
        }
        let (w, h) = (self.size.0 as i32, self.size.1 as i32);
        let clamp = |v: f64, max: i32| (v.clamp(-1.0, f64::from(max) + 1.0) as i32).clamp(0, max);
        let r = [
            clamp(b.x0.floor() - 1.0, w),
            clamp(b.y0.floor() - 1.0, h),
            clamp(b.x1.ceil() + 1.0, w),
            clamp(b.y1.ceil() + 1.0, h),
        ];
        if r[0] >= r[2] || r[1] >= r[3] {
            return (None, b);
        }
        (Some(r), b)
    }

    fn draw(&mut self, bounds: kurbo::Rect, transform: kurbo::Affine, h: OpHasher) {
        let mut h = h;
        affine(&mut h, transform);
        if let (Some(b), _) = self.device(bounds, transform) {
            self.ops.push(Op {
                key: h.finish(),
                bounds: b,
            });
        }
    }

    fn push(&mut self, clip: &BezPath, transform: kurbo::Affine, h: OpHasher) {
        let mut h = h;
        path(&mut h, clip);
        affine(&mut h, transform);
        let (b, visible) = self.device(clip.bounding_box(), transform);
        let op = b.map(|bounds| Op {
            key: h.finish(),
            bounds,
        });
        if let Some(op) = op {
            self.ops.push(op);
        }
        self.stack.push((op, visible));
    }
}

/// A fast hasher for operation keys (`DefaultHasher`'s SipHash made the
/// recording cost more than raster on large pages). Each word is mixed by
/// a folded 128-bit multiply; keys only need to tell frames apart.
#[derive(Default)]
struct OpHasher(u64);

const MIX: u64 = 0x5851_f42d_4c95_7f2d;

fn fold(a: u64, b: u64) -> u64 {
    let p = u128::from(a) * u128::from(b);
    (p as u64) ^ ((p >> 64) as u64)
}

impl Hasher for OpHasher {
    fn write(&mut self, bytes: &[u8]) {
        let (chunks, rest) = bytes.as_chunks::<8>();
        for c in chunks {
            self.write_u64(u64::from_le_bytes(*c));
        }
        if !rest.is_empty() {
            let mut b = [0u8; 8];
            b[..rest.len()].copy_from_slice(rest);
            self.write_u64(u64::from_le_bytes(b) ^ ((rest.len() as u64) << 59));
        }
    }

    fn write_u8(&mut self, v: u8) {
        self.write_u64(u64::from(v) | 0x100);
    }

    fn write_u32(&mut self, v: u32) {
        self.write_u64(u64::from(v) | (1 << 40));
    }

    fn write_i32(&mut self, v: i32) {
        self.write_u32(v as u32);
    }

    fn write_u64(&mut self, v: u64) {
        self.0 = fold(self.0 ^ v, MIX).wrapping_add(v.rotate_left(29));
    }

    fn finish(&self) -> u64 {
        fold(self.0 ^ 0x2d35_8dcc_aa6c_78a5, 0x8bb8_4b93_962e_acc9)
    }
}

fn hasher(tag: u8) -> OpHasher {
    let mut h = OpHasher::default();
    h.write_u8(tag);
    h
}

fn affine(h: &mut OpHasher, a: kurbo::Affine) {
    for c in a.as_coeffs() {
        h.write_u64(c.to_bits());
    }
}

fn point(h: &mut OpHasher, p: kurbo::Point) {
    h.write_u64(p.x.to_bits());
    h.write_u64(p.y.to_bits());
}

fn path(h: &mut OpHasher, p: &BezPath) {
    for el in p.elements() {
        match *el {
            PathEl::MoveTo(a) => {
                h.write_u8(0);
                point(h, a);
            }
            PathEl::LineTo(a) => {
                h.write_u8(1);
                point(h, a);
            }
            PathEl::QuadTo(a, b) => {
                h.write_u8(2);
                point(h, a);
                point(h, b);
            }
            PathEl::CurveTo(a, b, c) => {
                h.write_u8(3);
                point(h, a);
                point(h, b);
                point(h, c);
            }
            PathEl::ClosePath => h.write_u8(4),
        }
    }
    h.write_u8(5);
}

fn color(h: &mut OpHasher, c: PColor) {
    for v in c.components {
        h.write_u32(v.to_bits());
    }
}

/// Feeds formatted text to a hasher (for values without a cheaper key:
/// gradients, stroke styles).
struct HashWriter<'a>(&'a mut OpHasher);

impl std::fmt::Write for HashWriter<'_> {
    fn write_str(&mut self, s: &str) -> std::fmt::Result {
        self.0.write(s.as_bytes());
        Ok(())
    }
}

fn debug(h: &mut OpHasher, v: &dyn std::fmt::Debug) {
    let _ = write!(HashWriter(h), "{v:?}");
}

fn brush(h: &mut OpHasher, b: &peniko::Brush) {
    match b {
        peniko::Brush::Solid(c) => {
            h.write_u8(0);
            color(h, *c);
        }
        other => {
            h.write_u8(1);
            debug(h, other);
        }
    }
}

fn rect(h: &mut OpHasher, r: kurbo::Rect) {
    for v in [r.x0, r.y0, r.x1, r.y1] {
        h.write_u64(v.to_bits());
    }
}

fn image(h: &mut OpHasher, i: &Image) {
    h.write_u64(i.id());
    h.write_u32(i.width());
    h.write_u32(i.height());
}

/// Local bounds of a glyph run drawn at its origin (see the encoder's
/// culling, which uses the same margin of a few ems).
fn glyph_bounds(run: &GlyphRun) -> kurbo::Rect {
    let (mut x0, mut y0, mut x1, mut y1) = (0.0f32, 0.0f32, 0.0f32, 0.0f32);
    for g in &run.glyphs {
        x0 = x0.min(g.x);
        y0 = y0.min(g.y);
        x1 = x1.max(g.x);
        y1 = y1.max(g.y);
    }
    let m = f64::from(run.size.abs()) * 3.0 + 8.0;
    kurbo::Rect::new(
        f64::from(x0) - m,
        f64::from(y0) - m,
        f64::from(x1) + m,
        f64::from(y1) + m,
    )
}

impl Backend for Recorder<'_> {
    fn fill(&mut self, p: &BezPath, rule: Fill, b: &peniko::Brush, transform: kurbo::Affine) {
        let mut h = hasher(1);
        path(&mut h, p);
        h.write_u8(rule as u8);
        brush(&mut h, b);
        self.draw(p.bounding_box(), transform, h);
    }

    fn stroke(
        &mut self,
        p: &BezPath,
        stroke: &Stroke,
        b: &peniko::Brush,
        transform: kurbo::Affine,
    ) {
        let mut h = hasher(2);
        path(&mut h, p);
        debug(&mut h, stroke);
        brush(&mut h, b);
        // Joins reach out up to the miter limit, caps half the width.
        let w = stroke.width.abs() * stroke.miter_limit.max(1.5) + 2.0;
        let w = if w.is_finite() { w } else { f64::INFINITY };
        self.draw(p.bounding_box().inflate(w, w), transform, h);
    }

    fn blurred_rounded_rect(
        &mut self,
        area: &BezPath,
        r: kurbo::Rect,
        radius: f64,
        std_dev: f64,
        c: PColor,
        invert: bool,
        transform: kurbo::Affine,
    ) {
        let mut h = hasher(3);
        path(&mut h, area);
        rect(&mut h, r);
        h.write_u64(radius.to_bits());
        h.write_u64(std_dev.to_bits());
        color(&mut h, c);
        h.write_u8(u8::from(invert));
        self.draw(area.bounding_box(), transform, h);
    }

    fn glyphs(&mut self, run: &GlyphRun, b: &peniko::Brush, transform: kurbo::Affine) {
        let mut h = hasher(4);
        h.write_u64(run.font.blob().id());
        h.write_u32(run.font.index());
        for c in run.font.normalized_coords() {
            h.write_i16(*c);
        }
        h.write_u32(run.size.to_bits());
        h.write_usize(run.glyphs.len());
        for g in &run.glyphs {
            h.write_u32(g.id);
            h.write_u32(g.x.to_bits());
            h.write_u32(g.y.to_bits());
        }
        brush(&mut h, b);
        self.draw(glyph_bounds(run), transform, h);
    }

    fn image(&mut self, i: &Image, transform: kurbo::Affine) {
        let mut h = hasher(5);
        image(&mut h, i);
        let r = kurbo::Rect::new(0.0, 0.0, f64::from(i.width()), f64::from(i.height()));
        self.draw(r, transform, h);
    }

    fn image_pattern(
        &mut self,
        i: &Image,
        area: &BezPath,
        b: kurbo::Affine,
        repeat: (bool, bool),
        smoothing: ImageSmoothing,
        transform: kurbo::Affine,
    ) {
        let mut h = hasher(6);
        image(&mut h, i);
        path(&mut h, area);
        affine(&mut h, b);
        h.write_u8(u8::from(repeat.0) | u8::from(repeat.1) << 1);
        h.write_u8(smoothing as u8);
        self.draw(area.bounding_box(), transform, h);
    }

    fn video(
        &mut self,
        _: &Image,
        area: &BezPath,
        _: kurbo::Affine,
        _: ImageSmoothing,
        transform: kurbo::Affine,
    ) {
        // A new frame may have arrived: never the same as before.
        let mut h = hasher(7);
        h.write_u64(self.serial);
        h.write_u64(self.videos);
        self.videos += 1;
        self.draw(area.bounding_box(), transform, h);
    }

    fn push_mask_layer(&mut self, clip: &BezPath, transform: kurbo::Affine) {
        self.push(clip, transform, hasher(8));
    }

    fn push_layer(&mut self, clip: &BezPath, rule: Fill, opacity: f32, transform: kurbo::Affine) {
        let mut h = hasher(9);
        h.write_u8(rule as u8);
        h.write_u32(opacity.to_bits());
        self.push(clip, transform, h);
    }

    fn push_blend_layer(
        &mut self,
        clip: &BezPath,
        mode: peniko::BlendMode,
        transform: kurbo::Affine,
    ) {
        let mut h = hasher(10);
        h.write_u8(mode.mix as u8);
        h.write_u8(mode.compose as u8);
        self.push(clip, transform, h);
    }

    fn pop_layer(&mut self) {
        if let Some((Some(op), _)) = self.stack.pop() {
            self.ops.push(Op {
                key: op.key ^ POP,
                bounds: op.bounds,
            });
        }
    }
}

/// The bounds of the operations that only one of `old` and `new` has
/// (`None`: too many to be worth it).
fn diff(old: &[Op], new: &[Op]) -> Option<Vec<IBox>> {
    let prefix = old.iter().zip(new).take_while(|(a, b)| a == b).count();
    let (old, new) = (&old[prefix..], &new[prefix..]);
    let suffix = old
        .iter()
        .rev()
        .zip(new.iter().rev())
        .take_while(|(a, b)| a == b)
        .count();
    let (a, b) = (&old[..old.len() - suffix], &new[..new.len() - suffix]);
    if a.is_empty() || b.is_empty() {
        return (a.len() + b.len() <= MAX_EDITS * 8)
            .then(|| a.iter().chain(b).map(|o| o.bounds).collect());
    }
    // Operations one side does not have at all are edits for sure: when
    // they alone are too many, skip the search.
    let in_a: HashSet<Op> = a.iter().copied().collect();
    let in_b: HashSet<Op> = b.iter().copied().collect();
    let certain = a.iter().filter(|o| !in_b.contains(o)).count()
        + b.iter().filter(|o| !in_a.contains(o)).count();
    if certain > MAX_EDITS {
        return None;
    }
    let mut out = Vec::new();
    myers(a, b, MAX_EDITS, &mut out).then_some(out)
}

impl std::hash::Hash for Op {
    fn hash<H: Hasher>(&self, state: &mut H) {
        state.write_u64(self.key);
        for v in self.bounds {
            state.write_i32(v);
        }
    }
}

/// Myers' O(ND) shortest edit script between `a` and `b`, giving up after
/// `max` edits (`false`). The bounds of deleted and inserted operations
/// go to `out`.
fn myers(a: &[Op], b: &[Op], max: usize, out: &mut Vec<IBox>) -> bool {
    let (n, m) = (a.len() as isize, b.len() as isize);
    let max = (n + m).min(max as isize);
    let off = max + 1;
    let mut v = vec![0isize; (2 * max + 3) as usize];
    // Per edit count d: `v` before step d, for diagonals -d-1 ..= d+1.
    let mut trace: Vec<Vec<isize>> = Vec::new();
    let at = |k: isize| (off + k) as usize;
    let mut end = None;
    'search: for d in 0..=max {
        trace.push(v[at(-d - 1)..=at(d + 1)].to_vec());
        let mut k = -d;
        while k <= d {
            let mut x = if k == -d || (k != d && v[at(k - 1)] < v[at(k + 1)]) {
                v[at(k + 1)]
            } else {
                v[at(k - 1)] + 1
            };
            let mut y = x - k;
            while x < n && y < m && a[x as usize] == b[y as usize] {
                x += 1;
                y += 1;
            }
            v[at(k)] = x;
            if x >= n && y >= m {
                end = Some(d);
                break 'search;
            }
            k += 2;
        }
    }
    let Some(_) = end else {
        return false;
    };
    let (mut x, mut y) = (n, m);
    for (d, v) in trace.iter().enumerate().rev() {
        let d = d as isize;
        let get = |k: isize| v[(k + d + 1) as usize];
        let k = x - y;
        let prev_k = if k == -d || (k != d && get(k - 1) < get(k + 1)) {
            k + 1
        } else {
            k - 1
        };
        let prev_x = get(prev_k);
        let prev_y = prev_x - prev_k;
        while x > prev_x && y > prev_y {
            x -= 1;
            y -= 1;
        }
        if d > 0 {
            if x == prev_x {
                out.push(b[prev_y as usize].bounds);
            } else {
                out.push(a[prev_x as usize].bounds);
            }
        }
        x = prev_x;
        y = prev_y;
    }
    true
}

fn area(b: &IBox) -> i64 {
    i64::from(b[2] - b[0]) * i64::from(b[3] - b[1])
}

fn union(a: &IBox, b: &IBox) -> IBox {
    [
        a[0].min(b[0]),
        a[1].min(b[1]),
        a[2].max(b[2]),
        a[3].max(b[3]),
    ]
}

fn overlap(a: &IBox, b: &IBox) -> bool {
    a[0] < b[2] && b[0] < a[2] && a[1] < b[3] && b[1] < a[3]
}

/// Merges `boxes` into at most [`MAX_RECTS`] grid-aligned rectangles
/// that do not overlap (`None`: they cover too much of the window).
fn merge(boxes: Vec<IBox>, size: (u32, u32)) -> Option<Vec<DamageRect>> {
    // Small slack: merging two nearby regions is cheaper than a pass each.
    const SLACK: i64 = (GRID * GRID * 16) as i64;
    let mut out: Vec<IBox> = Vec::new();
    let g = GRID as i32;
    let (w, h) = (size.0 as i32, size.1 as i32);
    for b in boxes {
        if b[0] >= b[2] || b[1] >= b[3] {
            continue;
        }
        // Aligned to the grid (and still within the window).
        let b = [
            b[0] / g * g,
            b[1] / g * g,
            ((b[2] + g - 1) / g * g).min(w),
            ((b[3] + g - 1) / g * g).min(h),
        ];
        out.push(b);
    }
    // Merge overlapping or nearby boxes until none are.
    loop {
        let mut merged = false;
        let mut i = 0;
        while i < out.len() {
            let mut j = i + 1;
            while j < out.len() {
                let u = union(&out[i], &out[j]);
                if overlap(&out[i], &out[j]) || area(&u) <= area(&out[i]) + area(&out[j]) + SLACK {
                    out[i] = u;
                    out.swap_remove(j);
                    merged = true;
                } else {
                    j += 1;
                }
            }
            i += 1;
        }
        if !merged {
            break;
        }
    }
    // At most MAX_RECTS: merge the pairs that grow least.
    while out.len() > MAX_RECTS {
        let mut best = (i64::MAX, 0, 1);
        for i in 0..out.len() {
            for j in i + 1..out.len() {
                let grow = area(&union(&out[i], &out[j])) - area(&out[i]) - area(&out[j]);
                if grow < best.0 {
                    best = (grow, i, j);
                }
            }
        }
        let (_, i, j) = best;
        out[i] = union(&out[i], &out[j]);
        out.swap_remove(j);
        // A merged box may now overlap another.
        let mut k = 0;
        while k < out.len() {
            let mut l = k + 1;
            while l < out.len() {
                if overlap(&out[k], &out[l]) {
                    out[k] = union(&out[k], &out[l]);
                    out.swap_remove(l);
                } else {
                    l += 1;
                }
            }
            k += 1;
        }
    }
    let total: i64 = out.iter().map(area).sum();
    if total as f64 > FULL_FRACTION * f64::from(size.0) * f64::from(size.1) {
        return None;
    }
    let mut rects: Vec<DamageRect> = out.into_iter().map(DamageRect::from_box).collect();
    rects.sort_by_key(|r| (r.y, r.x));
    Some(rects)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn op(key: u64, x: i32) -> Op {
        Op {
            key,
            bounds: [x, 0, x + 10, 10],
        }
    }

    #[test]
    fn myers_finds_the_edits() {
        let a: Vec<Op> = (0..50).map(|i| op(i, i as i32 * 20)).collect();
        let mut b = a.clone();
        b.remove(10);
        b.insert(30, op(1000, 2000));
        b[40] = op(2000, 3000);
        let mut out = Vec::new();
        assert!(myers(&a, &b, 64, &mut out));
        out.sort();
        let mut want = vec![
            a[10].bounds,
            op(1000, 2000).bounds,
            a[40].bounds,
            op(2000, 3000).bounds,
        ];
        want.sort();
        assert_eq!(out, want);
        // A reordering is two edits.
        let mut c = a.clone();
        c.swap(3, 4);
        out.clear();
        assert!(myers(&a, &c, 64, &mut out));
        assert_eq!(out.len(), 2);
        // Giving up.
        let d: Vec<Op> = (100..150).map(|i| op(i, 0)).collect();
        assert!(!myers(&a, &d, 10, &mut out));
    }

    #[test]
    fn merging_aligns_and_bounds_the_count() {
        let size = (1000, 1000);
        let r = merge(vec![[3, 3, 5, 5]], size).unwrap();
        assert_eq!(r, vec![DamageRect::new(0, 0, 16, 16)]);
        // Overlapping boxes merge, far ones stay apart.
        let r = merge(
            vec![[0, 0, 20, 20], [10, 10, 30, 30], [500, 500, 510, 510]],
            size,
        )
        .unwrap();
        assert_eq!(
            r,
            vec![
                DamageRect::new(0, 0, 32, 32),
                DamageRect::new(496, 496, 16, 16)
            ]
        );
        let many = (0..20)
            .map(|i| [i * 48, i * 48, i * 48 + 4, i * 48 + 4])
            .collect();
        let r = merge(many, size).unwrap();
        assert!(r.len() <= MAX_RECTS);
        for (i, a) in r.iter().enumerate() {
            for b in &r[i + 1..] {
                let (a, b) = (
                    [
                        a.x as i32,
                        a.y as i32,
                        (a.x + a.width) as i32,
                        (a.y + a.height) as i32,
                    ],
                    [
                        b.x as i32,
                        b.y as i32,
                        (b.x + b.width) as i32,
                        (b.y + b.height) as i32,
                    ],
                );
                assert!(!overlap(&a, &b));
            }
        }
        assert!(merge(vec![[0, 0, 900, 900]], size).is_none());
    }
}
