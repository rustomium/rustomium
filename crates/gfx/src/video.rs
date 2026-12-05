//! Video frames for [`DisplayItem::Video`](crate::DisplayItem::Video)
//! items (docs/design-media.md §5.3).
//!
//! A display list names a video player; the compositor asks a
//! [`VideoFrames`] provider (the browser's frame store) for that player's
//! current frame at present time, so a playing video needs no new display
//! list per frame. Frames are YUV 4:2:0 ([`YuvFormat`]) with their
//! YUV → RGB conversion ([`YuvToRgb`]) already worked out by the provider
//! (this crate knows nothing about colour spaces or the media crate).
//!
//! The GPU renderers convert frames in a shader into a texture that Vello
//! samples through `Renderer::override_image`; the CPU renderer (and the
//! GPU renderers when a frame cannot go through Vello's image atlas)
//! converts them with [`VideoFrame::to_rgba`] and draws a normal image.

use std::collections::HashMap;
use std::fmt;
use std::sync::Arc;

use crate::GfxError;
use crate::image::{Image, RgbaImage};
use crate::transfer::MAX_VIDEO_SIDE;

/// How a frame's samples are laid out (all 4:2:0, chroma planes half the
/// size of the luma plane, rounded up).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum YuvFormat {
    /// 8-bit Y, U and V planes.
    I420,
    /// 8-bit Y plane and an interleaved UV plane.
    Nv12,
    /// 10-bit samples in the low bits of 16-bit little-endian words; Y, U
    /// and V planes.
    I420P10,
    /// 10-bit samples in the high bits of 16-bit little-endian words; Y
    /// and interleaved UV planes.
    P010,
}

impl YuvFormat {
    /// Number of planes.
    pub fn planes(self) -> usize {
        match self {
            YuvFormat::I420 | YuvFormat::I420P10 => 3,
            YuvFormat::Nv12 | YuvFormat::P010 => 2,
        }
    }

    /// Whether samples take 16-bit words (10-bit formats).
    pub fn is_wide(self) -> bool {
        matches!(self, YuvFormat::I420P10 | YuvFormat::P010)
    }

    /// Whether U and V are interleaved in one plane.
    pub fn is_interleaved(self) -> bool {
        self.planes() == 2
    }

    /// Largest sample value (255 or 1023).
    pub fn max_sample(self) -> u32 {
        if self.is_wide() { 1023 } else { 255 }
    }

    /// `(shift, mask)` extracting a sample from its word.
    pub(crate) fn unpack(self) -> (u32, u32) {
        match self {
            YuvFormat::I420 | YuvFormat::Nv12 => (0, 0xff),
            YuvFormat::I420P10 => (0, 0x3ff),
            YuvFormat::P010 => (6, 0x3ff),
        }
    }

    /// Texels (samples, or sample pairs for an interleaved plane) per row
    /// and rows of plane `p` of a `width` × `height` frame.
    pub fn plane_texels(self, p: usize, width: u32, height: u32) -> (u32, u32) {
        if p == 0 {
            (width, height)
        } else {
            (width.div_ceil(2), height.div_ceil(2))
        }
    }

    /// Bytes per texel of plane `p`.
    pub fn texel_bytes(self, p: usize) -> usize {
        let sample = if self.is_wide() { 2 } else { 1 };
        if p > 0 && self.is_interleaved() {
            sample * 2
        } else {
            sample
        }
    }
}

/// The conversion of a frame's samples to RGB: `rgb = matrix · (yuv −
/// offset)` with samples normalized to 0–1 (divided by
/// [`YuvFormat::max_sample`]); results are clipped to 0–1 (SDR). The same
/// numbers as `rustomium_media::ring::convert::coefficients`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct YuvToRgb {
    /// Row-major YUV → RGB matrix (range scaling included).
    pub matrix: [[f32; 3]; 3],
    /// Subtracted from the normalized (Y, U, V) first.
    pub offset: [f32; 3],
}

impl YuvToRgb {
    /// Full-range BT.709 (a convenient default for tests).
    pub const BT709_FULL: YuvToRgb = YuvToRgb {
        matrix: [
            [1.0, 0.0, 1.5748],
            [1.0, -0.187_324_27, -0.468_124_3],
            [1.0, 1.8556, 0.0],
        ],
        offset: [0.0, 128.0 / 255.0, 128.0 / 255.0],
    };
}

/// Where a plane starts in a frame's data and its row pitch, in bytes.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub struct YuvPlane {
    /// Byte offset of the first row.
    pub offset: usize,
    /// Bytes from one row to the next.
    pub stride: usize,
}

