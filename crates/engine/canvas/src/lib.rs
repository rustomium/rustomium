//! The Canvas 2D rendering context (HTML §4.12.5, `CanvasRenderingContext2D`
//! and `OffscreenCanvasRenderingContext2D`), independent of JavaScript.
//!
//! [`Context2d`] holds the drawing state (transform, styles, line and text
//! settings, clipping region, state stack), the current default path and
//! the bitmap ([`rustomium_gfx::canvas::CanvasSurface`], rasterized with
//! Vello CPU). The bindings convert WebIDL arguments and call into it;
//! the renderer paints [`Context2d::snapshot`] like a decoded image.
//!
//! - [`path`]: path building (`moveTo`, `arc`, `roundRect`, … and
//!   `Path2D`).
//! - [`font`]: the `font` attribute (CSS shorthand parsing).
//! - [`color`]: colour parsing and the canvas serialization.
//! - [`text`]: the text preparation algorithm and `TextMetrics`.

#![forbid(unsafe_code)]

pub mod color;
pub mod filter;
pub mod font;
pub mod jpeg;
pub mod path;
pub mod text;

use std::sync::Arc;

pub use rustomium_gfx::canvas::{
    CanvasGradient, CanvasImage, CanvasPaint, CanvasPath, CanvasPattern, CanvasSurface, Clip,
    ClipPath, CompositeOp, DrawState, FilterOp, GradientGeometry, IDENTITY, Matrix, PathEl, Shadow,
    Smoothing, StrokeParams, TransferFn, invert, multiply, premultiply, size_ok, unpremultiply,
};
pub use rustomium_gfx::{FillRule, Image, LineCap, LineJoin, RgbaImage};

use crate::color::Rgba8;
use crate::font::FontSpec;
use crate::path::PathBuilder;
use crate::text::{TextAlign, TextBaseline, TextMetrics};

/// The parts of the drawing state that `save()` / `restore()` keep.
#[derive(Clone, Debug)]
pub struct State {
    /// Current transformation matrix.
    pub transform: Matrix,
    /// `fillStyle`.
    pub fill: CanvasPaint,
    /// `strokeStyle`.
    pub stroke: CanvasPaint,
    /// `globalAlpha`.
    pub alpha: f64,
    /// `globalCompositeOperation`.
    pub op: CompositeOp,
    /// Line settings (`lineWidth`, caps, joins, dashes).
    pub line: StrokeParams,
    /// The dash list as set (before doubling odd lengths).
    pub dash_list: Vec<f64>,
    /// `shadowColor`.
    pub shadow_color: Rgba8,
    /// `shadowOffsetX`.
    pub shadow_x: f64,
    /// `shadowOffsetY`.
    pub shadow_y: f64,
    /// `shadowBlur`.
    pub shadow_blur: f64,
    /// `imageSmoothingEnabled` / `imageSmoothingQuality`.
    pub smoothing: Smoothing,
    /// The parsed `font`.
    pub font: FontSpec,
    /// `textAlign`.
    pub align: TextAlign,
    /// `textBaseline`.
    pub baseline: TextBaseline,
    /// Resolved `direction` (true: rtl).
    pub rtl: bool,
    /// `letterSpacing` in px.
    pub letter_spacing: f64,
    /// `wordSpacing` in px.
    pub word_spacing: f64,
    /// The clipping region.
    pub clip: Clip,
    /// `filter` (empty: `none`).
    pub filter: Arc<Vec<FilterOp>>,
}

impl Default for State {
    fn default() -> Self {
        State {
            transform: IDENTITY,
            fill: CanvasPaint::Solid([0.0, 0.0, 0.0, 1.0]),
            stroke: CanvasPaint::Solid([0.0, 0.0, 0.0, 1.0]),
            alpha: 1.0,
            op: CompositeOp::SourceOver,
            line: StrokeParams::default(),
            dash_list: Vec::new(),
            shadow_color: [0, 0, 0, 0],
            shadow_x: 0.0,
            shadow_y: 0.0,
            shadow_blur: 0.0,
            smoothing: Smoothing::Bilinear,
            font: FontSpec::default(),
            align: TextAlign::Start,
            baseline: TextBaseline::Alphabetic,
            rtl: false,
            letter_spacing: 0.0,
            word_spacing: 0.0,
            clip: Clip::default(),
            filter: Arc::default(),
        }
    }
}

/// Most entries of the state stack.
const MAX_STACK: usize = 1 << 16;

/// A 2D rendering context with its bitmap.
#[derive(Debug)]
pub struct Context2d {
    surface: Option<CanvasSurface>,
    width: u32,
    height: u32,
    /// The drawing state.
    pub state: State,
    stack: Vec<State>,
    /// The current default path (device space).
    pub path: PathBuilder,
    next_clip: u64,
    /// Counts bitmap replacements (see [`Context2d::version`]).
    epoch: u64,
    /// Open layers (`beginLayer()`), innermost last.
    layers: Vec<OpenLayer>,
}

