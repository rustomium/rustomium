//! `blur()` of whole images of bytes, for the case that is large and
//! repeated: what is behind a `backdrop-filter`, every time it moves.
//!
//! The same three box blurs as [`super::ops::gaussian_blur`], on integers
//! (exact sums, 16 bits per component) and a few lines at a time, so that
//! all passes work within the processor's caches.

/// A component of 1.
const ONE: i32 = 255 * 257;
/// Rows, then columns, blurred together.
const LINES: usize = 8;
/// The premultiplied components (0–[`ONE`]) of a pixel of each of the
/// [`LINES`]: flat, which the compiler turns into whole vectors.
type Px = [i32; LINES * 4];
/// Largest box: its sums fit in an `i32`.
const MAX_BOX: usize = 16_384;
/// Added to a small number, it leaves the nearest integer in the low bits
/// (the conversion of the language, which saturates, is much slower).
const ROUND: f32 = 12_582_912.0;

/// The boxes of a blur along an axis with `len` pixels: size, and pixels
/// before the output pixel. `None`: `sigma` is for a true Gaussian, or too
/// large. Empty: no blur.
fn boxes(sigma: f32, len: usize) -> Option<Vec<(usize, usize)>> {
    if sigma.is_nan() || sigma <= 0.0 || !sigma.is_finite() {
        return Some(Vec::new());
    }
    if sigma < super::ops::MIN_BOX_SIGMA {
        return None;
    }
    let boxes = super::ops::box_sizes(sigma, len);
    boxes.iter().all(|b| b.0 <= MAX_BOX).then(|| boxes.to_vec())
}

/// Blurs `data` (straight RGBA8, `w` pixels per row, transparent around)
/// with the standard deviations `sx`, `sy` in pixels, on up to `threads`
/// threads. `false`: not done, such a blur is for
/// [`super::ops::gaussian_blur`].
pub(super) fn blur_bytes(data: &mut [u8], w: usize, sx: f32, sy: f32, threads: usize) -> bool {
    let pixels = data.as_chunks_mut::<4>().0;
    if w == 0 || pixels.is_empty() || !pixels.len().is_multiple_of(w) {
        return false;
    }
    let h = pixels.len() / w;
    let (Some(across), Some(down)) = (boxes(sx, w), boxes(sy, h)) else {
        return false;
    };
    let band = h.div_ceil(threads.max(1)).next_multiple_of(LINES);
    let mut half = vec![[0u16; 4]; w * h];
    let parts = pixels.chunks(band * w).zip(half.chunks_mut(band * w));
    super::run_all(parts.map(|(from, to)| {
        let across = &across;
        move || blur_across(from, to, w, across)
    }));
    let parts = pixels.chunks_mut(band * w).enumerate();
    super::run_all(parts.map(|(i, to)| {
        let (half, down) = (&half, &down);
        move || blur_down(half, to, i * band, w, down)
    }));
    true
}

/// Blurs the rows `from` along x into `to`.
fn blur_across(from: &[[u8; 4]], to: &mut [[u16; 4]], w: usize, boxes: &[(usize, usize)]) {
    let mut lines = Lines::new(w, boxes);
    for (rows, out) in from.chunks(LINES * w).zip(to.chunks_mut(LINES * w)) {
        for (i, row) in rows.chunks_exact(w).enumerate() {
            for (to, p) in lines.input().iter_mut().zip(row) {
                to.as_chunks_mut().0[i] = premultiply(*p);
            }
        }
        let done = lines.blur(boxes);
        for (i, row) in out.chunks_exact_mut(w).enumerate() {
            for (to, p) in row.iter_mut().zip(done) {
                *to = p.as_chunks::<4>().0[i].map(|v| v as u16);
            }
        }
    }
}