/// One decoded frame of a player, validated (see [`VideoFrame::new`]).
#[derive(Clone)]
pub struct VideoFrame {
    id: u64,
    width: u32,
    height: u32,
    format: YuvFormat,
    color: YuvToRgb,
    planes: [YuvPlane; 3],
    data: Vec<u8>,
}

impl fmt::Debug for VideoFrame {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("VideoFrame")
            .field("id", &self.id)
            .field("width", &self.width)
            .field("height", &self.height)
            .field("format", &self.format)
            .finish_non_exhaustive()
    }
}

impl VideoFrame {
    /// A frame whose planes lie in `data`. `id` must change whenever the
    /// picture of a player changes (renderers cache conversions by it).
    /// Fails if the size is outside 1–[`MAX_VIDEO_SIDE`], a stride is
    /// shorter than a row (or not a whole number of 16-bit words for
    /// 10-bit formats), or a plane does not fit in `data`.
    pub fn new(
        id: u64,
        (width, height): (u32, u32),
        format: YuvFormat,
        color: YuvToRgb,
        planes: &[YuvPlane],
        data: Vec<u8>,
    ) -> Result<VideoFrame, GfxError> {
        let bad = |what: &str| Err(GfxError::Gpu(format!("invalid video frame: {what}")));
        if !(1..=MAX_VIDEO_SIDE).contains(&width) || !(1..=MAX_VIDEO_SIDE).contains(&height) {
            return bad("size");
        }
        if planes.len() < format.planes() {
            return bad("missing planes");
        }
        let finite = color.matrix.iter().flatten().all(|v| v.is_finite())
            && color.offset.iter().all(|v| v.is_finite());
        if !finite {
            return bad("colour conversion");
        }
        let mut kept = [YuvPlane::default(); 3];
        for (p, plane) in planes.iter().enumerate().take(format.planes()) {
            let (texels, rows) = format.plane_texels(p, width, height);
            let row = texels as usize * format.texel_bytes(p);
            if plane.stride < row {
                return bad("stride");
            }
            if format.is_wide() && (plane.stride % 2 != 0 || plane.offset % 2 != 0) {
                return bad("unaligned 16-bit plane");
            }
            let end = plane
                .stride
                .checked_mul(rows as usize - 1)
                .and_then(|v| v.checked_add(row))
                .and_then(|v| v.checked_add(plane.offset));
            if end.is_none_or(|end| end > data.len()) {
                return bad("plane outside the data");
            }
            kept[p] = *plane;
        }
        Ok(VideoFrame {
            id,
            width,
            height,
            format,
            color,
            planes: kept,
            data,
        })
    }

    /// The frame's identity (see [`VideoFrame::new`]).
    pub fn id(&self) -> u64 {
        self.id
    }

    /// Width in pixels.
    pub fn width(&self) -> u32 {
        self.width
    }

    /// Height in pixels.
    pub fn height(&self) -> u32 {
        self.height
    }

    /// Sample layout.
    pub fn format(&self) -> YuvFormat {
        self.format
    }

    /// YUV → RGB conversion.
    pub fn color(&self) -> YuvToRgb {
        self.color
    }

    /// Plane `p`'s placement in [`VideoFrame::data`].
    pub fn plane(&self, p: usize) -> YuvPlane {
        self.planes[p.min(2)]
    }

    /// The bytes the planes lie in.
    pub fn data(&self) -> &[u8] {
        &self.data
    }

    /// Converts to non-premultiplied RGBA, keeping every `step`-th pixel
    /// in both directions (`step` ≥ 1; point sampling; chroma is not
    /// interpolated). Uses a few threads for large frames.
    pub fn to_rgba(&self, step: u32) -> RgbaImage {
        let step = step.max(1);
        let (w, h) = (self.width.div_ceil(step), self.height.div_ceil(step));
        let mut out = vec![0u8; w as usize * h as usize * 4];
        let fixed = Fixed::new(self.color, self.format.max_sample());
        let row_bytes = w as usize * 4;
        let threads = if u64::from(w) * u64::from(h) >= 256 * 1024 {
            std::thread::available_parallelism().map_or(1, |n| n.get().min(8))
        } else {
            1
        };
        let rows_per = (h as usize).div_ceil(threads).max(1);
        let work = |first: usize, chunk: &mut [u8]| match self.format {
            YuvFormat::I420 => self.convert::<false, false>(&fixed, step, first, chunk, row_bytes),
            YuvFormat::Nv12 => self.convert::<false, true>(&fixed, step, first, chunk, row_bytes),
            YuvFormat::I420P10 => {
                self.convert::<true, false>(&fixed, step, first, chunk, row_bytes)
            }
            YuvFormat::P010 => self.convert::<true, true>(&fixed, step, first, chunk, row_bytes),
        };
        if threads <= 1 {
            work(0, &mut out);
        } else {
            std::thread::scope(|s| {
                for (i, chunk) in out.chunks_mut(rows_per * row_bytes).enumerate() {
                    let work = &work;
                    s.spawn(move || work(i * rows_per, chunk));
                }
            });
        }
        RgbaImage {
            width: w,
            height: h,
            data: out,
        }
    }

