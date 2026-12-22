//! Pixel operations of the filter primitives (Filter Effects 1 §9) on
//! premultiplied RGBA `f32` buffers.
//!
//! Every buffer covers the whole filter raster; a primitive computes its
//! result inside its subregion ([`IRect`]) and leaves the rest
//! transparent. Colour operations un-premultiply where the specification
//! says they work on non-premultiplied values.

use std::sync::OnceLock;

/// A premultiplied RGBA pixel, components 0–1.
pub(crate) type Px = [f32; 4];

/// A rectangle of whole pixels (`x1`, `y1` exclusive).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct IRect {
    pub(crate) x0: i32,
    pub(crate) y0: i32,
    pub(crate) x1: i32,
    pub(crate) y1: i32,
}

impl IRect {
    pub(crate) const EMPTY: IRect = IRect {
        x0: 0,
        y0: 0,
        x1: 0,
        y1: 0,
    };

    pub(crate) fn new(x0: i32, y0: i32, x1: i32, y1: i32) -> IRect {
        IRect { x0, y0, x1, y1 }
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.x1 <= self.x0 || self.y1 <= self.y0
    }

    pub(crate) fn intersect(&self, o: &IRect) -> IRect {
        let r = IRect::new(
            self.x0.max(o.x0),
            self.y0.max(o.y0),
            self.x1.min(o.x1),
            self.y1.min(o.y1),
        );
        if r.is_empty() { IRect::EMPTY } else { r }
    }

    pub(crate) fn union(&self, o: &IRect) -> IRect {
        if self.is_empty() {
            return *o;
        }
        if o.is_empty() {
            return *self;
        }
        IRect::new(
            self.x0.min(o.x0),
            self.y0.min(o.y0),
            self.x1.max(o.x1),
            self.y1.max(o.y1),
        )
    }

    pub(crate) fn width(&self) -> i32 {
        (self.x1 - self.x0).max(0)
    }

    pub(crate) fn height(&self) -> i32 {
        (self.y1 - self.y0).max(0)
    }

    fn contains(&self, x: i32, y: i32) -> bool {
        x >= self.x0 && x < self.x1 && y >= self.y0 && y < self.y1
    }
}

/// A filter raster: premultiplied pixels in sRGB or linearRGB.
#[derive(Clone, Debug)]
pub(crate) struct Buffer {
    pub(crate) w: usize,
    pub(crate) h: usize,
    pub(crate) px: Vec<Px>,
    pub(crate) linear: bool,
}

impl Buffer {
    pub(crate) fn new(w: usize, h: usize, linear: bool) -> Buffer {
        Buffer {
            w,
            h,
            px: vec![[0.0; 4]; w * h],
            linear,
        }
    }

    /// The whole raster.
    pub(crate) fn bounds(&self) -> IRect {
        IRect::new(0, 0, self.w as i32, self.h as i32)
    }

    /// The pixel at (x, y), transparent outside.
    #[inline]
    pub(crate) fn get(&self, x: i32, y: i32) -> Px {
        if x < 0 || y < 0 || x as usize >= self.w || y as usize >= self.h {
            [0.0; 4]
        } else {
            self.px[y as usize * self.w + x as usize]
        }
    }

    /// Clears everything outside `r`.
    pub(crate) fn clip(&mut self, r: IRect) {
        let r = r.intersect(&self.bounds());
        for y in 0..self.h {
            let row = &mut self.px[y * self.w..(y + 1) * self.w];
            if (y as i32) < r.y0 || (y as i32) >= r.y1 {
                row.fill([0.0; 4]);
                continue;
            }
            row[..r.x0 as usize].fill([0.0; 4]);
            row[r.x1 as usize..].fill([0.0; 4]);
        }
    }

    /// This buffer in the given colour space.
    pub(crate) fn into_space(mut self, linear: bool) -> Buffer {
        if self.linear != linear {
            let lut = if linear {
                to_linear_lut()
            } else {
                to_srgb_lut()
            };
            for p in &mut self.px {
                let a = p[3];
                if a <= 0.0 {
                    continue;
                }
                for c in &mut p[..3] {
                    *c = lookup(lut, *c / a) * a;
                }
            }
            self.linear = linear;
        }
        self
    }

    /// An empty buffer of the same size and space.
    pub(crate) fn blank(&self) -> Buffer {
        Buffer::new(self.w, self.h, self.linear)
    }

    /// Writes `f` of each pixel of `src` (of the same size) in `r`.
    fn map_from(&mut self, src: &Buffer, r: IRect, f: impl Fn(Px) -> Px) {
        let r = r.intersect(&self.bounds());
        for y in r.y0..r.y1 {
            let row = y as usize * self.w;
            let row = row + r.x0 as usize..row + r.x1 as usize;
            for (o, p) in self.px[row.clone()].iter_mut().zip(&src.px[row]) {
                *o = f(*p);
            }
        }
    }

    /// Calls `f` with the coordinates of each pixel of `r` (clipped to the
    /// raster) and writes its result there.
    fn fill_with(&mut self, r: IRect, mut f: impl FnMut(i32, i32) -> Px) {
        let r = r.intersect(&self.bounds());
        for y in r.y0..r.y1 {
            for x in r.x0..r.x1 {
                self.px[y as usize * self.w + x as usize] = f(x, y);
            }
        }
    }
}

// ------------------------------------------------------------ colour spaces

const LUT_SIZE: usize = 4096;

fn build_lut(f: impl Fn(f32) -> f32) -> Vec<f32> {
    (0..=LUT_SIZE)
        .map(|i| f(i as f32 / LUT_SIZE as f32))
        .collect()
}

pub(crate) fn srgb_to_linear(c: f32) -> f32 {
    if c <= 0.04045 {
        c / 12.92
    } else {
        ((c + 0.055) / 1.055).powf(2.4)
    }
}

pub(crate) fn linear_to_srgb(c: f32) -> f32 {
    if c <= 0.003_130_8 {
        c * 12.92
    } else {
        1.055 * c.powf(1.0 / 2.4) - 0.055
    }
}

fn to_linear_lut() -> &'static [f32] {
    static L: OnceLock<Vec<f32>> = OnceLock::new();
    L.get_or_init(|| build_lut(srgb_to_linear))
}

