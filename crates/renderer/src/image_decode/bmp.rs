//! BMP images and ICO / CUR icons (`favicon.ico`).
//!
//! An icon file is a directory of images, each a PNG or a headerless BMP
//! (a DIB whose height counts its 1-bit transparency mask too). DIBs:
//! `BITMAPINFOHEADER` and its V4/V5 extensions, 1/4/8-bit palettes, 16-,
//! 24- and 32-bit pixels (`BI_RGB` and `BI_BITFIELDS`), bottom-up or
//! top-down rows. Compressed bitmaps (RLE, embedded JPEG/PNG in a BMP) are
//! not decoded.
//!
//! Hostile input: every offset is bounds-checked and the size is checked
//! ([`super::check_size`]) before the pixel buffer is allocated.

use rustomium_gfx::RgbaImage;

use super::{ImageError, check_size};

fn u16_at(b: &[u8], at: usize) -> Option<u16> {
    Some(u16::from_le_bytes(b.get(at..at + 2)?.try_into().ok()?))
}

fn u32_at(b: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_le_bytes(b.get(at..at + 4)?.try_into().ok()?))
}

fn truncated() -> ImageError {
    ImageError::Corrupt("truncated bitmap".into())
}

/// Whether `bytes` start like an ICO or CUR file (mimesniff: `00 00 01 00`
/// or `00 00 02 00`) with at least one image.
pub(super) fn is_icon(bytes: &[u8]) -> bool {
    bytes.len() >= 6
        && bytes[..2] == [0, 0]
        && (bytes[2..4] == [1, 0] || bytes[2..4] == [2, 0])
        && u16_at(bytes, 4).is_some_and(|n| n > 0)
}

/// Whether `bytes` start like a BMP file.
pub(super) fn is_bmp(bytes: &[u8]) -> bool {
    bytes.len() >= 18 && bytes.starts_with(b"BM")
}

/// One image of an icon's directory.
#[derive(Debug, Clone, Copy)]
struct Entry {
    /// The larger side (the directory's 0 means 256).
    size: u32,
    bits: u16,
    offset: usize,
    len: usize,
}

/// Decodes the image of an icon file closest to `want` pixels (the
/// smallest at least that large, else the largest; without `want`, the
/// largest), trying the next best if one is corrupt.
pub(super) fn decode_icon(bytes: &[u8], want: Option<u32>) -> Result<RgbaImage, ImageError> {
    let count = usize::from(u16_at(bytes, 4).ok_or_else(truncated)?);
    let mut entries = Vec::with_capacity(count.min(256));
    for i in 0..count {
        let at = 6 + i * 16;
        let Some(e) = bytes.get(at..at + 16) else {
            break;
        };
        let side = |b: u8| if b == 0 { 256 } else { u32::from(b) };
        entries.push(Entry {
            size: side(e[0]).max(side(e[1])),
            bits: u16_at(e, 6).unwrap_or(0),
            len: u32_at(e, 8).unwrap_or(0) as usize,
            offset: u32_at(e, 12).unwrap_or(0) as usize,
        });
    }
    if entries.is_empty() {
        return Err(truncated());
    }
    // Best first: closest size (see above), then the most colours.
    let rank = |e: &Entry| {
        let size = match want {
            Some(w) if e.size >= w => (0, e.size),
            Some(_) => (1, u32::MAX - e.size),
            None => (0, u32::MAX - e.size),
        };
        (size, u16::MAX - e.bits)
    };
    entries.sort_by_key(rank);
    let mut error = truncated();
    for e in entries {
        let Some(data) = e
            .offset
            .checked_add(e.len)
            .and_then(|end| bytes.get(e.offset..end))
            .or_else(|| bytes.get(e.offset..))
            .filter(|d| !d.is_empty())
        else {
            continue;
        };
        let decoded = if data.starts_with(b"\x89PNG\r\n\x1A\n") {
            super::decode_png(data)
        } else {
            decode_dib(data, None, true)
        };
        match decoded {
            Ok(image) => return Ok(image),
            Err(e) => error = e,
        }
    }
    Err(error)
}

/// Decodes a BMP file.
pub(super) fn decode_bmp(bytes: &[u8]) -> Result<RgbaImage, ImageError> {
    let pixels = u32_at(bytes, 10).ok_or_else(truncated)? as usize;
    let dib = bytes.get(14..).ok_or_else(truncated)?;
    decode_dib(
        dib,
        Some(pixels.checked_sub(14).ok_or_else(truncated)?),
        false,
    )
}