    /// Converts output rows `first..` into `out` (whole rows of
    /// `row_bytes`).
    fn convert<const WIDE: bool, const INTERLEAVED: bool>(
        &self,
        fixed: &Fixed,
        step: u32,
        first: usize,
        out: &mut [u8],
        row_bytes: usize,
    ) {
        let (shift, mask) = self.format.unpack();
        let sample = |row: &[u8], i: usize| -> i32 {
            let v = if WIDE {
                u32::from(u16::from_le_bytes([row[i * 2], row[i * 2 + 1]]))
            } else {
                u32::from(row[i])
            };
            ((v >> shift) & mask) as i32
        };
        let step = step as usize;
        let (w, h) = (self.width as usize, self.height as usize);
        let data = &self.data[..];
        let p = self.planes;
        for (r, out_row) in out.chunks_exact_mut(row_bytes).enumerate() {
            let y = ((first + r) * step).min(h - 1);
            let cy = y / 2;
            let yr = &data[p[0].offset + y * p[0].stride..];
            let ur = &data[p[1].offset + cy * p[1].stride..];
            let vr = if INTERLEAVED {
                ur
            } else {
                &data[p[2].offset + cy * p[2].stride..]
            };
            for (o, px) in out_row.as_chunks_mut::<4>().0.iter_mut().enumerate() {
                let x = (o * step).min(w - 1);
                let cx = x / 2;
                let yy = sample(yr, x);
                let (u, v) = if INTERLEAVED {
                    (sample(ur, cx * 2), sample(vr, cx * 2 + 1))
                } else {
                    (sample(ur, cx), sample(vr, cx))
                };
                for ((out, c), bias) in px.iter_mut().zip(&fixed.c).zip(&fixed.bias) {
                    let value = (c[0] * yy + c[1] * u + c[2] * v + bias) >> 14;
                    *out = value.clamp(0, 255) as u8;
                }
                px[3] = 255;
            }
        }
    }
}

/// [`YuvToRgb`] in 2.14 fixed point for integer samples up to `max`:
/// `rgb8 = (c · s + bias) >> 14`. Coefficients are clamped so that no sum
/// can overflow (real ones are below 3).
struct Fixed {
    c: [[i32; 3]; 3],
    bias: [i32; 3],
}

impl Fixed {
    fn new(color: YuvToRgb, max: u32) -> Fixed {
        let one = 16384.0f64;
        let k = 255.0 * one / f64::from(max);
        let mut c = [[0i32; 3]; 3];
        let mut bias = [0i32; 3];
        for ((row, out), b) in color.matrix.iter().zip(&mut c).zip(&mut bias) {
            let mut off = 0.0f64;
            for ((m, o), offset) in row.iter().zip(out.iter_mut()).zip(&color.offset) {
                let m = f64::from(*m).clamp(-8.0, 8.0);
                *o = (m * k).round() as i32;
                off += m * f64::from(*offset).clamp(-4.0, 4.0);
            }
            *b = (-255.0 * one * off + one / 2.0).round() as i32;
        }
        Fixed { c, bias }
    }
}

/// Gives the compositor each player's current frame.
pub trait VideoFrames {
    /// The frame `player` shows now (`None`: nothing yet, or the player is
    /// gone; the item then draws nothing).
    fn frame(&self, player: u64) -> Option<Arc<VideoFrame>>;

    /// The WebGL surface `key` shows (keys with [`GL_SURFACE_BIT`] set name
    /// WebGL surfaces instead of players; see `docs/design-webgl.md`).
    #[cfg(feature = "gpu")]
    fn gl_surface(&self, _key: u64) -> Option<GlSurface> {
        None
    }

    /// An image `key` shows when it has no [`VideoFrame`]: what the CPU
    /// renderer draws for WebGL surfaces (read back from the GPU by the
    /// embedder, as it cannot sample their textures).
    fn image(&self, _key: u64) -> Option<Image> {
        None
    }
}