fn to_srgb_lut() -> &'static [f32] {
    static L: OnceLock<Vec<f32>> = OnceLock::new();
    L.get_or_init(|| build_lut(linear_to_srgb))
}

#[inline]
fn lookup(lut: &[f32], v: f32) -> f32 {
    let x = v.clamp(0.0, 1.0) * LUT_SIZE as f32;
    let i = (x as usize).min(LUT_SIZE - 1);
    let t = x - i as f32;
    lut[i] + (lut[i + 1] - lut[i]) * t
}

#[inline]
fn unpremultiply(p: Px) -> Px {
    let a = p[3];
    if a <= 0.0 {
        [0.0; 4]
    } else {
        [p[0] / a, p[1] / a, p[2] / a, a]
    }
}

#[inline]
fn premultiply(c: Px) -> Px {
    let a = c[3].clamp(0.0, 1.0);
    [
        c[0].clamp(0.0, 1.0) * a,
        c[1].clamp(0.0, 1.0) * a,
        c[2].clamp(0.0, 1.0) * a,
        a,
    ]
}

// ------------------------------------------------------------ simple primitives

/// `feFlood`: `color` (non-premultiplied, in the buffer's space) over `r`.
pub(crate) fn flood(out: &mut Buffer, r: IRect, color: Px) {
    let p = premultiply(color);
    out.fill_with(r, |_, _| p);
}

/// `feOffset` by whole pixels.
pub(crate) fn offset(src: &Buffer, dx: i32, dy: i32, r: IRect) -> Buffer {
    let mut out = src.blank();
    out.fill_with(r, |x, y| src.get(x - dx, y - dy));
    out
}

/// `feTile`: the `tile` part of `src` repeated over `r`.
pub(crate) fn tile(src: &Buffer, tile: IRect, r: IRect) -> Buffer {
    let mut out = src.blank();
    let (tw, th) = (tile.width(), tile.height());
    if tw <= 0 || th <= 0 {
        return out;
    }
    out.fill_with(r, |x, y| {
        let sx = tile.x0 + (x - tile.x0).rem_euclid(tw);
        let sy = tile.y0 + (y - tile.y0).rem_euclid(th);
        src.get(sx, sy)
    });
    out
}

/// Copies `src` inside `r`.
pub(crate) fn copy(src: &Buffer, r: IRect) -> Buffer {
    let mut out = src.clone();
    out.clip(r);
    out
}

/// `feColorMatrix` with a 4×5 row-major matrix (non-premultiplied).
pub(crate) fn color_matrix(src: &Buffer, m: &[f32; 20], r: IRect) -> Buffer {
    let mut out = src.blank();
    out.map_from(src, r, |p| {
        let c = unpremultiply(p);
        let row = |k: usize| {
            m[k * 5] * c[0]
                + m[k * 5 + 1] * c[1]
                + m[k * 5 + 2] * c[2]
                + m[k * 5 + 3] * c[3]
                + m[k * 5 + 4]
        };
        premultiply([row(0), row(1), row(2), row(3)])
    });
    out
}

/// `feColorMatrix type="luminanceToAlpha"`.
pub(crate) fn luminance_to_alpha(src: &Buffer, r: IRect) -> Buffer {
    let mut out = src.blank();
    out.fill_with(r, |x, y| {
        let c = unpremultiply(src.get(x, y));
        let a = (0.2125 * c[0] + 0.7154 * c[1] + 0.0721 * c[2]).clamp(0.0, 1.0);
        [0.0, 0.0, 0.0, a]
    });
    out
}

/// A transfer function of `feComponentTransfer` (Filter Effects 1 §9.7).
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Transfer {
    Identity,
    Table(Vec<f32>),
    Discrete(Vec<f32>),
    Linear(f32, f32),
    Gamma(f32, f32, f32),
}

impl Transfer {
    fn apply(&self, c: f32) -> f32 {
        match self {
            Transfer::Identity => c,
            Transfer::Table(t) if t.is_empty() => c,
            Transfer::Table(t) => {
                let n = t.len() - 1;
                if n == 0 {
                    return t[0];
                }
                let x = c.clamp(0.0, 1.0) * n as f32;
                let k = (x.floor() as usize).min(n - 1);
                t[k] + (x - k as f32) * (t[k + 1] - t[k])
            }
            Transfer::Discrete(t) if t.is_empty() => c,
            Transfer::Discrete(t) => {
                let n = t.len();
                let k = ((c.clamp(0.0, 1.0) * n as f32).floor() as usize).min(n - 1);
                t[k]
            }
            Transfer::Linear(slope, intercept) => slope * c + intercept,
            Transfer::Gamma(amp, exp, off) => amp * c.max(0.0).powf(*exp) + off,
        }
    }
}

/// `feComponentTransfer` (non-premultiplied).
pub(crate) fn component_transfer(src: &Buffer, f: &[Transfer; 4], r: IRect) -> Buffer {
    let mut out = src.blank();
    // Transparent pixels change too when the alpha function lifts them.
    out.fill_with(r, |x, y| {
        let c = unpremultiply(src.get(x, y));
        premultiply([
            f[0].apply(c[0]),
            f[1].apply(c[1]),
            f[2].apply(c[2]),
            f[3].apply(c[3]),
        ])
    });
    out
}

// ------------------------------------------------------------ compositing

/// `feComposite` operators.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum CompositeOp {
    Over,
    In,
    Out,
    Atop,
    Xor,
    Lighter,
    Arithmetic(f32, f32, f32, f32),
}

/// `feComposite`: `a` (`in`) composited with `b` (`in2`).
pub(crate) fn composite(a: &Buffer, b: &Buffer, op: CompositeOp, r: IRect) -> Buffer {
    let mut out = a.blank();
    out.fill_with(r, |x, y| {
        let s = a.get(x, y);
        let d = b.get(x, y);
        let (fa, fb) = match op {
            CompositeOp::Over => (1.0, 1.0 - s[3]),
            CompositeOp::In => (d[3], 0.0),
            CompositeOp::Out => (1.0 - d[3], 0.0),
            CompositeOp::Atop => (d[3], 1.0 - s[3]),
            CompositeOp::Xor => (1.0 - d[3], 1.0 - s[3]),
            CompositeOp::Lighter => {
                return std::array::from_fn(|c| (s[c] + d[c]).min(1.0));
            }
            CompositeOp::Arithmetic(k1, k2, k3, k4) => {
                let a = (k1 * s[3] * d[3] + k2 * s[3] + k3 * d[3] + k4).clamp(0.0, 1.0);
                let mut o = [0.0; 4];
                for c in 0..3 {
                    o[c] = (k1 * s[c] * d[c] + k2 * s[c] + k3 * d[c] + k4).clamp(0.0, a);
                }
                o[3] = a;
                return o;
            }
        };
        std::array::from_fn(|c| s[c] * fa + d[c] * fb)
    });
    out
}

