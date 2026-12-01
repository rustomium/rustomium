//! Image sniffing and decoding with size limits (ENG-067, first part).
//!
//! Formats: PNG (`png`), JPEG (`zune-jpeg`), GIF (`gif`, first frame) and
//! WebP (`image-webp`, first frame), BMP and ICO/CUR icons (`bmp`), plus
//! SVG documents (rendered by
//! `rustomium-svg`; [`decode_image`] also keeps their vector source for
//! crisp painting, see [`crate::svg`]). The format is sniffed from the bytes
//! (<https://mimesniff.spec.whatwg.org/#matching-an-image-type-pattern>),
//! not taken from `Content-Type`.
//!
//! Hostile input: dimensions are checked against [`MAX_DIMENSION`] and
//! [`MAX_PIXELS`] from the header before any pixel buffer is allocated, and
//! decoders run with memory limits. Errors are reported, never panics.

use std::fmt;
use std::io::Cursor;

use rustomium_gfx::{Image, RgbaImage};

mod bmp;

/// Largest accepted width or height.
pub const MAX_DIMENSION: u32 = 16_384;
/// Largest accepted number of pixels (about 128 MiB of RGBA).
pub const MAX_PIXELS: u64 = 32 * 1024 * 1024;

/// A supported image format.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ImageFormat {
    /// PNG.
    Png,
    /// JPEG.
    Jpeg,
    /// GIF (first frame).
    Gif,
    /// WebP (first frame).
    WebP,
    /// BMP.
    Bmp,
    /// ICO or CUR icon (the largest image).
    Ico,
}

impl ImageFormat {
    /// The MIME type.
    pub fn mime_type(self) -> &'static str {
        match self {
            ImageFormat::Png => "image/png",
            ImageFormat::Jpeg => "image/jpeg",
            ImageFormat::Gif => "image/gif",
            ImageFormat::WebP => "image/webp",
            ImageFormat::Bmp => "image/bmp",
            ImageFormat::Ico => "image/x-icon",
        }
    }
}

/// Whether a `type` attribute (e.g. on `<source>`) names a format we decode.
pub fn is_supported_mime_type(mime: &str) -> bool {
    let essence = mime.split(';').next().unwrap_or("").trim();
    [
        "image/png",
        "image/jpeg",
        "image/jpg",
        "image/pjpeg",
        "image/gif",
        "image/webp",
        "image/apng",
        "image/svg+xml",
        "image/bmp",
        "image/x-icon",
        "image/vnd.microsoft.icon",
    ]
    .iter()
    .any(|m| essence.eq_ignore_ascii_case(m))
}

/// Why an image could not be decoded.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ImageError {
    /// The bytes are not in a supported format.
    UnknownFormat,
    /// The image is larger than the limits.
    TooLarge {
        /// Width.
        width: u32,
        /// Height.
        height: u32,
    },
    /// The data is corrupt.
    Corrupt(String),
}

impl fmt::Display for ImageError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ImageError::UnknownFormat => f.write_str("unsupported image format"),
            ImageError::TooLarge { width, height } => {
                write!(f, "image too large ({width}x{height})")
            }
            ImageError::Corrupt(e) => write!(f, "corrupt image: {e}"),
        }
    }
}

impl std::error::Error for ImageError {}

/// Sniffs the image format from the first bytes.
pub fn sniff(bytes: &[u8]) -> Option<ImageFormat> {
    if bytes.starts_with(b"\x89PNG\r\n\x1A\n") {
        Some(ImageFormat::Png)
    } else if bytes.starts_with(b"\xFF\xD8\xFF") {
        Some(ImageFormat::Jpeg)
    } else if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        Some(ImageFormat::Gif)
    } else if bytes.len() >= 14 && &bytes[..4] == b"RIFF" && &bytes[8..14] == b"WEBPVP" {
        Some(ImageFormat::WebP)
    } else if bmp::is_bmp(bytes) {
        Some(ImageFormat::Bmp)
    } else if bmp::is_icon(bytes) {
        Some(ImageFormat::Ico)
    } else {
        None
    }
}

