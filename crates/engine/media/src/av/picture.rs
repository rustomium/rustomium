//! Decoded pictures to frame-ring layouts (docs/design-media.md §5.3): the
//! compositor takes 4:2:0 only, 8-bit ([`PixelFormat::I420`]) or 10-bit
//! ([`PixelFormat::I420P10`]).
//!
//! - 8-bit 4:2:0 is copied as is; 10-bit too (the decoders already store
//!   it in the low bits of little-endian `u16`s); 12-bit is shifted to 10.
//! - 4:2:2 and 4:4:4 chroma is averaged down to 4:2:0 (a box filter: what
//!   a GPU's bilinear sampling would do at that scale anyway).
//! - Monochrome gets mid-grey chroma.

use rustomium_media_native::video::{Chroma, Picture};

use crate::demux::cicp_color;
use crate::ring::video::{ColorInfo, ColorRange, Matrix, PixelFormat, Primaries, Transfer};

/// The ring format for a picture of `bit_depth`.
pub(crate) fn ring_format(bit_depth: u8) -> PixelFormat {
    if bit_depth > 8 {
        PixelFormat::I420P10
    } else {
        PixelFormat::I420
    }
}

/// The picture's planes as a tightly packed frame of [`ring_format`]
/// (planes back to back, as `FrameInfo::packed` describes them).
pub(crate) fn to_ring_layout(p: &Picture) -> Vec<u8> {
    let format = ring_format(p.bit_depth);
    let (w, h) = (p.width as usize, p.height as usize);
    let (cw, ch) = (w.div_ceil(2), h.div_ceil(2));
    let wide = format.bit_depth() > 8;
    let bytes = if wide { 2 } else { 1 };
    let mut out = Vec::with_capacity((w * h + 2 * cw * ch) * bytes);
    // Samples are reduced to the ring's depth (12 → 10 bits).
    let shift = u32::from(p.bit_depth.saturating_sub(10));
    let fast = p.bit_depth <= 10;
    if fast {
        out.extend_from_slice(p.plane(0));
    } else {
        for v in p.plane(0).as_chunks::<2>().0 {
            let s = u16::from_le_bytes(*v) >> shift;
            out.extend_from_slice(&s.to_le_bytes());
        }
    }
    if p.chroma == Chroma::Cs420 && fast {
        out.extend_from_slice(p.plane(1));
        out.extend_from_slice(p.plane(2));
        return out;
    }
    let put = |out: &mut Vec<u8>, v: u32| {
        if wide {
            out.extend_from_slice(&(v as u16).to_le_bytes());
        } else {
            out.push(v as u8);
        }
    };
    if p.chroma == Chroma::Mono {
        let grey = 1u32 << (format.bit_depth() - 1);
        for _ in 0..2 * cw * ch {
            put(&mut out, grey);
        }
        return out;
    }
    let (sx, sy) = p.chroma.shifts();
    let src_bytes = p.bytes_per_sample();
    for plane in 1..=2 {
        let data = p.plane(plane);
        let (pw, ph) = p.plane_size(plane);
        let (pw, ph) = (pw as usize, ph as usize);
        let stride = p.planes[plane].1;
        let sample = |x: usize, y: usize| -> u32 {
            let i = y.min(ph - 1) * stride + x.min(pw - 1) * src_bytes;
            if src_bytes == 2 {
                u32::from(u16::from_le_bytes([data[i], data[i + 1]]))
            } else {
                u32::from(data[i])
            }
        };
        // Source samples per output sample in each direction: 1 when the
        // source is already subsampled that way, else 2.
        let (fx, fy) = (2 >> sx, 2 >> sy);
        for cy in 0..ch {
            for cx in 0..cw {
                let mut sum = 0;
                for dy in 0..fy {
                    for dx in 0..fx {
                        sum += sample(cx * fx + dx, cy * fy + dy);
                    }
                }
                let n = (fx * fy) as u32;
                put(&mut out, ((sum + n / 2) / n) >> shift);
            }
        }
    }
    out
}

/// The colour description of a picture: what the bitstream signals, the
/// container's `Colour`/`colr` for what it leaves unspecified (VP9 signals
/// only the matrix).
pub(crate) fn color_of(p: &Picture, container: ColorInfo) -> ColorInfo {
    let c = cicp_color(
        u64::from(p.cicp.primaries),
        u64::from(p.cicp.transfer),
        u64::from(p.cicp.matrix),
        p.cicp.full_range,
    );
    ColorInfo {
        matrix: if c.matrix == Matrix::Unspecified {
            container.matrix
        } else {
            c.matrix
        },
        range: if p.cicp.full_range || container.range == ColorRange::Full {
            ColorRange::Full
        } else {
            ColorRange::Limited
        },
        transfer: if c.transfer == Transfer::Unspecified {
            container.transfer
        } else {
            c.transfer
        },
        primaries: if c.primaries == Primaries::Unspecified {
            container.primaries
        } else {
            c.primaries
        },
    }
}