/// `src` over `dst` in place, inside `r`.
pub(crate) fn merge_over(dst: &mut Buffer, src: &Buffer, r: IRect) {
    let r = r.intersect(&dst.bounds());
    for y in r.y0..r.y1 {
        for x in r.x0..r.x1 {
            let i = y as usize * dst.w + x as usize;
            let s = src.px[i];
            if s[3] <= 0.0 {
                continue;
            }
            let d = dst.px[i];
            dst.px[i] = std::array::from_fn(|c| s[c] + d[c] * (1.0 - s[3]));
        }
    }
}

/// `feBlend` modes (Compositing and Blending 1).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum BlendMode {
    Normal,
    Multiply,
    Screen,
    Overlay,
    Darken,
    Lighten,
    ColorDodge,
    ColorBurn,
    HardLight,
    SoftLight,
    Difference,
    Exclusion,
    Hue,
    Saturation,
    Color,
    Luminosity,
}

impl BlendMode {
    pub(crate) fn parse(s: &str) -> Option<BlendMode> {
        Some(match s.trim() {
            "normal" => BlendMode::Normal,
            "multiply" => BlendMode::Multiply,
            "screen" => BlendMode::Screen,
            "overlay" => BlendMode::Overlay,
            "darken" => BlendMode::Darken,
            "lighten" => BlendMode::Lighten,
            "color-dodge" => BlendMode::ColorDodge,
            "color-burn" => BlendMode::ColorBurn,
            "hard-light" => BlendMode::HardLight,
            "soft-light" => BlendMode::SoftLight,
            "difference" => BlendMode::Difference,
            "exclusion" => BlendMode::Exclusion,
            "hue" => BlendMode::Hue,
            "saturation" => BlendMode::Saturation,
            "color" => BlendMode::Color,
            "luminosity" => BlendMode::Luminosity,
            _ => return None,
        })
    }
}

fn blend_channel(mode: BlendMode, cb: f32, cs: f32) -> f32 {
    match mode {
        BlendMode::Multiply => cb * cs,
        BlendMode::Screen => cb + cs - cb * cs,
        BlendMode::Overlay => blend_channel(BlendMode::HardLight, cs, cb),
        BlendMode::Darken => cb.min(cs),
        BlendMode::Lighten => cb.max(cs),
        BlendMode::ColorDodge => {
            if cb == 0.0 {
                0.0
            } else if cs >= 1.0 {
                1.0
            } else {
                (cb / (1.0 - cs)).min(1.0)
            }
        }
        BlendMode::ColorBurn => {
            if cb >= 1.0 {
                1.0
            } else if cs <= 0.0 {
                0.0
            } else {
                1.0 - ((1.0 - cb) / cs).min(1.0)
            }
        }
        BlendMode::HardLight => {
            if cs <= 0.5 {
                cb * 2.0 * cs
            } else {
                let s = 2.0 * cs - 1.0;
                cb + s - cb * s
            }
        }
        BlendMode::SoftLight => {
            if cs <= 0.5 {
                cb - (1.0 - 2.0 * cs) * cb * (1.0 - cb)
            } else {
                let d = if cb <= 0.25 {
                    ((16.0 * cb - 12.0) * cb + 4.0) * cb
                } else {
                    cb.sqrt()
                };
                cb + (2.0 * cs - 1.0) * (d - cb)
            }
        }
        BlendMode::Difference => (cb - cs).abs(),
        BlendMode::Exclusion => cb + cs - 2.0 * cb * cs,
        _ => cs,
    }
}

fn lum(c: [f32; 3]) -> f32 {
    0.3 * c[0] + 0.59 * c[1] + 0.11 * c[2]
}

fn clip_color(c: [f32; 3]) -> [f32; 3] {
    let l = lum(c);
    let n = c[0].min(c[1]).min(c[2]);
    let x = c[0].max(c[1]).max(c[2]);
    let mut c = c;
    if n < 0.0 {
        let d = l - n;
        c = c.map(|v| if d > 0.0 { l + (v - l) * l / d } else { l });
    }
    if x > 1.0 {
        let d = x - l;
        c = c.map(|v| {
            if d > 0.0 {
                l + (v - l) * (1.0 - l) / d
            } else {
                l
            }
        });
    }
    c
}

fn set_lum(c: [f32; 3], l: f32) -> [f32; 3] {
    let d = l - lum(c);
    clip_color(c.map(|v| v + d))
}

fn sat(c: [f32; 3]) -> f32 {
    c[0].max(c[1]).max(c[2]) - c[0].min(c[1]).min(c[2])
}

fn set_sat(c: [f32; 3], s: f32) -> [f32; 3] {
    let max = c[0].max(c[1]).max(c[2]);
    let min = c[0].min(c[1]).min(c[2]);
    if max > min {
        c.map(|v| (v - min) * s / (max - min))
    } else {
        [0.0; 3]
    }
}

fn blend_nonseparable(mode: BlendMode, cb: [f32; 3], cs: [f32; 3]) -> [f32; 3] {
    match mode {
        BlendMode::Hue => set_lum(set_sat(cs, sat(cb)), lum(cb)),
        BlendMode::Saturation => set_lum(set_sat(cb, sat(cs)), lum(cb)),
        BlendMode::Color => set_lum(cs, lum(cb)),
        BlendMode::Luminosity => set_lum(cb, lum(cs)),
        _ => cs,
    }
}