/// A layer opened by `beginLayer()`: the bitmap it draws over and the
/// state it is composited with.
#[derive(Debug)]
struct OpenLayer {
    parent: Option<CanvasSurface>,
    state: State,
    filter: Arc<Vec<FilterOp>>,
}

fn finite(v: &[f64]) -> bool {
    v.iter().all(|x| x.is_finite())
}

impl Context2d {
    /// A context with a transparent black bitmap of `width` × `height`
    /// (no bitmap if that is too large: drawing is ignored then).
    pub fn new(width: u32, height: u32) -> Context2d {
        Context2d {
            surface: CanvasSurface::new(width, height),
            width,
            height,
            state: State::default(),
            stack: Vec::new(),
            path: PathBuilder::new(),
            next_clip: 1,
            epoch: 0,
            layers: Vec::new(),
        }
    }

    /// Bitmap width.
    pub fn width(&self) -> u32 {
        self.width
    }

    /// Bitmap height.
    pub fn height(&self) -> u32 {
        self.height
    }

    /// Whether the bitmap could be allocated.
    pub fn has_bitmap(&self) -> bool {
        self.surface.is_some()
    }

    /// A version number that changes whenever the pixels change.
    pub fn version(&self) -> u64 {
        let root = match self.layers.first() {
            Some(l) => l.parent.as_ref(),
            None => self.surface.as_ref(),
        };
        (self.epoch << 40) + root.map_or(0, CanvasSurface::version)
    }

    /// Sets new dimensions (also when unchanged): the bitmap is cleared and
    /// the context reset to its default state.
    pub fn set_size(&mut self, width: u32, height: u32) {
        self.width = width;
        self.height = height;
        self.layers.clear();
        self.surface = CanvasSurface::new(width, height);
        self.epoch += 1;
        self.reset_state();
    }

    /// `reset()`: clears the bitmap and resets all state.
    pub fn reset(&mut self) {
        if !self.layers.is_empty() {
            self.surface = self.layers.swap_remove(0).parent;
            self.layers.clear();
        }
        if let Some(s) = self.surface.as_mut() {
            s.clear();
        }
        self.reset_state();
    }

    fn reset_state(&mut self) {
        self.state = State::default();
        self.stack.clear();
        self.path.clear();
    }

    /// The bitmap under all open layers (what the canvas shows and what
    /// pixel reads see).
    fn root(&mut self) -> Option<&mut CanvasSurface> {
        match self.layers.first_mut() {
            Some(l) => l.parent.as_mut(),
            None => self.surface.as_mut(),
        }
    }

    /// Number of open layers.
    pub fn layer_depth(&self) -> usize {
        self.layers.len()
    }

    /// `beginLayer()`: saves the state and starts drawing into a fresh
    /// transparent layer; inside it `globalAlpha`, the composite operation,
    /// the shadow and `filter` are reset (they apply when the layer ends,
    /// with `filter` — the layer's own filter).
    pub fn begin_layer(&mut self, filter: Vec<FilterOp>) {
        let saved = self.state.clone();
        self.stack.push(saved.clone());
        let fresh = CanvasSurface::new(self.width, self.height);
        let parent = std::mem::replace(&mut self.surface, fresh);
        self.layers.push(OpenLayer {
            parent,
            state: saved,
            filter: Arc::new(filter),
        });
        let s = &mut self.state;
        s.alpha = 1.0;
        s.op = CompositeOp::SourceOver;
        s.shadow_color = [0, 0, 0, 0];
        s.shadow_x = 0.0;
        s.shadow_y = 0.0;
        s.shadow_blur = 0.0;
        s.filter = Arc::default();
    }

    /// `endLayer()`: composites the innermost layer onto the bitmap below
    /// with the state saved by `beginLayer()` (which is restored). Returns
    /// `false` without an open layer.
    pub fn end_layer(&mut self) -> bool {
        let Some(layer) = self.layers.pop() else {
            return false;
        };
        let image = self
            .surface
            .as_mut()
            .and_then(CanvasSurface::as_canvas_image);
        self.surface = layer.parent;
        // Drop states saved inside the layer, then its own entry.
        self.stack.pop();
        self.state = layer.state;
        let Some(image) = image else {
            return true;
        };
        let mut filter = (*layer.filter).clone();
        filter.extend(self.state.filter.iter().cloned());
        let clip = self.state.clip.clone();
        let (w, h) = (f64::from(self.width), f64::from(self.height));
        let st = DrawState {
            transform: IDENTITY,
            clip: &clip,
            filter: &filter,
            smoothing: Smoothing::Off,
            ..self.draw_state()
        };
        if let Some(s) = self.surface.as_mut() {
            s.draw_image(&image, [0.0, 0.0, w, h], [0.0, 0.0, w, h], &st);
        }
        true
    }

    /// `save()`.
    pub fn save(&mut self) {
        if self.stack.len() < MAX_STACK {
            self.stack.push(self.state.clone());
        }
    }

    /// `restore()`; returns whether a state was popped.
    pub fn restore(&mut self) -> bool {
        match self.stack.pop() {
            Some(s) => {
                self.state = s;
                true
            }
            None => false,
        }
    }

