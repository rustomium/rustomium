//! YUV → RGBA conversion on the CPU (docs/design-media.md §5.3): the
//! compositor's CPU path (`--disable-gpu`, crash-guard fallback) and frame
//! grabs for canvases (`drawImage(video)`). The GPU path converts in a
//! shader with the same coefficients ([`coefficients`]).
//!
//! 10-bit frames are reduced to 8 bits (SDR); PQ/HLG content is not
//! tone-mapped yet, only clipped.

use super::video::{ColorInfo, ColorRange, Matrix, PixelFormat, VideoFrame};

/// The conversion of one frame: `rgb = M · (yuv − offset)`, with samples
/// normalized to 0–1. Row-major 3×3 `matrix`, `offset` per component.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Coefficients {
    /// Row-major YUV → RGB matrix, range scaling included.
    pub matrix: [[f32; 3]; 3],
    /// Subtracted from normalized (Y, U, V) first.
    pub offset: [f32; 3],
}

/// The matrix a frame uses: unspecified means BT.601 for standard
/// definition and BT.709 from 720 lines up (what browsers do).
pub fn effective_matrix(color: ColorInfo, height: u32) -> Matrix {
    match color.matrix {
        Matrix::Unspecified if height < 720 => Matrix::Bt601,
        Matrix::Unspecified => Matrix::Bt709,
        m => m,
    }
}

/// YUV → RGB coefficients for a frame's colour description and sample
/// bit depth (samples normalized by `2^bits − 1`).
pub fn coefficients(color: ColorInfo, height: u32, bits: u8) -> Coefficients {
    let (kr, kb) = match effective_matrix(color, height) {
        Matrix::Bt601 => (0.299, 0.114),
        Matrix::Bt2020Ncl => (0.2627, 0.0593),
        _ => (0.2126, 0.0722),
    };
    let kg = 1.0 - kr - kb;
    // Range: limited is 16–235 (luma) and 16–240 (chroma) at 8 bits,
    // scaled by 2^(bits−8) for deeper samples.
    let max = f32::from((1u16 << bits.clamp(8, 12)) - 1);
    let unit = (max + 1.0) / 256.0;
    let (ys, cs, yo) = match color.range {
        ColorRange::Limited => (
            max / (219.0 * unit),
            max / (224.0 * unit),
            16.0 * unit / max,
        ),
        ColorRange::Full => (1.0, 1.0, 0.0),
    };
    let co = 128.0 * unit / max;
    let rv = 2.0 * (1.0 - kr);
    let bu = 2.0 * (1.0 - kb);
    let gu = -bu * kb / kg;
    let gv = -rv * kr / kg;
    Coefficients {
        matrix: [
            [ys, 0.0, rv * cs],
            [ys, gu * cs, gv * cs],
            [ys, bu * cs, 0.0],
        ],
        offset: [yo, co, co],
    }
}

/// Reads sample `x` of a row as 0–1.
#[inline]
fn sample(row: &[u8], x: usize, wide: bool, high_bits: bool) -> f32 {
    if wide {
        let i = x * 2;
        let v = u16::from_le_bytes([row[i], row[i + 1]]);
        // P010 keeps 10 bits in the high bits; I420P10 in the low bits.
        let v = if high_bits { v >> 6 } else { v & 0x3ff };
        f32::from(v) / 1023.0
    } else {
        f32::from(row[x]) / 255.0
    }
}