/// `feBlend`: `a` (`in`, the source) blended onto `b` (`in2`, the backdrop).
pub(crate) fn blend(a: &Buffer, b: &Buffer, mode: BlendMode, r: IRect) -> Buffer {
    let mut out = a.blank();
    out.fill_with(r, |x, y| {
        let s = a.get(x, y);
        let d = b.get(x, y);
        let (sa, da) = (s[3], d[3]);
        let ra = sa + da - sa * da;
        if mode == BlendMode::Normal {
            return std::array::from_fn(|c| s[c] + d[c] * (1.0 - sa));
        }
        let us = unpremultiply(s);
        let ud = unpremultiply(d);
        let mixed: [f32; 3] = match mode {
            BlendMode::Hue | BlendMode::Saturation | BlendMode::Color | BlendMode::Luminosity => {
                blend_nonseparable(mode, [ud[0], ud[1], ud[2]], [us[0], us[1], us[2]])
            }
            _ => std::array::from_fn(|c| blend_channel(mode, ud[c], us[c])),
        };
        let mut o = [0.0; 4];
        for c in 0..3 {
            o[c] = ((1.0 - da) * s[c] + (1.0 - sa) * d[c] + sa * da * mixed[c]).clamp(0.0, ra);
        }
        o[3] = ra;
        o
    });
    out
}

// ------------------------------------------------------------ blur

/// One box blur pass along an axis: the box of `d` pixels starting `left`
/// pixels before each output pixel (`left` < `d`; transparent outside the
/// raster). Goes through the memory row by row along both axes.
fn box_pass(buf: &mut Buffer, horizontal: bool, d: usize, left: usize) {
    let (w, h) = (buf.w, buf.h);
    if w == 0 || h == 0 || d == 0 {
        return;
    }
    let inv = 1.0 / d as f64;
    let add = |sum: &mut [f64; 4], p: &Px| {
        for c in 0..4 {
            sum[c] += f64::from(p[c]);
        }
    };
    let slide = |sum: &mut [f64; 4], new: &Px, old: &Px| {
        for c in 0..4 {
            sum[c] += f64::from(new[c]) - f64::from(old[c]);
        }
    };
    let mean = |sum: &[f64; 4]| -> Px { std::array::from_fn(|c| (sum[c] * inv) as f32) };
    // Pixels of the box after the output pixel's.
    let right = d - 1 - left;
    if horizontal {
        // The row with the box's reach of transparent pixels around it.
        let mut line = vec![[0.0f32; 4]; left + 1 + w + right];
        for row in buf.px.chunks_exact_mut(w) {
            line[left + 1..left + 1 + w].copy_from_slice(row);
            let mut sum = [0.0f64; 4];
            for p in &line[..d] {
                add(&mut sum, p);
            }
            for ((o, new), old) in row.iter_mut().zip(&line[d..]).zip(&line) {
                slide(&mut sum, new, old);
                *o = mean(&sum);
            }
        }
        return;
    }
    // The input rows of the box above the output row, already overwritten:
    // row `y` is in slot `y % (left + 1)`.
    let mut above = vec![[0.0f32; 4]; (left + 1) * w];
    let zero = vec![[0.0f32; 4]; w];
    let mut sums = vec![[0.0f64; 4]; w];
    for row in buf.px.chunks_exact(w).take(right) {
        for (sum, p) in sums.iter_mut().zip(row) {
            add(sum, p);
        }
    }
    for y in 0..h {
        let slot = y % (left + 1) * w;
        let old = &mut above[slot..slot + w];
        let (head, below) = buf.px.split_at_mut((y + 1) * w);
        let out = &mut head[y * w..];
        if right == 0 {
            for ((o, sum), old) in out.iter_mut().zip(&mut sums).zip(old) {
                slide(sum, o, old);
                *old = *o;
                *o = mean(sum);
            }
            continue;
        }
        let new = below.get((right - 1) * w..right * w).unwrap_or(&zero);
        for (((o, sum), new), old) in out.iter_mut().zip(&mut sums).zip(new).zip(old) {
            slide(sum, new, old);
            *old = *o;
            *o = mean(sum);
        }
    }
}

/// A true Gaussian along an axis (small deviations).
fn gauss_pass(buf: &mut Buffer, horizontal: bool, sigma: f32) {
    let (w, h) = (buf.w, buf.h);
    if w == 0 || h == 0 {
        return;
    }
    let radius = (sigma * 3.0).ceil() as usize;
    let k: Vec<f32> = (0..=2 * radius)
        .map(|i| {
            let i = i as f32 - radius as f32;
            (-(i * i) / (2.0 * sigma * sigma)).exp()
        })
        .collect();
    let sum: f32 = k.iter().sum();
    let k: Vec<f32> = k.iter().map(|v| v / sum).collect();
    let add = |acc: &mut Px, p: &Px, k: f32| {
        for c in 0..4 {
            acc[c] += p[c] * k;
        }
    };
    if horizontal {
        let mut line = vec![[0.0f32; 4]; w + 2 * radius];
        for row in buf.px.chunks_exact_mut(w) {
            line[radius..radius + w].copy_from_slice(row);
            for (o, around) in row.iter_mut().zip(line.windows(k.len())) {
                let mut acc = [0.0f32; 4];
                for (p, k) in around.iter().zip(&k) {
                    add(&mut acc, p, *k);
                }
                *o = acc;
            }
        }
        return;
    }
    let src = buf.px.clone();
    for (y, out) in buf.px.chunks_exact_mut(w).enumerate() {
        out.fill([0.0; 4]);
        for (j, k) in k.iter().enumerate() {
            let Some(from) = (y + j).checked_sub(radius).filter(|&v| v < h) else {
                continue;
            };
            for (o, p) in out.iter_mut().zip(&src[from * w..(from + 1) * w]) {
                add(o, p, *k);
            }
        }
    }
}

fn blur_axis(buf: &mut Buffer, horizontal: bool, sigma: f32) {
    if sigma.is_nan() || sigma <= 0.0 || !sigma.is_finite() {
        return;
    }
    let len = if horizontal { buf.w } else { buf.h };
    if sigma < MIN_BOX_SIGMA {
        gauss_pass(buf, horizontal, sigma);
        return;
    }
    for (d, left) in box_sizes(sigma, len) {
        box_pass(buf, horizontal, d, left);
    }
}

