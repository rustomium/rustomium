//! Pixel-difference metrics between two screenshots: the share of pixels
//! differing beyond a per-channel tolerance (via `RgbaImage::compare`) and
//! the mean SSIM of the luma channel (8×8 windows, stride 4; Wang et al.
//! 2004 constants), plus a diff visualization.

use rustomium_gfx::RgbaImage;

/// Per-channel difference at or below which pixels count as equal.
pub(crate) const TOLERANCE: u8 = 16;

/// Comparison of two screenshots.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct Fidelity {
    /// Percentage (0–100) of pixels differing by more than the tolerance.
    pub(crate) differing_pct: f64,
    /// Mean structural similarity of the luma channel (1 = identical).
    pub(crate) ssim: f64,
    /// Largest per-channel difference.
    pub(crate) max_channel_diff: u8,
    /// Whether the inputs had different sizes (compared on the common area).
    pub(crate) size_mismatch: bool,
}

/// Composites onto white and crops to `w`×`h` (padding with white).
pub(crate) fn normalize(img: &RgbaImage, w: u32, h: u32) -> RgbaImage {
    let mut out = RgbaImage::new(w, h);
    for y in 0..h {
        for x in 0..w {
            let i = (y as usize * w as usize + x as usize) * 4;
            let px = if x < img.width && y < img.height {
                img.pixel(x, y)
            } else {
                [255, 255, 255, 255]
            };
            let a = u32::from(px[3]);
            for (dst, &src) in out.data[i..i + 3].iter_mut().zip(&px[..3]) {
                *dst = ((u32::from(src) * a + 255 * (255 - a) + 127) / 255) as u8;
            }
            out.data[i + 3] = 255;
        }
    }
    out
}

/// Compares `a` and `b` over their common area.
pub(crate) fn compare(a: &RgbaImage, b: &RgbaImage, tolerance: u8) -> Fidelity {
    let w = a.width.min(b.width);
    let h = a.height.min(b.height);
    let (na, nb) = (normalize(a, w, h), normalize(b, w, h));
    let diff = na
        .compare(&nb, tolerance)
        .expect("normalized to the same size");
    Fidelity {
        differing_pct: diff.differing_fraction() * 100.0,
        ssim: ssim_luma(&na, &nb),
        max_channel_diff: diff.max_channel_diff,
        size_mismatch: a.width != b.width || a.height != b.height,
    }
}

fn luma(img: &RgbaImage) -> Vec<f64> {
    img.data
        .as_chunks::<4>()
        .0
        .iter()
        .map(|p| 0.299 * f64::from(p[0]) + 0.587 * f64::from(p[1]) + 0.114 * f64::from(p[2]))
        .collect()
}

/// Mean SSIM of the luma channel of two equally sized opaque images.
pub(crate) fn ssim_luma(a: &RgbaImage, b: &RgbaImage) -> f64 {
    assert_eq!((a.width, a.height), (b.width, b.height));
    const WIN: usize = 8;
    const STRIDE: usize = 4;
    const C1: f64 = (0.01 * 255.0) * (0.01 * 255.0);
    const C2: f64 = (0.03 * 255.0) * (0.03 * 255.0);
    let (w, h) = (a.width as usize, a.height as usize);
    if w < WIN || h < WIN {
        return if a.data == b.data { 1.0 } else { 0.0 };
    }
    let (la, lb) = (luma(a), luma(b));
    let n = (WIN * WIN) as f64;
    let mut total = 0.0;
    let mut count = 0usize;
    let mut y = 0;
    while y + WIN <= h {
        let mut x = 0;
        while x + WIN <= w {
            let (mut sa, mut sb, mut saa, mut sbb, mut sab) = (0.0, 0.0, 0.0, 0.0, 0.0);
            for yy in y..y + WIN {
                for xx in x..x + WIN {
                    let (p, q) = (la[yy * w + xx], lb[yy * w + xx]);
                    sa += p;
                    sb += q;
                    saa += p * p;
                    sbb += q * q;
                    sab += p * q;
                }
            }
            let (ma, mb) = (sa / n, sb / n);
            let va = saa / n - ma * ma;
            let vb = sbb / n - mb * mb;
            let cov = sab / n - ma * mb;
            total += ((2.0 * ma * mb + C1) * (2.0 * cov + C2))
                / ((ma * ma + mb * mb + C1) * (va + vb + C2));
            count += 1;
            x += STRIDE;
        }
        y += STRIDE;
    }
    total / count as f64
}