    // ------------------------------------------------------------ transforms

    /// `transform(a, b, c, d, e, f)`.
    pub fn transform(&mut self, m: Matrix) {
        if finite(&m) {
            self.state.transform = multiply(&self.state.transform, &m);
        }
    }

    /// `setTransform(a, b, c, d, e, f)`.
    pub fn set_transform(&mut self, m: Matrix) {
        if finite(&m) {
            self.state.transform = m;
        }
    }

    /// `scale(x, y)`.
    pub fn scale(&mut self, x: f64, y: f64) {
        self.transform([x, 0.0, 0.0, y, 0.0, 0.0]);
    }

    /// `rotate(angle)`.
    pub fn rotate(&mut self, a: f64) {
        if a.is_finite() {
            let (s, c) = a.sin_cos();
            self.transform([c, s, -s, c, 0.0, 0.0]);
        }
    }

    /// `translate(x, y)`.
    pub fn translate(&mut self, x: f64, y: f64) {
        self.transform([1.0, 0.0, 0.0, 1.0, x, y]);
    }

    // ------------------------------------------------------------ drawing

    fn shadow(&self) -> Option<Shadow> {
        let s = &self.state;
        Some(Shadow {
            color: color::to_f32(s.shadow_color),
            offset_x: s.shadow_x,
            offset_y: s.shadow_y,
            blur: s.shadow_blur,
        })
        .filter(Shadow::visible)
    }