/// The deviation from which three box blurs stand for a Gaussian.
pub(crate) const MIN_BOX_SIGMA: f32 = 2.0;

/// The three box blurs along an axis with `len` pixels (Filter Effects 1
/// §9.15): the size of each, and its pixels before the output pixel.
pub(crate) fn box_sizes(sigma: f32, len: usize) -> [(usize, usize); 3] {
    let d = ((sigma * 3.0 * (2.0 * std::f32::consts::PI).sqrt() / 4.0 + 0.5).floor() as usize)
        .clamp(1, 2 * len + 1);
    if d % 2 == 1 {
        [(d, d / 2); 3]
    } else {
        [(d, d / 2), (d, d / 2 - 1), (d + 1, d / 2)]
    }
}

/// `feGaussianBlur` with standard deviations in pixels.
pub(crate) fn gaussian_blur(mut out: Buffer, sx: f32, sy: f32, r: IRect) -> Buffer {
    blur_axis(&mut out, true, sx);
    blur_axis(&mut out, false, sy);
    out.clip(r);
    out
}

// ------------------------------------------------------------ morphology

/// Running min or max over windows of `2 r + 1` along an axis (van
/// Herk/Gil-Werman); outside the raster counts as transparent.
fn morph_axis(buf: &mut Buffer, horizontal: bool, radius: usize, dilate: bool) {
    if radius == 0 {
        return;
    }
    let (lines, len, line_stride, stride) = if horizontal {
        (buf.h, buf.w, buf.w, 1)
    } else {
        (buf.w, buf.h, 1, buf.w)
    };
    let k = 2 * radius + 1;
    let pick = |a: f32, b: f32| if dilate { a.max(b) } else { a.min(b) };
    // The padded line: `radius` transparent pixels on each side.
    let n = len + 2 * radius;
    let padded = n.div_ceil(k) * k;
    let mut line = vec![[0.0f32; 4]; padded];
    let mut g = vec![[0.0f32; 4]; padded];
    let mut h = vec![[0.0f32; 4]; padded];
    for l in 0..lines {
        let start = l * line_stride;
        line.fill([0.0; 4]);
        for i in 0..len {
            line[radius + i] = buf.px[start + i * stride];
        }
        for b in (0..padded).step_by(k) {
            g[b] = line[b];
            for i in b + 1..b + k {
                g[i] = std::array::from_fn(|c| pick(g[i - 1][c], line[i][c]));
            }
            h[b + k - 1] = line[b + k - 1];
            for i in (b..b + k - 1).rev() {
                h[i] = std::array::from_fn(|c| pick(h[i + 1][c], line[i][c]));
            }
        }
        for i in 0..len {
            // Window [i, i + k) of the padded line.
            let (a, b) = (h[i], g[i + k - 1]);
            buf.px[start + i * stride] = std::array::from_fn(|c| pick(a[c], b[c]));
        }
    }
}

/// `feMorphology` with radii in pixels.
pub(crate) fn morphology(src: &Buffer, rx: usize, ry: usize, dilate: bool, r: IRect) -> Buffer {
    let mut out = src.clone();
    morph_axis(&mut out, true, rx.min(src.w), dilate);
    morph_axis(&mut out, false, ry.min(src.h), dilate);
    out.clip(r);
    out
}

// ------------------------------------------------------------ convolution

/// `feConvolveMatrix` edge modes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum EdgeMode {
    Duplicate,
    Wrap,
    None,
}

/// `feConvolveMatrix` parameters.
pub(crate) struct Convolve<'a> {
    pub(crate) order_x: usize,
    pub(crate) order_y: usize,
    pub(crate) kernel: &'a [f32],
    pub(crate) divisor: f32,
    pub(crate) bias: f32,
    pub(crate) target_x: usize,
    pub(crate) target_y: usize,
    pub(crate) edge: EdgeMode,
    pub(crate) preserve_alpha: bool,
}

/// `feConvolveMatrix`; the input's edges are those of `edges` (the
/// input's subregion).
pub(crate) fn convolve(src: &Buffer, p: &Convolve<'_>, edges: IRect, r: IRect) -> Buffer {
    let mut out = src.blank();
    let edges = edges.intersect(&src.bounds());
    if edges.is_empty() {
        return out;
    }
    let sample = |x: i32, y: i32| -> Px {
        let (x, y) = match p.edge {
            EdgeMode::Duplicate => (
                x.clamp(edges.x0, edges.x1 - 1),
                y.clamp(edges.y0, edges.y1 - 1),
            ),
            EdgeMode::Wrap => (
                edges.x0 + (x - edges.x0).rem_euclid(edges.width()),
                edges.y0 + (y - edges.y0).rem_euclid(edges.height()),
            ),
            EdgeMode::None => {
                if !edges.contains(x, y) {
                    return [0.0; 4];
                }
                (x, y)
            }
        };
        let px = src.get(x, y);
        if p.preserve_alpha {
            unpremultiply(px)
        } else {
            px
        }
    };
    let (ox, oy) = (p.order_x, p.order_y);
    out.fill_with(r, |x, y| {
        let mut acc = [0.0f32; 4];
        for j in 0..oy {
            for i in 0..ox {
                let sx = x - p.target_x as i32 + i as i32;
                let sy = y - p.target_y as i32 + j as i32;
                // The kernel is rotated by 180°.
                let k = p.kernel[(oy - 1 - j) * ox + (ox - 1 - i)];
                if k == 0.0 {
                    continue;
                }
                let s = sample(sx, sy);
                for c in 0..4 {
                    acc[c] += s[c] * k;
                }
            }
        }
        if p.preserve_alpha {
            let a = src.get(x, y)[3];
            let mut o = [0.0; 4];
            for c in 0..3 {
                o[c] = (acc[c] / p.divisor + p.bias).clamp(0.0, 1.0) * a;
            }
            o[3] = a;
            o
        } else {
            let a = (acc[3] / p.divisor + p.bias).clamp(0.0, 1.0);
            let mut o = [0.0; 4];
            for c in 0..3 {
                o[c] = (acc[c] / p.divisor + p.bias * a).clamp(0.0, a);
            }
            o[3] = a;
            o
        }
    });
    out
}

// ------------------------------------------------------------ displacement