/// A diff image: equal pixels as a faded grey copy of `a`, differing pixels
/// in red (common area only).
pub(crate) fn diff_image(a: &RgbaImage, b: &RgbaImage, tolerance: u8) -> RgbaImage {
    let w = a.width.min(b.width);
    let h = a.height.min(b.height);
    let (na, nb) = (normalize(a, w, h), normalize(b, w, h));
    let mut out = RgbaImage::new(w, h);
    for (i, (p, q)) in na
        .data
        .as_chunks::<4>()
        .0
        .iter()
        .zip(nb.data.as_chunks::<4>().0)
        .enumerate()
    {
        let d = (0..3).map(|c| p[c].abs_diff(q[c])).max().unwrap_or(0);
        let px = if d > tolerance {
            [230, 0, 40, 255]
        } else {
            let l =
                (0.299 * f64::from(p[0]) + 0.587 * f64::from(p[1]) + 0.114 * f64::from(p[2])) as u8;
            let faded = 255 - (255 - l) / 4;
            [faded, faded, faded, 255]
        };
        out.data[i * 4..i * 4 + 4].copy_from_slice(&px);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn solid(w: u32, h: u32, px: [u8; 4]) -> RgbaImage {
        RgbaImage {
            width: w,
            height: h,
            data: px
                .iter()
                .copied()
                .cycle()
                .take((w * h * 4) as usize)
                .collect(),
        }
    }

    fn checker(w: u32, h: u32) -> RgbaImage {
        let mut img = solid(w, h, [255, 255, 255, 255]);
        for y in 0..h {
            for x in 0..w {
                if (x / 4 + y / 4) % 2 == 0 {
                    let i = ((y * w + x) * 4) as usize;
                    img.data[i..i + 3].copy_from_slice(&[0, 0, 0]);
                }
            }
        }
        img
    }

    #[test]
    fn identical_images() {
        let a = checker(32, 24);
        let f = compare(&a, &a, TOLERANCE);
        assert_eq!(f.differing_pct, 0.0);
        assert!((f.ssim - 1.0).abs() < 1e-9);
        assert!(!f.size_mismatch);
    }

    #[test]
    fn partially_different() {
        let a = solid(10, 10, [255, 255, 255, 255]);
        let mut b = a.clone();
        // 10 of 100 pixels black; one pixel within tolerance.
        for x in 0..10 {
            b.data[x * 4..x * 4 + 3].copy_from_slice(&[0, 0, 0]);
        }
        b.data[50 * 4] = 250;
        let f = compare(&a, &b, TOLERANCE);
        assert!((f.differing_pct - 10.0).abs() < 1e-9);
        assert_eq!(f.max_channel_diff, 255);
        let d = diff_image(&a, &b, TOLERANCE);
        assert_eq!(d.pixel(0, 0), [230, 0, 40, 255]);
        assert_eq!(d.pixel(0, 5), [255, 255, 255, 255]);
    }

    #[test]
    fn ssim_penalizes_structure() {
        let a = checker(32, 32);
        let mut inv = a.clone();
        for p in inv.data.as_chunks_mut::<4>().0 {
            for v in &mut p[..3] {
                *v = 255 - *v;
            }
        }
        assert!(ssim_luma(&a, &inv) < 0.0);
        let flat = solid(32, 32, [128, 128, 128, 255]);
        assert!(ssim_luma(&a, &flat) < 0.1);
    }

    #[test]
    fn transparent_is_white_and_sizes_are_cropped() {
        let a = solid(4, 4, [0, 0, 0, 0]);
        let b = solid(6, 5, [255, 255, 255, 255]);
        let f = compare(&a, &b, 0);
        assert_eq!(f.differing_pct, 0.0);
        assert!(f.size_mismatch);
    }
}