/// Converts `frame` to non-premultiplied RGBA8, shrunk by an integer
/// factor until it fits in `max_bytes` (point sampling). Returns
/// `(width, height, rgba)`; `None` if even a 1×1 picture would not fit.
pub fn frame_to_rgba(frame: &VideoFrame, max_bytes: usize) -> Option<(u32, u32, Vec<u8>)> {
    let info = &frame.info;
    let (w, h) = (info.width as usize, info.height as usize);
    let mut step = 1usize;
    while (w / step).max(1) * (h / step).max(1) * 4 > max_bytes {
        step += 1;
        if step > w.max(h) {
            return None;
        }
    }
    let (ow, oh) = ((w / step).max(1), (h / step).max(1));
    let c = coefficients(info.color, info.height, info.format.bit_depth());
    let wide = info.format.bit_depth() > 8;
    let high_bits = info.format == PixelFormat::P010;
    let interleaved = info.format.planes() == 2;
    let stride = |p: usize| info.planes[p].stride as usize;
    let y_plane = frame.plane(0)?;
    let u_plane = frame.plane(1)?;
    let v_plane = if interleaved {
        u_plane
    } else {
        frame.plane(2)?
    };
    let mut out = vec![0u8; ow * oh * 4];
    for (oy, out_row) in out.chunks_exact_mut(ow * 4).enumerate() {
        let y = (oy * step).min(h - 1);
        let cy = y / 2;
        let yr = y_plane.get(y * stride(0)..)?;
        let ur = u_plane.get(cy * stride(1)..)?;
        let vr = v_plane.get(cy * stride(if interleaved { 1 } else { 2 })..)?;
        for (ox, px) in out_row.as_chunks_mut::<4>().0.iter_mut().enumerate() {
            let x = (ox * step).min(w - 1);
            let cx = x / 2;
            let yy = sample(yr, x, wide, high_bits) - c.offset[0];
            let (u, v) = if interleaved {
                (
                    sample(ur, cx * 2, wide, high_bits),
                    sample(vr, cx * 2 + 1, wide, high_bits),
                )
            } else {
                (
                    sample(ur, cx, wide, high_bits),
                    sample(vr, cx, wide, high_bits),
                )
            };
            let (u, v) = (u - c.offset[1], v - c.offset[2]);
            for (k, m) in c.matrix.iter().enumerate() {
                let value = m[0] * yy + m[1] * u + m[2] * v;
                px[k] = (value.clamp(0.0, 1.0) * 255.0 + 0.5) as u8;
            }
            px[3] = 255;
        }
    }
    Some((ow as u32, oh as u32, out))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ring::video::{FrameInfo, Transfer};

    fn solid(format: PixelFormat, y: u16, u: u16, v: u16, color: ColorInfo) -> VideoFrame {
        let info = FrameInfo::packed(1, 0, 0, (4, 2), format, color).unwrap();
        let mut data = vec![0u8; info.data_len as usize];
        let wide = format.bit_depth() > 8;
        let put = |data: &mut Vec<u8>, at: usize, v: u16| {
            if wide {
                let v = if format == PixelFormat::P010 {
                    v << 6
                } else {
                    v
                };
                data[at..at + 2].copy_from_slice(&v.to_le_bytes());
            } else {
                data[at] = v as u8;
            }
        };
        let bytes = if wide { 2 } else { 1 };
        for p in 0..format.planes() {
            let (row, rows) = format.plane_size(p, 4, 2);
            let base = info.planes[p].offset as usize;
            for i in 0..(row * rows) as usize / bytes {
                let value = match (p, format.planes()) {
                    (0, _) => y,
                    (1, 2) if i % 2 == 0 => u,
                    (1, 2) => v,
                    (1, _) => u,
                    _ => v,
                };
                put(&mut data, base + i * bytes, value);
            }
        }
        VideoFrame { info, data }
    }

    #[test]
    fn limited_range_black_white_and_red() {
        let c = ColorInfo {
            matrix: Matrix::Bt709,
            ..ColorInfo::default()
        };
        let px = |f: &VideoFrame| frame_to_rgba(f, usize::MAX).unwrap().2[..4].to_vec();
        assert_eq!(
            px(&solid(PixelFormat::I420, 16, 128, 128, c)),
            [0, 0, 0, 255]
        );
        assert_eq!(
            px(&solid(PixelFormat::Nv12, 235, 128, 128, c)),
            [255, 255, 255, 255]
        );
        // BT.709 red: Y 63, Cb 102, Cr 240.
        let red = px(&solid(PixelFormat::I420, 63, 102, 240, c));
        assert!(red[0] > 250 && red[1] < 5 && red[2] < 5, "{red:?}");
        // 10-bit, both layouts: white is 940.
        for f in [PixelFormat::I420P10, PixelFormat::P010] {
            assert_eq!(px(&solid(f, 940, 512, 512, c)), [255, 255, 255, 255]);
        }
    }

    #[test]
    fn full_range_and_downscaling() {
        let c = ColorInfo {
            range: ColorRange::Full,
            transfer: Transfer::Srgb,
            ..ColorInfo::default()
        };
        let f = solid(PixelFormat::I420, 128, 128, 128, c);
        let (w, h, rgba) = frame_to_rgba(&f, usize::MAX).unwrap();
        assert_eq!((w, h), (4, 2));
        assert_eq!(&rgba[..4], &[128, 128, 128, 255]);
        let (w, h, rgba) = frame_to_rgba(&f, 8).unwrap();
        assert_eq!((w, h, rgba.len()), (2, 1, 8));
        assert!(frame_to_rgba(&f, 3).is_none());
    }
}