/// `feDisplacementMap`: `src` displaced by the channels `xc`/`yc` (0–3)
/// of `map`, scaled by (`sx`, `sy`) pixels.
pub(crate) fn displacement(
    src: &Buffer,
    map: &Buffer,
    sx: f32,
    sy: f32,
    xc: usize,
    yc: usize,
    r: IRect,
) -> Buffer {
    let mut out = src.blank();
    out.fill_with(r, |x, y| {
        let m = unpremultiply(map.get(x, y));
        let dx = sx * (m[xc] - 0.5);
        let dy = sy * (m[yc] - 0.5);
        let px = (x as f32 + 0.5 + dx).floor() as i32;
        let py = (y as f32 + 0.5 + dy).floor() as i32;
        src.get(px, py)
    });
    out
}

// ------------------------------------------------------------ lighting

/// A light source in raster coordinates.
#[derive(Clone, Copy, Debug)]
pub(crate) enum Light {
    Distant {
        azimuth: f32,
        elevation: f32,
    },
    Point {
        pos: [f32; 3],
    },
    Spot {
        pos: [f32; 3],
        at: [f32; 3],
        exponent: f32,
        cone: Option<f32>,
    },
}

/// Diffuse or specular lighting parameters.
pub(crate) struct Lighting {
    pub(crate) surface_scale: f32,
    /// `kd` (diffuse) or `ks` (specular).
    pub(crate) constant: f32,
    /// `specularExponent`; `None` for diffuse lighting.
    pub(crate) specular_exponent: Option<f32>,
    /// Non-premultiplied colour (0–1) in the working space.
    pub(crate) color: [f32; 3],
    pub(crate) light: Light,
    /// Raster pixels per user unit (for `z` and the surface height).
    pub(crate) z_scale: f32,
}

fn normalize(v: [f32; 3]) -> [f32; 3] {
    let l = (v[0] * v[0] + v[1] * v[1] + v[2] * v[2]).sqrt();
    if l > 0.0 { v.map(|c| c / l) } else { v }
}

fn dot(a: [f32; 3], b: [f32; 3]) -> f32 {
    a[0] * b[0] + a[1] * b[1] + a[2] * b[2]
}

/// The surface normal at (x, y) from the alpha of `src` inside `e`
/// (Sobel kernels, truncated at the edges; Filter Effects 1 §9.9).
fn normal(src: &Buffer, e: IRect, x: i32, y: i32, scale: f32) -> [f32; 3] {
    let a = |x: i32, y: i32| src.get(x, y)[3];
    let has_l = x > e.x0;
    let has_r = x < e.x1 - 1;
    let has_t = y > e.y0;
    let has_b = y < e.y1 - 1;
    // Rows (for d/dx) with weights 1, 2, 1, and columns for d/dy.
    let mut nx = 0.0;
    let (c0, c1, dx) = match (has_l, has_r) {
        (true, true) => (x - 1, x + 1, 2.0),
        (false, true) => (x, x + 1, 1.0),
        (true, false) => (x - 1, x, 1.0),
        (false, false) => (x, x, 0.0),
    };
    if dx > 0.0 {
        let mut sum = 0.0;
        let mut weights = 0.0;
        for (dy, w) in [(-1, 1.0), (0, 2.0), (1, 1.0)] {
            if (dy == -1 && !has_t) || (dy == 1 && !has_b) {
                continue;
            }
            sum += w * (a(c1, y + dy) - a(c0, y + dy));
            weights += w;
        }
        nx = -scale * 2.0 / (weights * dx) * sum;
    }
    let mut ny = 0.0;
    let (r0, r1, dy) = match (has_t, has_b) {
        (true, true) => (y - 1, y + 1, 2.0),
        (false, true) => (y, y + 1, 1.0),
        (true, false) => (y - 1, y, 1.0),
        (false, false) => (y, y, 0.0),
    };
    if dy > 0.0 {
        let mut sum = 0.0;
        let mut weights = 0.0;
        for (dx, w) in [(-1, 1.0), (0, 2.0), (1, 1.0)] {
            if (dx == -1 && !has_l) || (dx == 1 && !has_r) {
                continue;
            }
            sum += w * (a(x + dx, r1) - a(x + dx, r0));
            weights += w;
        }
        ny = -scale * 2.0 / (weights * dy) * sum;
    }
    normalize([nx, ny, 1.0])
}

/// `feDiffuseLighting` / `feSpecularLighting` over `r`, with the input's
/// edges at `e`.
pub(crate) fn lighting(src: &Buffer, p: &Lighting, e: IRect, r: IRect) -> Buffer {
    let mut out = src.blank();
    let e = e.intersect(&src.bounds());
    let spot_dir = match p.light {
        Light::Spot { pos, at, .. } => normalize([at[0] - pos[0], at[1] - pos[1], at[2] - pos[2]]),
        _ => [0.0; 3],
    };
    out.fill_with(r, |x, y| {
        let n = if e.contains(x, y) {
            normal(src, e, x, y, p.surface_scale)
        } else {
            [0.0, 0.0, 1.0]
        };
        let z = p.surface_scale * src.get(x, y)[3] * p.z_scale;
        let (l, color) = match p.light {
            Light::Distant { azimuth, elevation } => {
                let (az, el) = (azimuth.to_radians(), elevation.to_radians());
                (
                    [az.cos() * el.cos(), az.sin() * el.cos(), el.sin()],
                    p.color,
                )
            }
            Light::Point { pos } => (
                normalize([pos[0] - x as f32, pos[1] - y as f32, pos[2] - z]),
                p.color,
            ),
            Light::Spot {
                pos,
                exponent,
                cone,
                ..
            } => {
                let l = normalize([pos[0] - x as f32, pos[1] - y as f32, pos[2] - z]);
                let minus_l_dot_s = -dot(l, spot_dir);
                let inside = cone.is_none_or(|c| minus_l_dot_s >= c.to_radians().cos());
                let k = if minus_l_dot_s > 0.0 && inside {
                    minus_l_dot_s.powf(exponent)
                } else {
                    0.0
                };
                (l, p.color.map(|c| c * k))
            }
        };
        match p.specular_exponent {
            None => {
                let f = p.constant * dot(n, l);
                let c = color.map(|c| (f * c).clamp(0.0, 1.0));
                [c[0], c[1], c[2], 1.0]
            }
            Some(exp) => {
                let h = normalize([l[0], l[1], l[2] + 1.0]);
                let f = p.constant * dot(n, h).max(0.0).powf(exp);
                let c = color.map(|c| (f * c).clamp(0.0, 1.0));
                let a = c[0].max(c[1]).max(c[2]);
                [c[0], c[1], c[2], a]
            }
        }
    });
    out
}