/// `Video` items whose key has this bit name a WebGL surface: a texture
/// the GL service presents into, drawn through an image override like a
/// video frame (no YUV conversion).
pub const GL_SURFACE_BIT: u64 = 1 << 63;

/// A presented WebGL image (see [`VideoFrames::gl_surface`]).
#[cfg(feature = "gpu")]
#[derive(Debug, Clone)]
pub struct GlSurface {
    /// `Rgba8Unorm`, premultiplied, top row first, on the compositor's
    /// device.
    pub texture: wgpu::Texture,
    /// Changes with every present.
    pub generation: u64,
    pub width: u32,
    pub height: u32,
}

/// No video at all (every `Video` item draws nothing).
#[derive(Debug, Clone, Copy, Default)]
pub struct NoVideo;

impl VideoFrames for NoVideo {
    fn frame(&self, _: u64) -> Option<Arc<VideoFrame>> {
        None
    }
}

impl VideoFrames for HashMap<u64, Arc<VideoFrame>> {
    fn frame(&self, player: u64) -> Option<Arc<VideoFrame>> {
        self.get(&player).cloned()
    }
}

/// Images by key (see [`VideoFrames::image`]): WebGL surfaces read back
/// for a CPU render.
impl VideoFrames for HashMap<u64, Image> {
    fn frame(&self, _: u64) -> Option<Arc<VideoFrame>> {
        None
    }
    fn image(&self, key: u64) -> Option<Image> {
        self.get(&key).cloned()
    }
}

impl<T: VideoFrames + ?Sized> VideoFrames for &T {
    fn frame(&self, player: u64) -> Option<Arc<VideoFrame>> {
        (**self).frame(player)
    }
    #[cfg(feature = "gpu")]
    fn gl_surface(&self, key: u64) -> Option<GlSurface> {
        (**self).gl_surface(key)
    }
    fn image(&self, key: u64) -> Option<Image> {
        (**self).image(key)
    }
}

/// An image of `width` × `height` with no pixels: what a GPU renderer
/// draws for a video, its pixels supplied by `override_image`. Never
/// drawn without its override (Vello would panic reading it).
#[cfg(feature = "gpu")]
pub(crate) fn placeholder(width: u32, height: u32) -> Image {
    placeholder_with(width, height, false)
}

/// [`placeholder`] for premultiplied pixels (WebGL surfaces).
#[cfg(feature = "gpu")]
pub(crate) fn placeholder_with(width: u32, height: u32, premultiplied: bool) -> Image {
    use vello::peniko::{self, ImageAlphaType, ImageData, ImageFormat};
    Image {
        data: ImageData {
            data: peniko::Blob::new(Arc::new([0u8; 0])),
            format: ImageFormat::Rgba8,
            alpha_type: if premultiplied {
                ImageAlphaType::AlphaPremultiplied
            } else {
                ImageAlphaType::Alpha
            },
            width,
            height,
        },
    }
}

/// Frames converted on the CPU, one per player, reused while the frame is
/// unchanged.
#[derive(Debug, Default)]
pub(crate) struct CpuVideos {
    /// Player → (frame id, step, image, render it was last used in).
    images: HashMap<u64, (u64, u32, Image, u64)>,
    renders: u64,
}

impl CpuVideos {
    /// Starts a render (entries unused by the previous one are dropped).
    pub(crate) fn begin(&mut self) {
        let last = self.renders;
        self.images.retain(|_, e| e.3 >= last);
        self.renders += 1;
    }