/// Blurs the rows of `from` along y that belong in `to`, which starts at
/// row `y` of them.
fn blur_down(from: &[[u16; 4]], to: &mut [[u8; 4]], y: usize, w: usize, boxes: &[(usize, usize)]) {
    // The rows that show in the result, too.
    let before = boxes.iter().map(|b| b.1).sum::<usize>().min(y);
    let after = boxes.iter().map(|b| b.0 - 1 - b.1).sum::<usize>();
    let end = (y + to.len() / w + after).min(from.len() / w);
    let from = &from[(y - before) * w..end * w];
    let mut lines = Lines::new(from.len() / w, boxes);
    for x in (0..w).step_by(LINES) {
        let n = LINES.min(w - x);
        for (to, row) in lines.input().iter_mut().zip(from.chunks_exact(w)) {
            for (to, p) in to.as_chunks_mut::<4>().0.iter_mut().zip(&row[x..x + n]) {
                *to = p.map(i32::from);
            }
        }
        let done = &lines.blur(boxes)[before..];
        for (row, from) in to.chunks_exact_mut(w).zip(done) {
            for (to, p) in row[x..x + n].iter_mut().zip(from.as_chunks::<4>().0) {
                *to = straight(*p);
            }
        }
    }
}

#[inline]
fn premultiply(p: [u8; 4]) -> [i32; 4] {
    let [r, g, b, a] = p.map(i32::from);
    if a == 255 {
        return [r * 257, g * 257, b * 257, ONE];
    }
    let ch = |v: i32| (v * a * 257 + 127) / 255;
    [ch(r), ch(g), ch(b), a * 257]
}

#[inline]
fn straight(p: [i32; 4]) -> [u8; 4] {
    // (Dividing by 257, rounded.)
    let byte = |v: i32| ((v * 255 + 32_768) >> 16) as u8;
    let a = p[3];
    if a >= ONE {
        return p.map(byte);
    }
    if a <= 0 {
        return [0; 4];
    }
    let scale = 255.0 / a as f32;
    let ch = |v: i32| (v as f32 * scale + 0.5) as u8;
    [ch(p[0]), ch(p[1]), ch(p[2]), byte(a)]
}

/// The lines blurred together, and room for the result of a pass.
struct Lines {
    /// Transparent pixels kept on both sides of the lines.
    pad: usize,
    len: usize,
    from: Vec<Px>,
    to: Vec<Px>,
}

impl Lines {
    fn new(len: usize, boxes: &[(usize, usize)]) -> Lines {
        let pad = boxes.iter().map(|b| b.0).max().unwrap_or(0);
        let room = vec![[0; LINES * 4]; len + 2 * pad];
        Lines {
            pad,
            len,
            from: room.clone(),
            to: room,
        }
    }

    /// Where the pixels to blur go (all of them, each time).
    fn input(&mut self) -> &mut [Px] {
        &mut self.from[self.pad..self.pad + self.len]
    }

    fn blur(&mut self, boxes: &[(usize, usize)]) -> &[Px] {
        for &(d, left) in boxes {
            self.pass(d, left);
            std::mem::swap(&mut self.from, &mut self.to);
        }
        &self.from[self.pad..self.pad + self.len]
    }