fn check_size(width: u32, height: u32) -> Result<(), ImageError> {
    if width == 0 || height == 0 {
        return Err(ImageError::Corrupt("zero-sized image".into()));
    }
    if width > MAX_DIMENSION
        || height > MAX_DIMENSION
        || u64::from(width) * u64::from(height) > MAX_PIXELS
    {
        return Err(ImageError::TooLarge { width, height });
    }
    Ok(())
}

fn corrupt(e: impl fmt::Display) -> ImageError {
    ImageError::Corrupt(e.to_string())
}

/// Decodes an image for display: the image (SVG documents are rasterized
/// at their natural size and keep their vector source, see
/// [`crate::svg::vector_source`]) and, for an SVG with a `viewBox` but no
/// natural size, its natural aspect ratio.
pub fn decode_image(bytes: &[u8]) -> Result<(Image, Option<f32>), ImageError> {
    if sniff(bytes).is_none() && crate::svg::sniff(bytes) {
        return crate::svg::decode(bytes).ok_or(ImageError::UnknownFormat);
    }
    decode(bytes).map(|i| (Image::from_rgba(i), None))
}

/// [`decode_image`] for scripts (`createImageBitmap(blob)`), the decoder the
/// renderer installs with `rustomium_bindings::canvas::set_image_decoder`.
pub fn decode_for_script(bytes: &[u8]) -> Option<Image> {
    decode_image(bytes).ok().map(|(i, _)| i)
}

/// Decodes an image to non-premultiplied RGBA8.
pub fn decode(bytes: &[u8]) -> Result<RgbaImage, ImageError> {
    let Some(format) = sniff(bytes) else {
        // SVG images are rasterized at their natural size (see `crate::svg`).
        if crate::svg::sniff(bytes) {
            return crate::svg::rasterize(bytes).ok_or(ImageError::UnknownFormat);
        }
        return Err(ImageError::UnknownFormat);
    };
    match format {
        ImageFormat::Png => decode_png(bytes),
        ImageFormat::Jpeg => decode_jpeg(bytes),
        ImageFormat::Gif => decode_gif(bytes),
        ImageFormat::WebP => decode_webp(bytes),
        ImageFormat::Bmp => bmp::decode_bmp(bytes),
        ImageFormat::Ico => bmp::decode_icon(bytes, None),
    }
}

/// Decodes the image of an ICO/CUR file closest to `want` pixels (the
/// smallest at least that large, else the largest).
pub fn decode_icon(bytes: &[u8], want: u32) -> Result<RgbaImage, ImageError> {
    bmp::decode_icon(bytes, Some(want))
}

/// Whether `bytes` are an ICO or CUR file.
pub fn is_icon(bytes: &[u8]) -> bool {
    bmp::is_icon(bytes)
}

/// Memory budget for decoder-internal allocations.
const DECODER_MEMORY_LIMIT: usize = (MAX_PIXELS as usize) * 8;

fn decode_png(bytes: &[u8]) -> Result<RgbaImage, ImageError> {
    let mut decoder = png::Decoder::new_with_limits(
        Cursor::new(bytes),
        png::Limits {
            bytes: DECODER_MEMORY_LIMIT,
        },
    );
    decoder.set_transformations(png::Transformations::EXPAND | png::Transformations::STRIP_16);
    decoder.set_ignore_text_chunk(true);
    let mut reader = decoder.read_info().map_err(corrupt)?;
    let (width, height) = {
        let info = reader.info();
        (info.width, info.height)
    };
    check_size(width, height)?;
    let size = reader
        .output_buffer_size()
        .ok_or(ImageError::TooLarge { width, height })?;
    let mut buf = vec![0; size];
    let info = reader.next_frame(&mut buf).map_err(corrupt)?;
    buf.truncate(info.buffer_size());
    let data = match info.color_type {
        png::ColorType::Rgba => buf,
        png::ColorType::Rgb => buf
            .as_chunks::<3>()
            .0
            .iter()
            .flat_map(|p| [p[0], p[1], p[2], 255])
            .collect(),
        png::ColorType::GrayscaleAlpha => buf
            .as_chunks::<2>()
            .0
            .iter()
            .flat_map(|p| [p[0], p[0], p[0], p[1]])
            .collect(),
        png::ColorType::Grayscale => buf.iter().flat_map(|&g| [g, g, g, 255]).collect(),
        png::ColorType::Indexed => return Err(corrupt("indexed PNG not expanded")),
    };
    finish(info.width, info.height, data)
}