    fn draw_state(&self) -> DrawState<'_> {
        DrawState {
            transform: self.state.transform,
            alpha: self.state.alpha as f32,
            op: self.state.op,
            clip: &self.state.clip,
            filter: &self.state.filter,
            shadow: self.shadow(),
            smoothing: self.state.smoothing,
        }
    }

    fn rect_path(x: f64, y: f64, w: f64, h: f64) -> CanvasPath {
        CanvasPath {
            els: vec![
                PathEl::MoveTo(x, y),
                PathEl::LineTo(x + w, y),
                PathEl::LineTo(x + w, y + h),
                PathEl::LineTo(x, y + h),
                PathEl::Close,
            ],
        }
    }

    /// `fillRect()`.
    pub fn fill_rect(&mut self, x: f64, y: f64, w: f64, h: f64) {
        if !finite(&[x, y, w, h]) || w == 0.0 || h == 0.0 {
            return;
        }
        let p = Self::rect_path(x, y, w, h).transformed(&self.state.transform);
        let paint = self.state.fill.clone();
        let st = self.draw_state();
        let st = DrawState {
            clip: &self.state.clip.clone(),
            filter: &self.state.filter.clone(),
            ..st
        };
        if let Some(s) = self.surface.as_mut() {
            s.fill_path(&p, FillRule::NonZero, &paint, &st);
        }
    }

    /// `strokeRect()`.
    pub fn stroke_rect(&mut self, x: f64, y: f64, w: f64, h: f64) {
        if !finite(&[x, y, w, h]) {
            return;
        }
        if w == 0.0 && h == 0.0 {
            return;
        }
        // A zero width or height gives a closed degenerate path (joins, no
        // caps).
        let p = Self::rect_path(x, y, w, h);
        self.stroke_user_path(&p);
    }

    /// `clearRect()`.
    pub fn clear_rect(&mut self, x: f64, y: f64, w: f64, h: f64) {
        if !finite(&[x, y, w, h]) || w == 0.0 || h == 0.0 {
            return;
        }
        let m = self.state.transform;
        let clip = self.state.clip.clone();
        if let Some(s) = self.surface.as_mut() {
            s.clear_rect(x, y, w, h, &m, &clip);
        }
    }

    /// `fill(fillRule)` / `fill(path, fillRule)` (`path` in user space).
    pub fn fill(&mut self, path: Option<&CanvasPath>, rule: FillRule) {
        let device;
        let p = match path {
            Some(p) => {
                device = p.transformed(&self.state.transform);
                &device
            }
            None => &self.path.path,
        };
        if p.is_empty() {
            return;
        }
        let p = p.clone();
        let paint = self.state.fill.clone();
        let clip = self.state.clip.clone();
        let filter = self.state.filter.clone();
        let st = DrawState {
            clip: &clip,
            filter: &filter,
            ..self.draw_state()
        };
        if let Some(s) = self.surface.as_mut() {
            s.fill_path(&p, rule, &paint, &st);
        }
    }

    /// `stroke()` / `stroke(path)` (`path` in user space).
    pub fn stroke(&mut self, path: Option<&CanvasPath>) {
        match path {
            Some(p) => {
                let p = p.clone();
                self.stroke_user_path(&p);
            }
            None => {
                let Some(inv) = invert(&self.state.transform) else {
                    return;
                };
                let user = self.path.path.transformed(&inv);
                self.stroke_user_path(&user);
            }
        }
    }

    fn stroke_user_path(&mut self, p: &CanvasPath) {
        if p.is_empty() {
            return;
        }
        let paint = self.state.stroke.clone();
        let line = self.state.line.clone();
        let clip = self.state.clip.clone();
        let filter = self.state.filter.clone();
        let st = DrawState {
            clip: &clip,
            filter: &filter,
            ..self.draw_state()
        };
        if let Some(s) = self.surface.as_mut() {
            s.stroke_path(p, &line, &paint, &st);
        }
    }

    /// `clip(fillRule)` / `clip(path, fillRule)`.
    pub fn clip(&mut self, path: Option<&CanvasPath>, rule: FillRule) {
        let p = match path {
            Some(p) => p.transformed(&self.state.transform),
            None => self.path.path.clone(),
        };
        let mut paths: Vec<ClipPath> = (*self.state.clip.paths).clone();
        paths.push(ClipPath { path: p, rule });
        self.state.clip = Clip {
            id: self.next_clip,
            paths: Arc::new(paths),
        };
        self.next_clip += 1;
    }

    /// `isPointInPath()` (`x`, `y` in canvas pixels).
    pub fn is_point_in_path(
        &self,
        path: Option<&CanvasPath>,
        x: f64,
        y: f64,
        rule: FillRule,
    ) -> bool {
        if !finite(&[x, y]) {
            return false;
        }
        match path {
            Some(p) => p.transformed(&self.state.transform).contains(x, y, rule),
            None => self.path.path.contains(x, y, rule),
        }
    }

    /// `isPointInStroke()`.
    pub fn is_point_in_stroke(&self, path: Option<&CanvasPath>, x: f64, y: f64) -> bool {
        if !finite(&[x, y]) {
            return false;
        }
        let Some(inv) = invert(&self.state.transform) else {
            return false;
        };
        let (ux, uy) = rustomium_gfx::canvas::apply(&inv, x, y);
        let user;
        let p = match path {
            Some(p) => p,
            None => {
                user = self.path.path.transformed(&inv);
                &user
            }
        };
        p.stroke_contains(ux, uy, &self.state.line)
    }

    /// `drawImage()`: `src` and `dst` are `(x, y, w, h)` (negative sizes
    /// allowed: they are normalized here).
    pub fn draw_image(&mut self, image: &CanvasImage, src: [f64; 4], dst: [f64; 4]) {
        if !finite(&src) || !finite(&dst) {
            return;
        }
        let norm = |r: [f64; 4]| {
            let (mut x, mut y, mut w, mut h) = (r[0], r[1], r[2], r[3]);
            if w < 0.0 {
                x += w;
                w = -w;
            }
            if h < 0.0 {
                y += h;
                h = -h;
            }
            [x, y, w, h]
        };
        let (mut s, mut d) = (norm(src), norm(dst));
        if s[2] == 0.0 || s[3] == 0.0 || d[2] == 0.0 || d[3] == 0.0 {
            return;
        }
        // HTML: a source rectangle reaching outside the image is clipped to
        // it, and the destination rectangle by the same proportion.
        let (iw, ih) = (f64::from(image.width()), f64::from(image.height()));
        let (kx, ky) = (d[2] / s[2], d[3] / s[3]);
        if s[0] < 0.0 {
            d[0] -= s[0] * kx;
            d[2] += s[0] * kx;
            s[2] += s[0];
            s[0] = 0.0;
        }
        if s[1] < 0.0 {
            d[1] -= s[1] * ky;
            d[3] += s[1] * ky;
            s[3] += s[1];
            s[1] = 0.0;
        }
        if s[0] + s[2] > iw {
            let over = s[0] + s[2] - iw;
            s[2] -= over;
            d[2] -= over * kx;
        }
        if s[1] + s[3] > ih {
            let over = s[1] + s[3] - ih;
            s[3] -= over;
            d[3] -= over * ky;
        }
        if s[2] <= 0.0 || s[3] <= 0.0 || d[2] <= 0.0 || d[3] <= 0.0 {
            return;
        }
        let clip = self.state.clip.clone();
        let filter = self.state.filter.clone();
        let st = DrawState {
            clip: &clip,
            filter: &filter,
            ..self.draw_state()
        };
        if let Some(surface) = self.surface.as_mut() {
            surface.draw_image(image, s, d, &st);
        }
    }

    /// Draws or measures text: lays it out with the current font and text
    /// settings.
    pub fn layout_text(
        &self,
        fonts: &mut rustomium_text::FontContext,
        text: &str,
    ) -> text::LaidText {
        let s = &self.state;
        text::layout(
            fonts,
            text,
            &s.font,
            s.align,
            s.baseline,
            s.rtl,
            s.letter_spacing,
            s.word_spacing,
        )
    }

    /// `fillText()` / `strokeText()`.
    pub fn draw_text(
        &mut self,
        fonts: &mut rustomium_text::FontContext,
        text: &str,
        x: f64,
        y: f64,
        max_width: Option<f64>,
        stroke: bool,
    ) {
        if !finite(&[x, y]) {
            return;
        }
        if let Some(m) = max_width
            && (m.is_nan() || m <= 0.0)
        {
            return;
        }
        let laid = self.layout_text(fonts, text);
        if laid.runs.is_empty() {
            return;
        }
        // Squeeze horizontally to fit `maxWidth`.
        let sx = match max_width {
            Some(m) if m.is_finite() && laid.width > m => m / laid.width,
            _ => 1.0,
        };
        let text_m: Matrix = [sx, 0.0, 0.0, 1.0, x, y];
        let paint = if stroke {
            self.state.stroke.clone()
        } else {
            self.state.fill.clone()
        };
        let line = self.state.line.clone();
        let clip = self.state.clip.clone();
        let filter = self.state.filter.clone();
        let st = DrawState {
            clip: &clip,
            filter: &filter,
            ..self.draw_state()
        };
        if let Some(s) = self.surface.as_mut() {
            s.draw_glyphs(&laid.runs, &text_m, stroke.then_some(&line), &paint, &st);
        }
    }

    /// `measureText()`.
    pub fn measure_text(&self, fonts: &mut rustomium_text::FontContext, text: &str) -> TextMetrics {
        self.layout_text(fonts, text).metrics
    }

    // ------------------------------------------------------------ pixels

    /// `getImageData()` pixels (non-premultiplied RGBA), `None` without a
    /// bitmap.
    pub fn get_image_data(&mut self, x: i64, y: i64, w: u32, h: u32) -> Vec<u8> {
        match self.root() {
            Some(s) => s.get_image_data(x, y, w, h),
            None => vec![0; w as usize * h as usize * 4],
        }
    }

    /// `putImageData()`.
    #[allow(clippy::too_many_arguments)]
    pub fn put_image_data(
        &mut self,
        data: &[u8],
        w: u32,
        h: u32,
        dx: i64,
        dy: i64,
        dirty: (i64, i64, i64, i64),
    ) {
        if let Some(s) = self.root() {
            s.put_image_data(data, w, h, dx, dy, dirty);
        }
    }

    /// The bitmap as an image for display.
    pub fn snapshot(&mut self) -> Option<Image> {
        self.root()?.snapshot()
    }

    /// The bitmap as a drawable image.
    pub fn as_canvas_image(&mut self) -> Option<CanvasImage> {
        self.root()?.as_canvas_image()
    }

    /// The bitmap encoded as `mime` (see [`encode_image`]).
    pub fn encode(&mut self, mime: &str, quality: Option<f64>) -> Option<(Vec<u8>, &'static str)> {
        let (w, h) = (self.width, self.height);
        let s = self.root()?;
        if w == 0 || h == 0 {
            return None;
        }
        let data = s.unpremultiplied();
        encode_image(w, h, data, mime, quality)
    }
    /// The bitmap as PNG.
    pub fn to_png(&mut self) -> Option<Vec<u8>> {
        self.root()?.to_png()
    }

    /// Replaces the bitmap's pixels with premultiplied RGBA of the same
    /// size.
    pub fn set_premultiplied(&mut self, data: &[u8]) {
        if let Some(s) = self.root() {
            s.set_premultiplied(data);
        }
    }
}