// ------------------------------------------------------------ turbulence

const BSIZE: usize = 0x100;
const BM: i64 = 0xff;
const PERLIN_N: i64 = 0x1000;

/// The lattice and gradients of `feTurbulence` for one seed (the
/// reference implementation of Filter Effects 1 §9.25).
pub(crate) struct Turbulence {
    lattice: [usize; BSIZE + BSIZE + 2],
    gradient: Box<[[[f64; 2]; BSIZE + BSIZE + 2]; 4]>,
}

struct Stitch {
    width: i64,
    height: i64,
    wrap_x: i64,
    wrap_y: i64,
}

const RAND_M: i64 = 2_147_483_647;
const RAND_A: i64 = 16807;
const RAND_Q: i64 = 127_773;
const RAND_R: i64 = 2836;

fn random(seed: i64) -> i64 {
    let r = RAND_A * (seed % RAND_Q) - RAND_R * (seed / RAND_Q);
    if r <= 0 { r + RAND_M } else { r }
}

impl Turbulence {
    pub(crate) fn new(seed: i64) -> Turbulence {
        let mut seed = seed;
        if seed <= 0 {
            seed = -(seed % (RAND_M - 1)) + 1;
        }
        if seed > RAND_M - 1 {
            seed = RAND_M - 1;
        }
        let mut lattice = [0usize; BSIZE + BSIZE + 2];
        let mut gradient = Box::new([[[0.0f64; 2]; BSIZE + BSIZE + 2]; 4]);
        for g in gradient.iter_mut() {
            for (i, v) in g.iter_mut().take(BSIZE).enumerate() {
                lattice[i] = i;
                for c in v.iter_mut() {
                    seed = random(seed);
                    *c = ((seed % (2 * BSIZE as i64)) - BSIZE as i64) as f64 / BSIZE as f64;
                }
                let s = (v[0] * v[0] + v[1] * v[1]).sqrt();
                if s > 0.0 {
                    v[0] /= s;
                    v[1] /= s;
                }
            }
        }
        let mut i = BSIZE - 1;
        while i > 0 {
            let k = lattice[i];
            seed = random(seed);
            let j = (seed % BSIZE as i64) as usize;
            lattice[i] = lattice[j];
            lattice[j] = k;
            i -= 1;
        }
        for i in 0..BSIZE + 2 {
            lattice[BSIZE + i] = lattice[i];
            for g in gradient.iter_mut() {
                g[BSIZE + i] = g[i];
            }
        }
        Turbulence { lattice, gradient }
    }

    fn noise2(&self, channel: usize, vec: [f64; 2], stitch: Option<&Stitch>) -> f64 {
        let t = vec[0] + PERLIN_N as f64;
        let mut bx0 = (t as i64) & BM;
        let mut bx1 = (bx0 + 1) & BM;
        let rx0 = t - (t as i64) as f64;
        let rx1 = rx0 - 1.0;
        let t = vec[1] + PERLIN_N as f64;
        let mut by0 = (t as i64) & BM;
        let mut by1 = (by0 + 1) & BM;
        let ry0 = t - (t as i64) as f64;
        let ry1 = ry0 - 1.0;
        if let Some(s) = stitch {
            if bx0 >= s.wrap_x {
                bx0 -= s.width;
            }
            if bx1 >= s.wrap_x {
                bx1 -= s.width;
            }
            if by0 >= s.wrap_y {
                by0 -= s.height;
            }
            if by1 >= s.wrap_y {
                by1 -= s.height;
            }
        }
        let (bx0, bx1, by0, by1) = (
            (bx0 & BM) as usize,
            (bx1 & BM) as usize,
            (by0 & BM) as usize,
            (by1 & BM) as usize,
        );
        let i = self.lattice[bx0];
        let j = self.lattice[bx1];
        let b00 = self.lattice[i + by0];
        let b10 = self.lattice[j + by0];
        let b01 = self.lattice[i + by1];
        let b11 = self.lattice[j + by1];
        let s_curve = |t: f64| t * t * (3.0 - 2.0 * t);
        let lerp = |t: f64, a: f64, b: f64| a + t * (b - a);
        let sx = s_curve(rx0);
        let sy = s_curve(ry0);
        let g = &self.gradient[channel];
        let q = g[b00];
        let u = rx0 * q[0] + ry0 * q[1];
        let q = g[b10];
        let v = rx1 * q[0] + ry0 * q[1];
        let a = lerp(sx, u, v);
        let q = g[b01];
        let u = rx0 * q[0] + ry1 * q[1];
        let q = g[b11];
        let v = rx1 * q[0] + ry1 * q[1];
        let b = lerp(sx, u, v);
        lerp(sy, a, b)
    }

    /// The turbulence sum of one channel at `point` (user space).
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn turbulence(
        &self,
        channel: usize,
        point: [f64; 2],
        freq: [f64; 2],
        octaves: u32,
        fractal: bool,
        tile: Option<[f64; 4]>,
    ) -> f64 {
        let (mut fx, mut fy) = (freq[0], freq[1]);
        let mut stitch = None;
        if let Some([tx, ty, tw, th]) = tile {
            if fx != 0.0 {
                let lo = (tw * fx).floor() / tw;
                let hi = (tw * fx).ceil() / tw;
                fx = if lo > 0.0 && fx / lo < hi / fx {
                    lo
                } else {
                    hi
                };
            }
            if fy != 0.0 {
                let lo = (th * fy).floor() / th;
                let hi = (th * fy).ceil() / th;
                fy = if lo > 0.0 && fy / lo < hi / fy {
                    lo
                } else {
                    hi
                };
            }
            let width = (tw * fx + 0.5) as i64;
            let height = (th * fy + 0.5) as i64;
            stitch = Some(Stitch {
                width,
                height,
                wrap_x: (tx * fx + PERLIN_N as f64 + width as f64) as i64,
                wrap_y: (ty * fy + PERLIN_N as f64 + height as f64) as i64,
            });
        }
        let mut sum = 0.0;
        let mut vec = [point[0] * fx, point[1] * fy];
        let mut ratio = 1.0;
        for _ in 0..octaves {
            let n = self.noise2(channel, vec, stitch.as_ref());
            sum += if fractal { n / ratio } else { n.abs() / ratio };
            vec = [vec[0] * 2.0, vec[1] * 2.0];
            ratio *= 2.0;
            if let Some(s) = stitch.as_mut() {
                s.width *= 2;
                s.wrap_x = 2 * s.wrap_x - PERLIN_N;
                s.height *= 2;
                s.wrap_y = 2 * s.wrap_y - PERLIN_N;
            }
        }
        sum
    }
}