fn finish(width: u32, height: u32, data: Vec<u8>) -> Result<RgbaImage, ImageError> {
    let expected = width as usize * height as usize * 4;
    if data.len() != expected {
        return Err(corrupt(format!(
            "pixel buffer is {} bytes, expected {expected}",
            data.len()
        )));
    }
    Ok(RgbaImage {
        width,
        height,
        data,
    })
}

fn decode_jpeg(bytes: &[u8]) -> Result<RgbaImage, ImageError> {
    use zune_jpeg::zune_core::colorspace::ColorSpace;
    use zune_jpeg::zune_core::options::DecoderOptions;
    let options = DecoderOptions::default()
        .jpeg_set_out_colorspace(ColorSpace::RGBA)
        .set_max_width(MAX_DIMENSION as usize)
        .set_max_height(MAX_DIMENSION as usize)
        .set_strict_mode(false);
    let mut decoder = zune_jpeg::JpegDecoder::new_with_options(Cursor::new(bytes), options);
    decoder
        .decode_headers()
        .map_err(|e| corrupt(format!("{e:?}")))?;
    let info = decoder.info().ok_or_else(|| corrupt("no JPEG header"))?;
    let (width, height) = (u32::from(info.width), u32::from(info.height));
    check_size(width, height)?;
    let size = decoder
        .output_buffer_size()
        .ok_or(ImageError::TooLarge { width, height })?;
    if size != width as usize * height as usize * 4 {
        return Err(corrupt("unexpected JPEG output colour space"));
    }
    let mut data = vec![0; size];
    decoder
        .decode_into(&mut data)
        .map_err(|e| corrupt(format!("{e:?}")))?;
    finish(width, height, data)
}

fn decode_gif(bytes: &[u8]) -> Result<RgbaImage, ImageError> {
    let mut options = gif::DecodeOptions::new();
    options.set_color_output(gif::ColorOutput::RGBA);
    options.set_memory_limit(gif::MemoryLimit::Bytes(
        std::num::NonZeroU64::new(DECODER_MEMORY_LIMIT as u64).unwrap_or(std::num::NonZeroU64::MIN),
    ));
    let mut decoder = options.read_info(Cursor::new(bytes)).map_err(corrupt)?;
    let (width, height) = (u32::from(decoder.width()), u32::from(decoder.height()));
    check_size(width, height)?;
    let mut canvas = vec![0u8; width as usize * height as usize * 4];
    if let Some(frame) = decoder.read_next_frame().map_err(corrupt)? {
        // Composite the first frame onto the logical screen.
        let (fx, fy) = (usize::from(frame.left), usize::from(frame.top));
        let (fw, fh) = (usize::from(frame.width), usize::from(frame.height));
        let (w, h) = (width as usize, height as usize);
        for y in 0..fh {
            let dy = fy + y;
            if dy >= h {
                break;
            }
            for x in 0..fw {
                let dx = fx + x;
                if dx >= w {
                    break;
                }
                let s = (y * fw + x) * 4;
                let Some(px) = frame.buffer.get(s..s + 4) else {
                    break;
                };
                let d = (dy * w + dx) * 4;
                canvas[d..d + 4].copy_from_slice(px);
            }
        }
    }
    finish(width, height, canvas)
}

