//! Images: inputs for the display list and RGBA output buffers (PNG I/O, diffing).

use std::fmt;
use std::io::Cursor;
use std::path::Path as FsPath;
use std::sync::Arc;

use vello::peniko::{self, ImageAlphaType, ImageData, ImageFormat};

use crate::GfxError;

/// An immutable, shareable bitmap used by [`crate::DisplayItem::Image`].
///
/// Cloning is cheap; renderers cache uploads by identity.
#[derive(Clone)]
pub struct Image {
    pub(crate) data: ImageData,
}

impl Image {
    /// Creates an image from non-premultiplied RGBA8 pixels.
    pub fn from_rgba(image: RgbaImage) -> Self {
        Self {
            data: ImageData {
                data: peniko::Blob::new(Arc::new(image.data)),
                format: ImageFormat::Rgba8,
                alpha_type: ImageAlphaType::Alpha,
                width: image.width,
                height: image.height,
            },
        }
    }

    /// Creates an image from premultiplied RGBA8 pixels (a canvas bitmap
    /// as the rasterizer leaves it: no conversion per pixel).
    pub fn from_premultiplied_rgba(image: RgbaImage) -> Self {
        Self {
            data: ImageData {
                data: peniko::Blob::new(Arc::new(image.data)),
                format: ImageFormat::Rgba8,
                alpha_type: ImageAlphaType::AlphaPremultiplied,
                width: image.width,
                height: image.height,
            },
        }
    }

    /// [`Image::from_rgba`] with pixels that others keep too.
    pub fn from_shared_rgba(data: Arc<Vec<u8>>, width: u32, height: u32) -> Self {
        Self {
            data: ImageData {
                data: peniko::Blob::new(data),
                format: ImageFormat::Rgba8,
                alpha_type: ImageAlphaType::Alpha,
                width,
                height,
            },
        }
    }

    /// Whether the pixels are stored premultiplied by their alpha.
    pub fn is_premultiplied(&self) -> bool {
        self.data.alpha_type == ImageAlphaType::AlphaPremultiplied
    }

    /// Width in pixels.
    pub fn width(&self) -> u32 {
        self.data.width
    }

    /// The pixels as straight-alpha RGBA8 (WebGL texture uploads).
    pub fn straight_rgba(&self) -> Option<Vec<u8>> {
        if self.data.format != ImageFormat::Rgba8 {
            return None;
        }
        let mut px = self.data.data.data().to_vec();
        if self.data.alpha_type == ImageAlphaType::AlphaPremultiplied {
            for p in px.as_chunks_mut::<4>().0 {
                let a = u32::from(p[3]);
                if a != 0 && a != 255 {
                    for c in &mut p[..3] {
                        *c = ((u32::from(*c) * 255 + a / 2) / a).min(255) as u8;
                    }
                }
            }
        }
        Some(px)
    }

    /// Height in pixels.
    pub fn height(&self) -> u32 {
        self.data.height
    }

    /// An identifier of the pixel data, shared by clones (embedders use
    /// it to key caches of derived data, e.g. the vector source of an
    /// image rasterized from SVG).
    pub fn id(&self) -> u64 {
        self.data.data.id()
    }

    /// A copy whose alpha is the luminance of this image (times its alpha)
    /// and whose colour is black: a CSS luminance mask as an alpha mask.
    pub fn luminance_to_alpha(&self) -> Image {
        let src = self.data.data.data();
        // (Premultiplied colours already carry the alpha factor.)
        let premultiplied = self.is_premultiplied();
        let mut out = Vec::with_capacity(src.len());
        for px in src.as_chunks::<4>().0 {
            let l =
                0.2126 * f32::from(px[0]) + 0.7152 * f32::from(px[1]) + 0.0722 * f32::from(px[2]);
            let alpha = if premultiplied {
                255.0
            } else {
                f32::from(px[3])
            };
            let a = (l / 255.0 * alpha).round().clamp(0.0, 255.0) as u8;
            out.extend_from_slice(&[0, 0, 0, a]);
        }
        Image::from_rgba(RgbaImage {
            width: self.width(),
            height: self.height(),
            data: out,
        })
    }
}

impl PartialEq for Image {
    fn eq(&self, other: &Self) -> bool {
        self.id() == other.id()
    }
}

impl fmt::Debug for Image {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Image")
            .field("width", &self.data.width)
            .field("height", &self.data.height)
            .finish()
    }
}

/// An owned buffer of non-premultiplied RGBA8 pixels, row-major, no padding.
#[derive(Clone, PartialEq, Eq)]
pub struct RgbaImage {
    /// Width in pixels.
    pub width: u32,
    /// Height in pixels.
    pub height: u32,
    /// `width * height * 4` bytes.
    pub data: Vec<u8>,
}