/// Encodes non-premultiplied RGBA pixels as PNG (for blank canvases).
pub fn encode_png(width: u32, height: u32, data: Vec<u8>) -> Option<Vec<u8>> {
    rustomium_gfx::RgbaImage {
        width,
        height,
        data,
    }
    .to_png()
    .ok()
}

/// Decodes a PNG to straight RGBA (`navigator.clipboard.write()` checks
/// and sanitizes `image/png` this way). `None` if it is malformed or its
/// pixels would take more than `max_bytes`.
pub fn decode_png(bytes: &[u8], max_bytes: usize) -> Option<(u32, u32, Vec<u8>)> {
    // The IHDR chunk comes first: check the size before decoding.
    if bytes.len() < 24 || &bytes[..8] != b"\x89PNG\r\n\x1a\n" || &bytes[12..16] != b"IHDR" {
        return None;
    }
    let dim = |i: usize| u32::from_be_bytes([bytes[i], bytes[i + 1], bytes[i + 2], bytes[i + 3]]);
    let (w, h) = (dim(16), dim(20));
    if w == 0 || h == 0 || u64::from(w) * u64::from(h) * 4 > max_bytes as u64 {
        return None;
    }
    let img = rustomium_gfx::RgbaImage::from_png(bytes).ok()?;
    Some((img.width, img.height, img.data))
}

/// Encodes non-premultiplied RGBA pixels for `toDataURL()` / `toBlob()` /
/// `convertToBlob()`: `image/jpeg` (quality 0–1, default 0.92) and
/// `image/webp` (lossless) are supported, any other type gives PNG.
/// Returns the bytes and the MIME type used.
pub fn encode_image(
    width: u32,
    height: u32,
    rgba: Vec<u8>,
    mime: &str,
    quality: Option<f64>,
) -> Option<(Vec<u8>, &'static str)> {
    let quality = quality.filter(|q| (0.0..=1.0).contains(q));
    match mime.to_ascii_lowercase().as_str() {
        "image/jpeg" => jpeg::encode_jpeg(width, height, &rgba, quality.unwrap_or(0.92))
            .map(|b| (b, "image/jpeg")),
        "image/webp" => {
            let mut out = Vec::new();
            image_webp::WebPEncoder::new(&mut out)
                .encode(&rgba, width, height, image_webp::ColorType::Rgba8)
                .ok()?;
            Some((out, "image/webp"))
        }
        _ => encode_png(width, height, rgba).map(|b| (b, "image/png")),
    }
}
/// The length of SVG path data, and the point at `distance` along it.
pub fn svg_path_measure(d: &str, distance: f64) -> (f64, Option<(f64, f64)>) {
    let p = rustomium_svg::parse_path(d);
    let at = rustomium_svg::path_point(&p, distance as f32);
    (
        f64::from(rustomium_svg::path_length(&p)),
        at.map(|q| (f64::from(q.x), f64::from(q.y))),
    )
}