fn decode_webp(bytes: &[u8]) -> Result<RgbaImage, ImageError> {
    let mut decoder = image_webp::WebPDecoder::new(Cursor::new(bytes)).map_err(corrupt)?;
    decoder.set_memory_limit(DECODER_MEMORY_LIMIT);
    let (width, height) = decoder.dimensions();
    check_size(width, height)?;
    let size = decoder
        .output_buffer_size()
        .ok_or(ImageError::TooLarge { width, height })?;
    let mut buf = vec![0; size];
    decoder.read_image(&mut buf).map_err(corrupt)?;
    let data = if decoder.has_alpha() {
        buf
    } else {
        buf.as_chunks::<3>()
            .0
            .iter()
            .flat_map(|p| [p[0], p[1], p[2], 255])
            .collect()
    };
    finish(width, height, data)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn png_bytes(width: u32, height: u32) -> Vec<u8> {
        let mut img = RgbaImage::new(width, height);
        for (i, px) in img.data.chunks_mut(4).enumerate() {
            px.copy_from_slice(&[(i % 251) as u8, 10, 200, 255]);
        }
        img.to_png().expect("encode")
    }

    #[test]
    fn sniffs_formats() {
        assert_eq!(sniff(&png_bytes(1, 1)), Some(ImageFormat::Png));
        assert_eq!(sniff(b"\xFF\xD8\xFF\xE0"), Some(ImageFormat::Jpeg));
        assert_eq!(sniff(b"GIF89a...."), Some(ImageFormat::Gif));
        assert_eq!(sniff(b"RIFF\0\0\0\0WEBPVP8 "), Some(ImageFormat::WebP));
        assert_eq!(sniff(b"<svg"), None);
        assert!(is_supported_mime_type("image/webp"));
        assert!(!is_supported_mime_type("image/avif"));
    }

    /// Image CDNs (Akamai Image Manager on www.amd.com) serve whatever the
    /// `Accept` header lists first: every type it names must decode.
    #[test]
    fn image_accept_header_lists_only_decodable_types() {
        for item in rustomium_net::IMAGE_ACCEPT.split(',') {
            let mime = item.split(';').next().unwrap_or("").trim();
            if mime.starts_with("image/") && mime != "image/*" {
                assert!(is_supported_mime_type(mime), "{mime} is not decodable");
            }
        }
        assert!(!rustomium_net::IMAGE_ACCEPT.contains("avif"));
    }

    #[test]
    fn decodes_png() {
        let img = decode(&png_bytes(3, 2)).expect("decode");
        assert_eq!((img.width, img.height), (3, 2));
        assert_eq!(img.pixel(1, 0), [1, 10, 200, 255]);
    }

    #[test]
    fn decodes_gif_first_frame() {
        let mut out = Vec::new();
        {
            let mut enc = gif::Encoder::new(&mut out, 2, 2, &[255, 0, 0, 0, 0, 255]).expect("enc");
            let frame = gif::Frame {
                width: 2,
                height: 2,
                buffer: std::borrow::Cow::Borrowed(&[0, 1, 1, 0]),
                ..gif::Frame::default()
            };
            enc.write_frame(&frame).expect("frame");
        }
        let img = decode(&out).expect("decode");
        assert_eq!((img.width, img.height), (2, 2));
        assert_eq!(img.pixel(0, 0), [255, 0, 0, 255]);
        assert_eq!(img.pixel(1, 0), [0, 0, 255, 255]);
    }

    #[test]
    fn rejects_garbage_and_huge_images() {
        assert_eq!(decode(b"nope"), Err(ImageError::UnknownFormat));
        assert!(matches!(
            decode(b"\x89PNG\r\n\x1A\n\0\0"),
            Err(ImageError::Corrupt(_))
        ));
        assert!(matches!(
            decode(b"\xFF\xD8\xFF\xE0\0\x10JFIF"),
            Err(ImageError::Corrupt(_))
        ));
        assert!(matches!(decode(b"GIF89a\x01"), Err(ImageError::Corrupt(_))));
        assert!(decode(b"RIFF\x10\0\0\0WEBPVP8 \x04\0\0\0abcd").is_err());
        // A PNG header claiming 100000 x 100000 pixels.
        let mut huge = png_bytes(1, 1);
        huge[16..20].copy_from_slice(&100_000u32.to_be_bytes());
        huge[20..24].copy_from_slice(&100_000u32.to_be_bytes());
        // Fix the IHDR CRC so the decoder gets as far as the size check.
        let crc = crc32(&huge[12..29]);
        huge[29..33].copy_from_slice(&crc.to_be_bytes());
        assert!(matches!(decode(&huge), Err(ImageError::TooLarge { .. })));
        // Truncated data at every length never panics.
        let good = png_bytes(4, 4);
        for len in 0..good.len() {
            let _ = decode(&good[..len]);
        }
    }

    fn crc32(data: &[u8]) -> u32 {
        let mut crc = 0xFFFF_FFFFu32;
        for &b in data {
            crc ^= u32::from(b);
            for _ in 0..8 {
                crc = if crc & 1 != 0 {
                    (crc >> 1) ^ 0xEDB8_8320
                } else {
                    crc >> 1
                };
            }
        }
        !crc
    }
}