impl fmt::Debug for RgbaImage {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RgbaImage")
            .field("width", &self.width)
            .field("height", &self.height)
            .finish_non_exhaustive()
    }
}

/// Statistics from [`RgbaImage::compare`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ImageDiff {
    /// Largest per-channel absolute difference.
    pub max_channel_diff: u8,
    /// Number of pixels whose largest channel difference exceeds the threshold.
    pub differing_pixels: u64,
    /// Total number of pixels compared.
    pub total_pixels: u64,
}

impl ImageDiff {
    /// Fraction of pixels that differ by more than the threshold.
    pub fn differing_fraction(&self) -> f64 {
        if self.total_pixels == 0 {
            0.0
        } else {
            self.differing_pixels as f64 / self.total_pixels as f64
        }
    }
}

impl RgbaImage {
    /// A transparent image.
    pub fn new(width: u32, height: u32) -> Self {
        Self {
            width,
            height,
            data: vec![0; width as usize * height as usize * 4],
        }
    }

    /// The pixel at `(x, y)` as `[r, g, b, a]`.
    pub fn pixel(&self, x: u32, y: u32) -> [u8; 4] {
        let i = (y as usize * self.width as usize + x as usize) * 4;
        [
            self.data[i],
            self.data[i + 1],
            self.data[i + 2],
            self.data[i + 3],
        ]
    }

    /// Encodes as PNG.
    pub fn to_png(&self) -> Result<Vec<u8>, GfxError> {
        let mut out = Vec::new();
        {
            let mut encoder = png::Encoder::new(&mut out, self.width, self.height);
            encoder.set_color(png::ColorType::Rgba);
            encoder.set_depth(png::BitDepth::Eight);
            encoder.set_compression(png::Compression::High);
            let mut writer = encoder
                .write_header()
                .map_err(|e| GfxError::Png(e.to_string()))?;
            writer
                .write_image_data(&self.data)
                .map_err(|e| GfxError::Png(e.to_string()))?;
        }
        Ok(out)
    }

    /// Writes a PNG file.
    pub fn save_png(&self, path: impl AsRef<FsPath>) -> Result<(), GfxError> {
        let bytes = self.to_png()?;
        std::fs::write(path, bytes).map_err(|e| GfxError::Io(e.to_string()))
    }

    /// Decodes an 8-bit RGBA or RGB PNG.
    pub fn from_png(bytes: &[u8]) -> Result<Self, GfxError> {
        let mut decoder = png::Decoder::new(Cursor::new(bytes));
        decoder.set_transformations(png::Transformations::EXPAND | png::Transformations::STRIP_16);
        let mut reader = decoder
            .read_info()
            .map_err(|e| GfxError::Png(e.to_string()))?;
        let mut buf = vec![
            0;
            reader
                .output_buffer_size()
                .ok_or_else(|| GfxError::Png("image too large".into()))?
        ];
        let info = reader
            .next_frame(&mut buf)
            .map_err(|e| GfxError::Png(e.to_string()))?;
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
            png::ColorType::Indexed => {
                return Err(GfxError::Png("indexed PNG not expanded".into()));
            }
        };
        Ok(Self {
            width: info.width,
            height: info.height,
            data,
        })
    }

    /// Reads a PNG file.
    pub fn load_png(path: impl AsRef<FsPath>) -> Result<Self, GfxError> {
        let bytes = std::fs::read(path).map_err(|e| GfxError::Io(e.to_string()))?;
        Self::from_png(&bytes)
    }

    /// Compares two images of equal size. Pixels whose largest channel
    /// difference is above `threshold` are counted as differing.
    ///
    /// Returns `None` if the sizes differ.
    pub fn compare(&self, other: &RgbaImage, threshold: u8) -> Option<ImageDiff> {
        if self.width != other.width || self.height != other.height {
            return None;
        }
        let mut max = 0u8;
        let mut differing = 0u64;
        for (a, b) in self
            .data
            .as_chunks::<4>()
            .0
            .iter()
            .zip(other.data.as_chunks::<4>().0)
        {
            let d = a
                .iter()
                .zip(b)
                .map(|(x, y)| x.abs_diff(*y))
                .max()
                .unwrap_or(0);
            max = max.max(d);
            if d > threshold {
                differing += 1;
            }
        }
        Some(ImageDiff {
            max_channel_diff: max,
            differing_pixels: differing,
            total_pixels: u64::from(self.width) * u64::from(self.height),
        })
    }
}