#[cfg(test)]
mod tests {
    use rustomium_media_native::video::Cicp;

    use super::*;
    use crate::ring::video::FrameInfo;

    fn picture(
        w: u32,
        h: u32,
        depth: u8,
        chroma: Chroma,
        f: impl Fn(usize, u32, u32) -> u16,
    ) -> Picture {
        let bytes = if depth > 8 { 2 } else { 1 };
        let (sx, sy) = chroma.shifts();
        let mut data = Vec::new();
        let mut planes = [(0, 0); 3];
        let count = if chroma == Chroma::Mono { 1 } else { 3 };
        for (i, plane) in planes.iter_mut().enumerate() {
            if i >= count {
                *plane = (data.len(), 0);
                continue;
            }
            let (pw, ph) = if i == 0 {
                (w, h)
            } else {
                ((w + (1 << sx) - 1) >> sx, (h + (1 << sy) - 1) >> sy)
            };
            *plane = (data.len(), pw as usize * bytes);
            for y in 0..ph {
                for x in 0..pw {
                    let v = f(i, x, y);
                    if bytes == 2 {
                        data.extend_from_slice(&v.to_le_bytes());
                    } else {
                        data.push(v as u8);
                    }
                }
            }
        }
        Picture {
            width: w,
            height: h,
            bit_depth: depth,
            chroma,
            pts: 0,
            data,
            planes,
            cicp: Cicp::UNSPECIFIED,
        }
    }

    fn check_size(p: &Picture, out: &[u8]) {
        let info = FrameInfo::packed(
            1,
            0,
            0,
            (p.width, p.height),
            ring_format(p.bit_depth),
            ColorInfo::default(),
        )
        .unwrap();
        assert_eq!(out.len(), info.data_len as usize);
    }

    #[test]
    fn i420_is_copied_and_odd_sizes_round_up() {
        let p = picture(5, 3, 8, Chroma::Cs420, |i, x, y| {
            (i * 100) as u16 + (x + y * 10) as u16
        });
        let out = to_ring_layout(&p);
        check_size(&p, &out);
        assert_eq!(out, p.data);
    }

    #[test]
    fn chroma_is_averaged_to_420() {
        // 4:4:4: U = x, V = 2y; 2×2 blocks average.
        let p = picture(4, 4, 8, Chroma::Cs444, |i, x, y| match i {
            0 => 50,
            1 => x as u16 * 10,
            _ => y as u16 * 20,
        });
        let out = to_ring_layout(&p);
        check_size(&p, &out);
        let (u, v) = (&out[16..20], &out[20..24]);
        assert_eq!(u, [5, 25, 5, 25]);
        assert_eq!(v, [10, 10, 50, 50]);
        // 4:2:2: only rows pair up.
        let p = picture(4, 2, 8, Chroma::Cs422, |i, _, y| {
            if i == 0 { 0 } else { 100 + y as u16 * 10 }
        });
        let out = to_ring_layout(&p);
        check_size(&p, &out);
        assert_eq!(&out[8..], [105, 105, 105, 105]);
    }

    #[test]
    fn deep_and_monochrome_pictures() {
        // 12-bit 4:2:0: shifted to 10 bits.
        let p = picture(2, 2, 12, Chroma::Cs420, |_, _, _| 4000);
        let out = to_ring_layout(&p);
        check_size(&p, &out);
        assert!(
            out.as_chunks::<2>()
                .0
                .iter()
                .all(|s| u16::from_le_bytes(*s) == 1000)
        );
        // 10-bit monochrome: chroma at 512.
        let p = picture(3, 3, 10, Chroma::Mono, |_, _, _| 700);
        let out = to_ring_layout(&p);
        check_size(&p, &out);
        let chroma: Vec<u16> = out[18..]
            .as_chunks::<2>()
            .0
            .iter()
            .map(|s| u16::from_le_bytes(*s))
            .collect();
        assert_eq!(chroma, vec![512; 8]);
        // 8-bit monochrome: 128.
        let p = picture(2, 2, 8, Chroma::Mono, |_, _, _| 9);
        assert_eq!(to_ring_layout(&p), [9, 9, 9, 9, 128, 128]);
    }

    #[test]
    fn container_colour_fills_what_the_bitstream_leaves_out() {
        let mut p = picture(2, 2, 8, Chroma::Cs420, |_, _, _| 0);
        p.cicp.matrix = 1;
        let container = ColorInfo {
            matrix: Matrix::Bt601,
            range: ColorRange::Limited,
            transfer: Transfer::Pq,
            primaries: Primaries::Bt2020,
        };
        let c = color_of(&p, container);
        assert_eq!(c.matrix, Matrix::Bt709);
        assert_eq!(c.transfer, Transfer::Pq);
        assert_eq!(c.primaries, Primaries::Bt2020);
        assert_eq!(c.range, ColorRange::Limited);
    }
}