/// The value of a non-premultiplied turbulence colour channel.
pub(crate) fn turbulence_value(sum: f64, fractal: bool) -> f32 {
    let v = if fractal { (sum + 1.0) / 2.0 } else { sum };
    (v as f32).clamp(0.0, 1.0)
}

/// Writes a non-premultiplied colour into `out` at (x, y).
pub(crate) fn put_straight(out: &mut Buffer, x: i32, y: i32, c: Px) {
    if x < 0 || y < 0 || x as usize >= out.w || y as usize >= out.h {
        return;
    }
    out.px[y as usize * out.w + x as usize] = premultiply(c);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dot_buffer() -> Buffer {
        let mut b = Buffer::new(9, 9, false);
        b.px[4 * 9 + 4] = [1.0, 0.0, 0.0, 1.0];
        b
    }

    #[test]
    fn box_passes_match_the_definition() {
        let (w, h) = (13usize, 9usize);
        let mut src = Buffer::new(w, h, false);
        for (i, p) in src.px.iter_mut().enumerate() {
            *p = std::array::from_fn(|c| ((i * 37 + c * 11) % 101) as f32 / 100.0);
        }
        // Boxes larger than the raster too.
        for (d, left) in [(1, 0), (4, 2), (4, 1), (5, 2), (12, 6), (27, 13)] {
            for horizontal in [true, false] {
                let mut out = src.clone();
                box_pass(&mut out, horizontal, d, left);
                for y in 0..h as i32 {
                    for x in 0..w as i32 {
                        let mut want = [0.0f32; 4];
                        for i in 0..d as i32 {
                            let o = i - left as i32;
                            let (dx, dy) = if horizontal { (o, 0) } else { (0, o) };
                            let p = src.get(x + dx, y + dy);
                            for c in 0..4 {
                                want[c] += p[c] / d as f32;
                            }
                        }
                        let got = out.get(x, y);
                        for c in 0..4 {
                            assert!(
                                (got[c] - want[c]).abs() < 1e-5,
                                "box {d}/{left} {horizontal} at {x},{y}: {got:?} {want:?}"
                            );
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn blur_spreads_and_conserves() {
        let b = dot_buffer();
        let out = gaussian_blur(b.clone(), 1.0, 1.0, b.bounds());
        let total: f32 = out.px.iter().map(|p| p[3]).sum();
        assert!((total - 1.0).abs() < 0.02, "{total}");
        assert!(out.px[4 * 9 + 3][3] > 0.0);
        // Box approximation for larger deviations.
        let mut big = Buffer::new(64, 1, false);
        big.px[32] = [1.0; 4];
        let bounds = big.bounds();
        let out = gaussian_blur(big, 4.0, 0.0, bounds);
        let total: f32 = out.px.iter().map(|p| p[3]).sum();
        assert!((total - 1.0).abs() < 1e-3, "{total}");
        let peak = out.px.iter().map(|p| p[3]).fold(0.0, f32::max);
        assert!((out.px[32][3] - peak).abs() < 1e-6);
    }

    #[test]
    fn morphology_grows_and_shrinks() {
        let b = dot_buffer();
        let d = morphology(&b, 1, 2, true, b.bounds());
        assert_eq!(d.px[2 * 9 + 3][3], 1.0);
        assert_eq!(d.px[9 + 4][3], 0.0);
        let e = morphology(&d, 1, 2, false, d.bounds());
        assert_eq!(e.px[4 * 9 + 4][3], 1.0);
        assert_eq!(e.px[4 * 9 + 3][3], 0.0);
    }

    #[test]
    fn colour_space_round_trip() {
        let mut b = Buffer::new(1, 1, false);
        b.px[0] = [0.25, 0.5, 0.125, 0.5];
        let back = b.clone().into_space(true).into_space(false);
        for c in 0..4 {
            assert!((back.px[0][c] - b.px[0][c]).abs() < 1e-3);
        }
    }

    #[test]
    fn composite_and_blend() {
        let mut a = Buffer::new(1, 1, false);
        a.px[0] = [0.5, 0.0, 0.0, 0.5];
        let mut b = Buffer::new(1, 1, false);
        b.px[0] = [0.0, 0.0, 1.0, 1.0];
        let r = a.bounds();
        let o = composite(&a, &b, CompositeOp::Over, r);
        assert_eq!(o.px[0], [0.5, 0.0, 0.5, 1.0]);
        let i = composite(&a, &b, CompositeOp::In, r);
        assert_eq!(i.px[0], [0.5, 0.0, 0.0, 0.5]);
        let ar = composite(&a, &b, CompositeOp::Arithmetic(0.0, 1.0, 1.0, 0.0), r);
        assert_eq!(ar.px[0], [0.5, 0.0, 1.0, 1.0]);
        let m = blend(&a, &b, BlendMode::Multiply, r);
        assert!((m.px[0][2] - 0.5).abs() < 1e-6 && m.px[0][3] == 1.0);
    }

    #[test]
    fn turbulence_is_deterministic() {
        let t = Turbulence::new(0);
        let a = t.turbulence(0, [10.5, 3.25], [0.05, 0.05], 2, true, None);
        let b = Turbulence::new(0).turbulence(0, [10.5, 3.25], [0.05, 0.05], 2, true, None);
        assert_eq!(a, b);
        assert!(a.abs() < 2.0);
    }
}