/// Parses SVG path data (the `Path2D(string)` constructor).
pub fn parse_svg_path(d: &str) -> CanvasPath {
    use rustomium_gfx::PathEl as G;
    let p = rustomium_svg::parse_path(d);
    let f = |v: f32| f64::from(v);
    let els = p
        .elements()
        .iter()
        .map(|e| match *e {
            G::MoveTo(a) => PathEl::MoveTo(f(a.x), f(a.y)),
            G::LineTo(a) => PathEl::LineTo(f(a.x), f(a.y)),
            G::QuadTo(a, b) => PathEl::QuadTo(f(a.x), f(a.y), f(b.x), f(b.y)),
            G::CurveTo(a, b, c) => PathEl::CubicTo(f(a.x), f(a.y), f(b.x), f(b.y), f(c.x), f(c.y)),
            G::Close => PathEl::Close,
        })
        .collect();
    CanvasPath { els }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fill_rect_and_transform() {
        let mut c = Context2d::new(100, 50);
        c.state.fill = CanvasPaint::Solid([0.0, 1.0, 0.0, 1.0]);
        c.translate(50.0, 0.0);
        c.fill_rect(0.0, 0.0, 50.0, 50.0);
        assert_eq!(c.get_image_data(75, 25, 1, 1), vec![0, 255, 0, 255]);
        assert_eq!(c.get_image_data(25, 25, 1, 1), vec![0, 0, 0, 0]);
    }

    #[test]
    fn save_restore() {
        let mut c = Context2d::new(10, 10);
        c.save();
        c.state.alpha = 0.5;
        assert!(c.restore());
        assert_eq!(c.state.alpha, 1.0);
        assert!(!c.restore());
    }

    #[test]
    fn path_fill_and_hit_test() {
        let mut c = Context2d::new(100, 50);
        c.state.fill = CanvasPaint::Solid([0.0, 1.0, 0.0, 1.0]);
        let m = c.state.transform;
        c.path
            .arc(&m, 50.0, 25.0, 20.0, 0.0, std::f64::consts::TAU, false)
            .unwrap();
        assert!(c.is_point_in_path(None, 50.0, 25.0, FillRule::NonZero));
        assert!(!c.is_point_in_path(None, 5.0, 5.0, FillRule::NonZero));
        c.fill(None, FillRule::NonZero);
        assert_eq!(c.get_image_data(50, 25, 1, 1), vec![0, 255, 0, 255]);
        assert_eq!(c.get_image_data(5, 5, 1, 1), vec![0, 0, 0, 0]);
    }

    #[test]
    fn text_draws_and_measures() {
        let mut fonts = rustomium_text::FontContext::bundled_only();
        let mut c = Context2d::new(200, 50);
        c.state.font = font::parse_font("40px sans-serif", 10.0).unwrap();
        let m = c.measure_text(&mut fonts, "Hello");
        assert!(m.width > 50.0 && m.width < 150.0, "{}", m.width);
        assert!(m.actual_ascent > 20.0 && m.actual_ascent < 40.0);
        c.draw_text(&mut fonts, "Hello", 0.0, 40.0, None, false);
        let data = c.get_image_data(0, 0, 200, 50);
        assert!(data.chunks(4).any(|p| p[3] == 255));
        // maxWidth squeezes the text.
        let mut c2 = Context2d::new(200, 50);
        c2.state.font = c.state.font.clone();
        c2.draw_text(&mut fonts, "Hello", 0.0, 40.0, Some(20.0), false);
        let data = c2.get_image_data(25, 0, 175, 50);
        assert!(data.chunks(4).all(|p| p[3] == 0));
    }

    #[test]
    fn encodes_jpeg_and_webp_that_decode() {
        let mut c = Context2d::new(16, 8);
        c.state.fill = CanvasPaint::Solid([0.0, 1.0, 0.0, 1.0]);
        c.fill_rect(0.0, 0.0, 16.0, 8.0);
        let (jpeg, mime) = c.encode("image/jpeg", Some(0.9)).unwrap();
        assert_eq!(mime, "image/jpeg");
        let mut d = zune_jpeg::JpegDecoder::new(std::io::Cursor::new(&jpeg));
        let px = d.decode().unwrap();
        let info = d.info().unwrap();
        assert_eq!((info.width, info.height), (16, 8));
        // Green survives (RGB output).
        assert!(px[1] > 240 && px[0] < 15 && px[2] < 15, "{:?}", &px[..3]);
        let (webp, mime) = c.encode("image/webp", None).unwrap();
        assert_eq!(mime, "image/webp");
        let mut w = image_webp::WebPDecoder::new(std::io::Cursor::new(&webp)).unwrap();
        assert_eq!(w.dimensions(), (16, 8));
        let mut buf = vec![0; w.output_buffer_size().unwrap()];
        w.read_image(&mut buf).unwrap();
        assert_eq!(&buf[..4], &[0, 255, 0, 255]);
        // Unknown types fall back to PNG.
        assert_eq!(c.encode("image/bogus", None).unwrap().1, "image/png");
    }

    #[test]
    fn layers_composite_with_saved_state() {
        let mut c = Context2d::new(10, 10);
        c.state.alpha = 0.5;
        c.begin_layer(Vec::new());
        assert_eq!(c.state.alpha, 1.0);
        c.state.fill = CanvasPaint::Solid([1.0, 0.0, 0.0, 1.0]);
        c.fill_rect(0.0, 0.0, 10.0, 10.0);
        // Nothing reaches the canvas before endLayer().
        assert_eq!(c.get_image_data(5, 5, 1, 1), vec![0, 0, 0, 0]);
        assert!(c.end_layer());
        assert_eq!(c.state.alpha, 0.5);
        let p = c.get_image_data(5, 5, 1, 1);
        assert_eq!(p[0], 255);
        assert!((i32::from(p[3]) - 128).abs() <= 1, "{p:?}");
        assert!(!c.end_layer());
    }

    /// `beginPath(); rect(x, y, w, h); clip()`.
    fn clip_rect(c: &mut Context2d, x: f64, y: f64, w: f64, h: f64) {
        c.path.clear();
        let m = c.state.transform;
        c.path.rect(&m, x, y, w, h);
        c.clip(None, FillRule::NonZero);
    }

    fn solid(c: &mut Context2d, r: f32, g: f32, b: f32) {
        c.state.fill = CanvasPaint::Solid([r, g, b, 1.0]);
    }

    #[test]
    fn many_draws_under_one_clip_stay_clipped() {
        // A chart area off the pixel grid with a few thousand points, some
        // of them across its edges (the surface skips or shrinks the clip
        // layers of the points it can).
        let mut c = Context2d::new(100, 60);
        c.save();
        clip_rect(&mut c, 10.5, 10.5, 60.0, 30.0);
        solid(&mut c, 0.0, 1.0, 0.0);
        for i in 0..6000 {
            let (x, y) = (f64::from(i % 100), f64::from(i / 100 % 60));
            c.fill_rect(x - 1.0, y - 1.0, 3.0, 3.0);
        }
        c.restore();
        assert_eq!(c.get_image_data(40, 25, 1, 1), vec![0, 255, 0, 255]);
        assert_eq!(c.get_image_data(11, 11, 1, 1), vec![0, 255, 0, 255]);
        assert_eq!(c.get_image_data(69, 39, 1, 1), vec![0, 255, 0, 255]);
        for (x, y) in [(9, 25), (71, 25), (40, 9), (40, 41), (0, 0), (99, 59)] {
            assert_eq!(c.get_image_data(x, y, 1, 1), vec![0, 0, 0, 0], "{x},{y}");
        }
        // The clip applies to each point: nine of them overlap on every
        // half covered edge pixel and each leaves half of what was there
        // (clipping them as one group would leave half in total).
        let edge = c.get_image_data(10, 25, 1, 1);
        assert!(edge[3] >= 250, "{edge:?}");
    }

    #[test]
    fn save_restore_and_nested_clips_between_draws() {
        let mut c = Context2d::new(100, 60);
        solid(&mut c, 1.0, 0.0, 0.0);
        c.save();
        clip_rect(&mut c, 10.0, 10.0, 60.0, 30.0);
        c.fill_rect(0.0, 0.0, 100.0, 60.0);
        // A save / restore pair that does not touch the clip.
        c.save();
        solid(&mut c, 0.0, 1.0, 0.0);
        c.restore();
        c.fill_rect(0.0, 0.0, 100.0, 60.0);
        // A nested clip, undone by restore.
        c.save();
        clip_rect(&mut c, 20.0, 0.0, 10.0, 60.0);
        solid(&mut c, 0.0, 0.0, 1.0);
        c.fill_rect(0.0, 0.0, 100.0, 60.0);
        c.fill_rect(0.0, 0.0, 100.0, 60.0);
        c.restore();
        solid(&mut c, 0.0, 1.0, 0.0);
        c.fill_rect(50.0, 0.0, 100.0, 60.0);
        c.restore();
        // No clip any more.
        solid(&mut c, 1.0, 1.0, 0.0);
        c.fill_rect(90.0, 50.0, 10.0, 10.0);
        assert_eq!(c.get_image_data(15, 20, 1, 1), vec![255, 0, 0, 255]);
        assert_eq!(c.get_image_data(25, 20, 1, 1), vec![0, 0, 255, 255]);
        assert_eq!(c.get_image_data(25, 5, 1, 1), vec![0, 0, 0, 0]);
        assert_eq!(c.get_image_data(40, 20, 1, 1), vec![255, 0, 0, 255]);
        assert_eq!(c.get_image_data(60, 20, 1, 1), vec![0, 255, 0, 255]);
        assert_eq!(c.get_image_data(80, 20, 1, 1), vec![0, 0, 0, 0]);
        assert_eq!(c.get_image_data(95, 55, 1, 1), vec![255, 255, 0, 255]);
    }

    #[test]
    fn resize_and_reset_forget_the_clip_of_pending_draws() {
        for resize in [false, true] {
            let mut c = Context2d::new(100, 60);
            clip_rect(&mut c, 10.5, 10.5, 20.0, 20.0);
            solid(&mut c, 1.0, 0.0, 0.0);
            c.fill_rect(0.0, 0.0, 100.0, 60.0);
            c.fill_rect(0.0, 0.0, 100.0, 60.0);
            // Nothing was read back: the draws are still queued.
            if resize {
                c.set_size(100, 60);
            } else {
                c.reset();
            }
            solid(&mut c, 0.0, 1.0, 0.0);
            c.fill_rect(50.0, 0.0, 50.0, 60.0);
            assert_eq!(c.get_image_data(20, 20, 1, 1), vec![0, 0, 0, 0]);
            assert_eq!(c.get_image_data(75, 5, 1, 1), vec![0, 255, 0, 255]);
            // A new clip after the reset clips again.
            clip_rect(&mut c, 0.0, 0.0, 10.0, 10.0);
            solid(&mut c, 0.0, 0.0, 1.0);
            c.fill_rect(0.0, 0.0, 100.0, 60.0);
            c.fill_rect(0.0, 0.0, 100.0, 60.0);
            assert_eq!(c.get_image_data(5, 5, 1, 1), vec![0, 0, 255, 255]);
            assert_eq!(c.get_image_data(75, 5, 1, 1), vec![0, 255, 0, 255]);
            assert_eq!(c.get_image_data(20, 20, 1, 1), vec![0, 0, 0, 0]);
        }
    }

    #[test]
    fn canvas_copies_and_layers_see_clipped_pending_draws() {
        // drawImage(canvas) / transferToImageBitmap() take the pixels
        // while clipped draws are still queued.
        let mut c = Context2d::new(100, 60);
        clip_rect(&mut c, 10.5, 10.5, 20.0, 20.0);
        solid(&mut c, 1.0, 0.0, 0.0);
        c.fill_rect(0.0, 0.0, 100.0, 60.0);
        c.fill_rect(0.0, 0.0, 50.0, 60.0);
        let copy = c.as_canvas_image().unwrap();
        let px = copy.premultiplied_pixels().unwrap();
        assert_eq!(px[(20 * 100 + 20) * 4..][..4], [255, 0, 0, 255]);
        assert_eq!(px[(20 * 100 + 40) * 4..][..4], [0, 0, 0, 0]);
        // More draws under the same clip, then the copy drawn back (still
        // clipped), then a layer.
        solid(&mut c, 0.0, 1.0, 0.0);
        c.fill_rect(0.0, 0.0, 100.0, 15.0);
        c.draw_image(&copy, [0.0, 0.0, 100.0, 60.0], [0.0, 5.0, 100.0, 60.0]);
        c.begin_layer(Vec::new());
        solid(&mut c, 0.0, 0.0, 1.0);
        c.fill_rect(0.0, 0.0, 100.0, 60.0);
        c.fill_rect(0.0, 0.0, 100.0, 60.0);
        assert_eq!(c.get_image_data(20, 12, 1, 1), vec![0, 255, 0, 255]);
        assert!(c.end_layer());
        assert_eq!(c.get_image_data(20, 20, 1, 1), vec![0, 0, 255, 255]);
        assert_eq!(c.get_image_data(40, 20, 1, 1), vec![0, 0, 0, 0]);
        assert_eq!(c.get_image_data(20, 40, 1, 1), vec![0, 0, 0, 0]);
    }

    #[test]
    fn filter_blurs_and_recolors() {
        let mut c = Context2d::new(20, 20);
        c.state.filter = Arc::new(filter::parse_filter("invert(1)", 10.0, [0, 0, 0, 255]).unwrap());
        c.state.fill = CanvasPaint::Solid([1.0, 0.0, 0.0, 1.0]);
        c.fill_rect(0.0, 0.0, 20.0, 20.0);
        assert_eq!(c.get_image_data(10, 10, 1, 1), vec![0, 255, 255, 255]);
        let mut b = Context2d::new(20, 20);
        b.state.filter = Arc::new(vec![FilterOp::Blur(2.0, 2.0)]);
        b.fill_rect(5.0, 5.0, 10.0, 10.0);
        // The edge is soft, the outside picks up some of the shape.
        assert!(b.get_image_data(4, 10, 1, 1)[3] > 0);
        assert!(b.get_image_data(10, 10, 1, 1)[3] > 200);
    }
}