/// A colour channel stored under a bit mask.
#[derive(Debug, Clone, Copy)]
struct Channel {
    mask: u32,
    shift: u32,
    max: u32,
}

impl Channel {
    fn new(mask: u32) -> Channel {
        let shift = if mask == 0 { 0 } else { mask.trailing_zeros() };
        Channel {
            mask,
            shift,
            max: if mask == 0 { 0 } else { mask >> shift },
        }
    }

    fn get(self, v: u32) -> Option<u8> {
        if self.max == 0 {
            return None;
        }
        let c = (v & self.mask) >> self.shift;
        Some(((c * 255 + self.max / 2) / self.max) as u8)
    }
}

const BI_RGB: u32 = 0;
const BI_BITFIELDS: u32 = 3;
const BI_ALPHABITFIELDS: u32 = 6;

/// Decodes a device-independent bitmap: `pixels` is where its pixels start
/// (after the palette if `None`); an `icon` DIB's height includes its AND
/// mask, which follows the pixels.
fn decode_dib(dib: &[u8], pixels: Option<usize>, icon: bool) -> Result<RgbaImage, ImageError> {
    let header = u32_at(dib, 0).ok_or_else(truncated)? as usize;
    if header < 40 {
        return Err(ImageError::Corrupt("unsupported bitmap header".into()));
    }
    let width = i32::from_le_bytes(dib.get(4..8).ok_or_else(truncated)?.try_into().unwrap());
    let raw_height = i32::from_le_bytes(dib.get(8..12).ok_or_else(truncated)?.try_into().unwrap());
    let bits = u16_at(dib, 14).ok_or_else(truncated)?;
    let compression = u32_at(dib, 16).ok_or_else(truncated)?;
    let colors_used = u32_at(dib, 32).ok_or_else(truncated)?;
    let top_down = raw_height < 0 && !icon;
    let mut height = raw_height.unsigned_abs();
    if icon {
        height /= 2;
    }
    if width <= 0 {
        return Err(ImageError::Corrupt("bad bitmap width".into()));
    }
    let width = width as u32;
    check_size(width, height)?;
    if !matches!(bits, 1 | 4 | 8 | 16 | 24 | 32) {
        return Err(ImageError::Corrupt(format!(
            "{bits}-bit bitmaps unsupported"
        )));
    }
    // Bit masks: in a V4/V5 header, else right after the 40-byte header.
    let mut after_header = header;
    let masks = match compression {
        BI_RGB => None,
        BI_BITFIELDS | BI_ALPHABITFIELDS if matches!(bits, 16 | 32) => {
            let n = if compression == BI_ALPHABITFIELDS {
                4
            } else {
                3
            };
            let at = if header >= 52 { 40 } else { header };
            if header < 52 {
                after_header += 4 * n;
            }
            let get = |i: usize| u32_at(dib, at + 4 * i).ok_or_else(truncated);
            let alpha = if n == 4 || header >= 56 {
                u32_at(dib, at + 12).unwrap_or(0)
            } else {
                0
            };
            Some([get(0)?, get(1)?, get(2)?, alpha])
        }
        _ => return Err(ImageError::Corrupt("compressed bitmaps unsupported".into())),
    };
    let palette_len = if bits <= 8 {
        let full = 1usize << bits;
        match colors_used as usize {
            0 => full,
            n => n.min(full),
        }
    } else {
        0
    };
    let palette: Vec<[u8; 4]> = (0..palette_len)
        .map(|i| {
            dib.get(after_header + i * 4..after_header + i * 4 + 4)
                .map(|p| [p[2], p[1], p[0], 255])
                .ok_or_else(truncated)
        })
        .collect::<Result<_, _>>()?;
    let start = pixels.unwrap_or(after_header + palette_len * 4);
    let stride = (width as usize * usize::from(bits)).div_ceil(32) * 4;
    let rows = stride.checked_mul(height as usize).ok_or_else(truncated)?;
    let data = start
        .checked_add(rows)
        .and_then(|end| dib.get(start..end))
        .ok_or_else(truncated)?;
    let channels = masks.map(|m| m.map(Channel::new)).unwrap_or(match bits {
        16 => [0x7C00, 0x03E0, 0x001F, 0].map(Channel::new),
        _ => [0x00FF_0000, 0x0000_FF00, 0x0000_00FF, 0xFF00_0000].map(Channel::new),
    });
    let (w, h) = (width as usize, height as usize);
    let mut out = vec![0u8; w * h * 4];
    for y in 0..h {
        let src = if top_down { y } else { h - 1 - y };
        let row = &data[src * stride..(src + 1) * stride];
        for x in 0..w {
            let px = match bits {
                1 | 4 | 8 => {
                    let b = usize::from(bits);
                    let bit = x * b;
                    let byte = row[bit / 8];
                    let index = (byte >> (8 - b - bit % 8)) & ((1u16 << b) - 1) as u8;
                    palette
                        .get(usize::from(index))
                        .copied()
                        .unwrap_or([0, 0, 0, 255])
                }
                24 => [row[x * 3 + 2], row[x * 3 + 1], row[x * 3], 255],
                16 | 32 => {
                    let v = if bits == 16 {
                        u32::from(u16::from_le_bytes([row[x * 2], row[x * 2 + 1]]))
                    } else {
                        u32::from_le_bytes(row[x * 4..x * 4 + 4].try_into().unwrap())
                    };
                    let [r, g, b, a] = channels;
                    [
                        r.get(v).unwrap_or(0),
                        g.get(v).unwrap_or(0),
                        b.get(v).unwrap_or(0),
                        a.get(v).unwrap_or(255),
                    ]
                }
                _ => unreachable!("checked above"),
            };
            out[(y * w + x) * 4..(y * w + x) * 4 + 4].copy_from_slice(&px);
        }
    }
    // 32-bit pixels whose alpha is all zero have none (BI_RGB writers
    // leave it unset): opaque, then the icon mask decides.
    let has_alpha = bits == 32 && out.as_chunks::<4>().0.iter().any(|p| p[3] != 0);
    if bits == 32 && !has_alpha {
        out.as_chunks_mut::<4>()
            .0
            .iter_mut()
            .for_each(|p| p[3] = 255);
    }
    if icon && !has_alpha {
        let mask_stride = w.div_ceil(32) * 4;
        let mask = start
            .checked_add(rows)
            .and_then(|at| dib.get(at..at + mask_stride * h));
        if let Some(mask) = mask {
            for y in 0..h {
                let row = &mask[(h - 1 - y) * mask_stride..(h - y) * mask_stride];
                for x in 0..w {
                    if row[x / 8] & (0x80 >> (x % 8)) != 0 {
                        out[(y * w + x) * 4 + 3] = 0;
                    }
                }
            }
        }
    }
    Ok(RgbaImage {
        width,
        height,
        data: out,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A `BITMAPINFOHEADER` for a `w`×`h` DIB (`h` doubled for icons).
    fn info(w: i32, h: i32, bits: u16, compression: u32, colors: u32) -> Vec<u8> {
        let mut v = Vec::new();
        v.extend(40u32.to_le_bytes());
        v.extend(w.to_le_bytes());
        v.extend(h.to_le_bytes());
        v.extend(1u16.to_le_bytes());
        v.extend(bits.to_le_bytes());
        v.extend(compression.to_le_bytes());
        v.extend([0u8; 12]);
        v.extend(colors.to_le_bytes());
        v.extend(0u32.to_le_bytes());
        v
    }

    /// An icon file holding `images` (each `(side, data)`).
    fn icon(images: &[(u8, Vec<u8>)]) -> Vec<u8> {
        let mut v = vec![0, 0, 1, 0];
        v.extend((images.len() as u16).to_le_bytes());
        let mut offset = 6 + 16 * images.len();
        for (side, data) in images {
            v.extend([*side, *side, 0, 0]);
            v.extend(1u16.to_le_bytes());
            v.extend(32u16.to_le_bytes());
            v.extend((data.len() as u32).to_le_bytes());
            v.extend((offset as u32).to_le_bytes());
            offset += data.len();
        }
        for (_, data) in images {
            v.extend(data);
        }
        v
    }

    /// A 2×2 32-bit icon DIB of one colour (bottom-up, with an empty mask).
    fn dib32(bgra: [u8; 4]) -> Vec<u8> {
        let mut v = info(2, 4, 32, BI_RGB, 0);
        for _ in 0..4 {
            v.extend(bgra);
        }
        v.extend([0u8; 8]);
        v
    }

    #[test]
    fn picks_the_icon_image_closest_to_the_wanted_size() {
        let red = dib32([0, 0, 255, 255]);
        let blue = dib32([255, 0, 0, 255]);
        // Directory sizes 16 (red) and 48 (blue); the DIBs are 2×2.
        let file = icon(&[(16, red), (48, blue)]);
        assert!(is_icon(&file));
        let px = |want| decode_icon(&file, want).unwrap().data[..4].to_vec();
        assert_eq!(px(Some(32)), [0, 0, 255, 255]); // 48 is the smallest ≥ 32
        assert_eq!(px(Some(16)), [255, 0, 0, 255]);
        assert_eq!(px(Some(64)), [0, 0, 255, 255]); // none that large: the largest
        assert_eq!(px(None), [0, 0, 255, 255]);
    }

    #[test]
    fn icon_masks_and_palettes() {
        // 2×2, 1 bit: palette black/white, rows bottom-up, AND mask hides
        // the bottom-left pixel.
        let mut d = info(2, 4, 1, BI_RGB, 2);
        d.extend([0, 0, 0, 0, 255, 255, 255, 0]);
        d.extend([0b0100_0000, 0, 0, 0]); // bottom row: black, white
        d.extend([0b1000_0000, 0, 0, 0]); // top row: white, black
        d.extend([0b1000_0000, 0, 0, 0]); // mask bottom row: left hidden
        d.extend([0, 0, 0, 0]);
        let img = decode_icon(&icon(&[(2, d)]), None).unwrap();
        assert_eq!((img.width, img.height), (2, 2));
        assert_eq!(
            img.data,
            [
                255, 255, 255, 255, 0, 0, 0, 255, // top
                0, 0, 0, 0, 255, 255, 255, 255, // bottom
            ]
        );
    }

    #[test]
    fn icons_with_png_images() {
        let mut png = Vec::new();
        {
            let mut e = png::Encoder::new(&mut png, 1, 1);
            e.set_color(png::ColorType::Rgba);
            e.write_header()
                .unwrap()
                .write_image_data(&[1, 2, 3, 4])
                .unwrap();
        }
        let img = decode_icon(&icon(&[(1, png)]), Some(32)).unwrap();
        assert_eq!(img.data, [1, 2, 3, 4]);
    }

    #[test]
    fn bmp_files() {
        // 24-bit, top-down 2×1: blue then green.
        let mut f = b"BM".to_vec();
        f.extend(0u32.to_le_bytes());
        f.extend(0u32.to_le_bytes());
        f.extend(54u32.to_le_bytes());
        f.extend(info(2, -1, 24, BI_RGB, 0));
        f.extend([255, 0, 0, 0, 255, 0, 0, 0]);
        assert!(is_bmp(&f));
        let img = decode_bmp(&f).unwrap();
        assert_eq!(img.data, [0, 0, 255, 255, 0, 255, 0, 255]);
        // 16-bit 5-6-5 bit fields: one pure red pixel.
        let mut f = b"BM".to_vec();
        f.extend([0; 8]);
        f.extend(66u32.to_le_bytes());
        f.extend(info(1, 1, 16, BI_BITFIELDS, 0));
        f.extend(0xF800u32.to_le_bytes());
        f.extend(0x07E0u32.to_le_bytes());
        f.extend(0x001Fu32.to_le_bytes());
        f.extend([0x00, 0xF8, 0, 0]);
        assert_eq!(decode_bmp(&f).unwrap().data, [255, 0, 0, 255]);
    }

    #[test]
    fn hostile_bitmaps_are_errors() {
        assert!(decode_icon(&[0, 0, 1, 0, 1, 0], None).is_err());
        let mut d = info(100_000, 200_000, 32, BI_RGB, 0);
        d.extend([0; 16]);
        assert!(decode_icon(&icon(&[(0, d)]), None).is_err());
        // Pixels shorter than the header says.
        let mut d = info(4, 8, 32, BI_RGB, 0);
        d.extend([0; 10]);
        assert!(decode_icon(&icon(&[(4, d)]), None).is_err());
        let d = info(2, 4, 8, 1 /* RLE8 */, 0);
        assert!(decode_icon(&icon(&[(2, d)]), None).is_err());
        assert!(decode_bmp(b"BM\0\0\0\0\0\0\0\0\x05\0\0\0").is_err());
    }
}