    /// The mean of the `d` pixels starting `left` before each.
    fn pass(&mut self, d: usize, left: usize) {
        let (pad, len) = (self.pad, self.len);
        let inv = 1.0 / d as f32;
        // The first pixel's box without its last pixel.
        let first = pad - left;
        let mut sums = [0i32; LINES * 4];
        for px in &self.from[first..first + d - 1] {
            for (sum, v) in sums.iter_mut().zip(px) {
                *sum += v;
            }
        }
        let new = &self.from[first + d - 1..][..len];
        let old = &self.from[first..][..len];
        let out = &mut self.to[pad..pad + len];
        // (One simple loop for each step: a vector operation each.)
        for ((out, new), old) in out.iter_mut().zip(new).zip(old) {
            for (sum, v) in sums.iter_mut().zip(new) {
                *sum += v;
            }
            for (o, &sum) in out.iter_mut().zip(&sums) {
                let mean = sum as f32 * inv + ROUND;
                *o = mean.to_bits() as i32 - ROUND.to_bits() as i32;
            }
            for (sum, v) in sums.iter_mut().zip(old) {
                *sum -= v;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::filter::{ops, premultiplied, to_image};

    fn noise(w: usize, h: usize, opaque: bool) -> Vec<u8> {
        let mut s = 1u32;
        (0..w * h * 4)
            .map(|i| {
                s = s.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                // Blocks, as a page has, and noise.
                let v = if (i / 4 % w / 9 + i / 4 / w / 7).is_multiple_of(2) {
                    255
                } else {
                    (s >> 24) as u8
                };
                if i % 4 == 3 && opaque { 255 } else { v }
            })
            .collect()
    }

    /// The same as the blur of the filter primitives, to one level (colours
    /// where there is some opacity: they are less precise below).
    #[test]
    fn matches_the_general_blur() {
        for (w, h) in [(1, 1), (5, 40), (40, 5), (67, 53)] {
            for (sx, sy) in [
                (2.0, 2.0),
                (3.0, 3.0),
                (10.0, 4.5),
                (35.0, 35.0),
                (0.0, 3.0),
                (6.0, 0.0),
            ] {
                for opaque in [true, false] {
                    let data = noise(w, h, opaque);
                    let mut got = data.clone();
                    assert!(blur_bytes(&mut got, w, sx, sy, 1));
                    let mut shared = data.clone();
                    assert!(blur_bytes(&mut shared, w, sx, sy, 4));
                    assert!(shared == got, "{w}x{h} {sx},{sy} on threads");
                    let src = ops::Buffer {
                        w,
                        h,
                        px: premultiplied(&data),
                        linear: false,
                    };
                    let all = src.bounds();
                    let want = to_image(ops::gaussian_blur(src, sx, sy, all)).data;
                    for (g, e) in got.as_chunks::<4>().0.iter().zip(want.as_chunks::<4>().0) {
                        let off = |c: usize| g[c].abs_diff(e[c]);
                        assert!(off(3) <= 1, "{w}x{h} {sx},{sy}: {g:?} {e:?}");
                        assert!(
                            e[3] < 32 || (0..3).all(|c| off(c) <= 1),
                            "{w}x{h} {sx},{sy}: {g:?} {e:?}"
                        );
                    }
                }
            }
        }
    }

    /// A part blurred alone has the pixels of the whole (a changed part of
    /// a backdrop is drawn over the rest), and a plain colour stays.
    #[test]
    fn parts_match_and_plain_colours_stay() {
        let (w, h) = (90, 70);
        let data = noise(w, h, true);
        let mut whole = data.clone();
        assert!(blur_bytes(&mut whole, w, 3.0, 3.0, 1));
        let (x, y, pw, ph) = (21, 13, 50, 40);
        let cut = |from: &[u8]| -> Vec<u8> {
            (y..y + ph)
                .flat_map(|r| from[(r * w + x) * 4..(r * w + x + pw) * 4].to_vec())
                .collect()
        };
        let mut part = cut(&data);
        assert!(blur_bytes(&mut part, pw, 3.0, 3.0, 1));
        let whole = cut(&whole);
        let reach = 9;
        for r in reach..ph - reach {
            let row = (r * pw + reach) * 4..(r * pw + pw - reach) * 4;
            assert_eq!(part[row.clone()], whole[row]);
        }
        let mut plain = [200, 3, 77, 255].repeat(60 * 60);
        assert!(blur_bytes(&mut plain, 60, 2.0, 2.0, 1));
        let inside = (30 * 60 + 30) * 4;
        assert_eq!(plain[inside..inside + 4], [200, 3, 77, 255]);
    }

    #[test]
    fn small_deviations_are_left_to_the_gaussian() {
        assert!(!blur_bytes(&mut [255; 64], 4, 1.0, 1.0, 1));
    }
}