    /// `player`'s frame as an image, at most `max_pixels` pixels (shrunk
    /// by an integer factor).
    pub(crate) fn image(
        &mut self,
        player: u64,
        frame: &VideoFrame,
        max_pixels: u64,
    ) -> Option<Image> {
        let pixels =
            |s: u32| u64::from(frame.width.div_ceil(s)) * u64::from(frame.height.div_ceil(s));
        let mut step = 1u32;
        while pixels(step) > max_pixels {
            step += 1;
            if step > frame.width.max(frame.height) {
                return None;
            }
        }
        let renders = self.renders;
        if let Some(e) = self.images.get_mut(&player)
            && e.0 == frame.id
            && e.1 == step
        {
            e.3 = renders;
            return Some(e.2.clone());
        }
        let image = Image::from_rgba(frame.to_rgba(step));
        self.images
            .insert(player, (frame.id, step, image.clone(), renders));
        Some(image)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A `w` × `h` frame of one colour.
    pub(crate) fn solid(
        format: YuvFormat,
        (w, h): (u32, u32),
        (y, u, v): (u16, u16, u16),
    ) -> VideoFrame {
        let mut data = Vec::new();
        let mut planes = Vec::new();
        for p in 0..format.planes() {
            let (texels, rows) = format.plane_texels(p, w, h);
            // Padded rows, as decoders leave them.
            let stride = texels as usize * format.texel_bytes(p) + 6;
            planes.push(YuvPlane {
                offset: data.len(),
                stride,
            });
            for _ in 0..rows {
                let mut row = Vec::new();
                for _ in 0..texels {
                    let values: &[u16] = match (p, format.is_interleaved()) {
                        (0, _) => &[y],
                        (_, true) => &[u, v],
                        (1, false) => &[u],
                        _ => &[v],
                    };
                    for &s in values {
                        if format.is_wide() {
                            let s = if format == YuvFormat::P010 { s << 6 } else { s };
                            row.extend_from_slice(&s.to_le_bytes());
                        } else {
                            row.push(s as u8);
                        }
                    }
                }
                row.resize(stride, 0xee);
                data.extend_from_slice(&row);
            }
        }
        let bits = if format.is_wide() { 10 } else { 8 };
        VideoFrame::new(1, (w, h), format, limited_709(bits), &planes, data).unwrap()
    }

    /// Limited-range BT.709 (what `coefficients` gives).
    pub(crate) fn limited_709(bits: u32) -> YuvToRgb {
        let max = ((1u32 << bits) - 1) as f32;
        let unit = (max + 1.0) / 256.0;
        let (ys, cs) = (max / (219.0 * unit), max / (224.0 * unit));
        YuvToRgb {
            matrix: [
                [ys, 0.0, 1.5748 * cs],
                [ys, -0.187_324_27 * cs, -0.468_124_3 * cs],
                [ys, 1.8556 * cs, 0.0],
            ],
            offset: [16.0 * unit / max, 128.0 * unit / max, 128.0 * unit / max],
        }
    }

    #[test]
    fn converts_every_format() {
        for format in [
            YuvFormat::I420,
            YuvFormat::Nv12,
            YuvFormat::I420P10,
            YuvFormat::P010,
        ] {
            let k = if format.is_wide() { 4 } else { 1 };
            let black = solid(format, (5, 3), (16 * k, 128 * k, 128 * k));
            let white = solid(format, (5, 3), (235 * k, 128 * k, 128 * k));
            let red = solid(format, (5, 3), (63 * k, 102 * k, 240 * k));
            assert_eq!(black.to_rgba(1).pixel(4, 2), [0, 0, 0, 255], "{format:?}");
            assert_eq!(white.to_rgba(1).pixel(0, 0), [255, 255, 255, 255]);
            let r = red.to_rgba(1).pixel(2, 1);
            assert!(r[0] > 250 && r[1] < 5 && r[2] < 5, "{format:?} {r:?}");
            let half = white.to_rgba(2);
            assert_eq!((half.width, half.height), (3, 2));
        }
    }

    #[test]
    fn invalid_frames_are_refused() {
        let ok = solid(YuvFormat::I420, (4, 4), (0, 0, 0));
        let planes = [ok.plane(0), ok.plane(1), ok.plane(2)];
        let data: Vec<u8> = ok.data().to_vec();
        let make = |size: (u32, u32), planes: &[YuvPlane], data: &[u8]| {
            VideoFrame::new(
                1,
                size,
                YuvFormat::I420,
                limited_709(8),
                planes,
                data.to_vec(),
            )
        };
        assert!(make((4, 4), &planes, &data).is_ok());
        assert!(make((0, 4), &planes, &data).is_err());
        assert!(make((MAX_VIDEO_SIDE + 1, 4), &planes, &data).is_err());
        assert!(make((4, 4), &planes[..2], &data).is_err());
        // The last row's padding may be missing, not its samples.
        assert!(make((4, 4), &planes, &data[..data.len() - 6]).is_ok());
        assert!(make((4, 4), &planes, &data[..data.len() - 7]).is_err());
        let mut short = planes;
        short[0].stride = 3;
        assert!(make((4, 4), &short, &data).is_err());
        let mut far = planes;
        far[2].offset = usize::MAX - 2;
        assert!(make((4, 4), &far, &data).is_err());
    }

    #[test]
    fn large_frames_convert_on_threads_identically() {
        let f = solid(YuvFormat::Nv12, (1280, 720), (81, 90, 240));
        let a = f.to_rgba(1);
        assert_eq!((a.width, a.height), (1280, 720));
        let first = a.pixel(0, 0);
        assert!(a.data.as_chunks::<4>().0.iter().all(|p| *p == first));
    }
}
