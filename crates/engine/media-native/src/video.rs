//! Decoded video pictures shared by the bundled video decoders ([`crate::vpx`]
//! for VP8/VP9, [`crate::av1`] for AV1).
//!
//! A [`Picture`] is always a copy: it owns its samples and never borrows
//! decoder memory, so it can outlive the decoder and cross threads. Before
//! anything is copied, everything a decoder hands back (sizes, bit depth,
//! plane pointers, strides) is checked; a decoder that reports something
//! inconsistent produces a [`VideoError::Decode`], never undefined behaviour.

use std::fmt;

/// Largest width or height accepted from a decoder (both libvpx and rav1d
/// are also configured to refuse larger frames).
pub const MAX_DIMENSION: u32 = 8192;

/// Chroma subsampling of a picture.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Chroma {
    /// 4:2:0: chroma planes have half the width and half the height
    /// (rounded up).
    Cs420,
    /// 4:2:2: chroma planes have half the width (rounded up), full height.
    Cs422,
    /// 4:4:4: chroma planes as large as the luma plane.
    Cs444,
    /// Luma only (AV1 monochrome); `planes[1]` and `planes[2]` are empty.
    Mono,
}

impl Chroma {
    /// log2 of the horizontal and vertical chroma subsampling.
    pub fn shifts(self) -> (u32, u32) {
        match self {
            Chroma::Cs420 => (1, 1),
            Chroma::Cs422 => (1, 0),
            Chroma::Cs444 | Chroma::Mono => (0, 0),
        }
    }
}

/// Colour description as ISO/IEC 23091-2 (CICP) code points, as signalled
/// in the bitstream (2 = unspecified).
///
/// AV1 sequence headers carry all three; VP9 signals only a colour space,
/// which gives the matrix (its primaries and transfer stay 2 and come from
/// the container, e.g. WebM's `Colour` element); VP8 is always BT.601.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Cicp {
    /// Colour primaries (1 = BT.709, 9 = BT.2020, ...).
    pub primaries: u8,
    /// Transfer characteristics (1 = BT.709, 16 = PQ, 18 = HLG, ...).
    pub transfer: u8,
    /// Matrix coefficients (0 = identity/GBR, 1 = BT.709, 6 = BT.601,
    /// 9 = BT.2020 non-constant luminance, ...).
    pub matrix: u8,
    /// Full-range samples (otherwise studio/limited range).
    pub full_range: bool,
}

impl Cicp {
    /// Nothing signalled.
    pub const UNSPECIFIED: Cicp = Cicp {
        primaries: 2,
        transfer: 2,
        matrix: 2,
        full_range: false,
    };
}

/// A decoded picture copied out of the decoder: the planes (Y, U, V; for
/// matrix 0 they are G, B, R) are tightly packed one after another in
/// `data` (stride = row bytes); samples are `u8` for `bit_depth` 8,
/// little-endian `u16` otherwise.
#[derive(Clone, PartialEq, Eq)]
pub struct Picture {
    /// Width of the luma plane in samples (the display width).
    pub width: u32,
    /// Height of the luma plane in rows (the display height).
    pub height: u32,
    /// 8, 10 or 12.
    pub bit_depth: u8,
    /// Chroma subsampling.
    pub chroma: Chroma,
    /// The `pts` passed to the decode call that produced this picture.
    pub pts: i64,
    /// All planes.
    pub data: Vec<u8>,
    /// `(offset, stride)` of the Y, U and V planes in `data`, in bytes.
    /// For [`Chroma::Mono`], the U and V entries are `(data.len(), 0)`.
    pub planes: [(usize, usize); 3],
    /// Colour description.
    pub cicp: Cicp,
}

impl Picture {
    /// Bytes per sample: 1 for 8-bit pictures, 2 otherwise.
    pub fn bytes_per_sample(&self) -> usize {
        if self.bit_depth > 8 { 2 } else { 1 }
    }

    /// Width and height of plane `i` (0 = luma) in samples.
    pub fn plane_size(&self, i: usize) -> (u32, u32) {
        plane_size(self.width, self.height, self.chroma, i)
    }

    /// The bytes of plane `i` (0 = luma, 1 = U, 2 = V).
    pub fn plane(&self, i: usize) -> &[u8] {
        let (offset, stride) = self.planes[i];
        let (_, rows) = self.plane_size(i);
        &self.data[offset..offset + stride * rows as usize]
    }
}

impl fmt::Debug for Picture {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Picture")
            .field("width", &self.width)
            .field("height", &self.height)
            .field("bit_depth", &self.bit_depth)
            .field("chroma", &self.chroma)
            .field("pts", &self.pts)
            .field("bytes", &self.data.len())
            .field("planes", &self.planes)
            .field("cicp", &self.cicp)
            .finish()
    }
}

/// Why a video decoder could not be created or a frame not decoded.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VideoError {
    /// The decoder could not be created.
    Init(String),
    /// The data is corrupt or unsupported, or the decoder failed.
    Decode(String),
    /// An encoder could not be created or failed (WebRTC v3).
    Encode(String),
}

impl VideoError {
    /// An encoder error.
    pub fn new(msg: impl Into<String>) -> VideoError {
        VideoError::Encode(msg.into())
    }
}

impl fmt::Display for VideoError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            VideoError::Init(m) => write!(f, "cannot create the video decoder: {m}"),
            VideoError::Decode(m) => write!(f, "video decode error: {m}"),
            VideoError::Encode(m) => write!(f, "video encoder error: {m}"),
        }
    }
}

impl std::error::Error for VideoError {}

pub(crate) fn plane_size(width: u32, height: u32, chroma: Chroma, i: usize) -> (u32, u32) {
    if i == 0 {
        return (width, height);
    }
    if chroma == Chroma::Mono {
        return (0, 0);
    }
    let (sx, sy) = chroma.shifts();
    (
        (width + (1 << sx) - 1) >> sx,
        (height + (1 << sy) - 1) >> sy,
    )
}

/// One plane as a decoder returned it.
#[derive(Clone, Copy)]
pub(crate) struct RawPlane {
    pub ptr: *const u8,
    /// Bytes between rows (may be negative in C APIs; refused here).
    pub stride: isize,
}

/// A picture as a decoder returned it, before validation.
pub(crate) struct RawPicture {
    pub width: u32,
    pub height: u32,
    pub bit_depth: u32,
    /// Whether samples are stored as 16-bit (may be true for 8-bit content).
    pub high: bool,
    pub chroma: Chroma,
    pub planes: [RawPlane; 3],
    pub pts: i64,
    pub cicp: Cicp,
}

fn bad(msg: &str) -> VideoError {
    VideoError::Decode(format!("decoder returned an invalid picture ({msg})"))
}

/// Checks `raw` and copies its planes into a new [`Picture`].
///
/// # Safety
///
/// For every plane the picture has (all three, or only the luma plane for
/// [`Chroma::Mono`]), `ptr` must point at `rows` rows of `stride` bytes each
/// (the last row needs only its row bytes), where `rows` is the plane's height
/// for `raw.width`, `raw.height` and `raw.chroma`, and a row has
/// `width * (if high { 2 } else { 1 })` bytes, as long as those values pass
/// this function's checks (it returns an error before reading otherwise).
/// The memory must stay valid and unchanged during the call.
pub(crate) unsafe fn copy_picture(raw: &RawPicture) -> Result<Picture, VideoError> {
    if raw.width == 0 || raw.height == 0 {
        return Err(bad("empty"));
    }
    if raw.width > MAX_DIMENSION || raw.height > MAX_DIMENSION {
        return Err(bad("too large"));
    }
    if !matches!(raw.bit_depth, 8 | 10 | 12) || (raw.bit_depth > 8 && !raw.high) {
        return Err(bad("bit depth"));
    }
    let in_bps = if raw.high { 2 } else { 1 };
    let out_bps = if raw.bit_depth > 8 { 2 } else { 1 };
    let count = if raw.chroma == Chroma::Mono { 1 } else { 3 };

    // Validate everything first.
    let mut total = 0usize;
    let mut geometry = [(0usize, 0usize, 0usize); 3]; // (row samples, rows, stride)
    for (i, plane) in raw.planes.iter().enumerate().take(count) {
        let (w, h) = plane_size(raw.width, raw.height, raw.chroma, i);
        let (w, h) = (w as usize, h as usize);
        if plane.ptr.is_null() {
            return Err(bad("missing plane"));
        }
        let stride = usize::try_from(plane.stride).map_err(|_| bad("negative stride"))?;
        if stride < w * in_bps {
            return Err(bad("stride shorter than a row"));
        }
        geometry[i] = (w, h, stride);
        total += w * h * out_bps;
    }

    let mut data = Vec::with_capacity(total);
    let mut planes = [(0usize, 0usize); 3];
    for i in 0..3 {
        if i >= count {
            planes[i] = (total, 0);
            continue;
        }
        let (w, h, stride) = geometry[i];
        planes[i] = (data.len(), w * out_bps);
        for row in 0..h {
            // SAFETY: the caller guarantees `h` rows of `stride` bytes (the
            // last one at least `w * in_bps` bytes) at `ptr`; `row < h` and
            // `stride >= w * in_bps` were checked above, so the slice lies in
            // that memory, which stays valid and unchanged during the call.
            let src = unsafe {
                std::slice::from_raw_parts(raw.planes[i].ptr.add(row * stride), w * in_bps)
            };
            if in_bps == out_bps {
                data.extend_from_slice(src);
            } else {
                // 8-bit content in 16-bit storage: keep the low bytes.
                data.extend(src.as_chunks::<2>().0.iter().map(|s| s[0]));
            }
        }
    }
    debug_assert_eq!(data.len(), total);
    Ok(Picture {
        width: raw.width,
        height: raw.height,
        bit_depth: raw.bit_depth as u8,
        chroma: raw.chroma,
        pts: raw.pts,
        data,
        planes,
        cicp: raw.cicp,
    })
}

/// Converts a C string from a decoder to a bounded `String`.
///
/// # Safety
///
/// `p` must be null or point at a NUL-terminated string that stays valid
/// during the call.
pub(crate) unsafe fn c_message(p: *const std::ffi::c_char) -> Option<String> {
    if p.is_null() {
        return None;
    }
    // SAFETY: non-null and NUL-terminated per the caller.
    let s = unsafe { std::ffi::CStr::from_ptr(p) };
    let mut s = s.to_string_lossy().into_owned();
    if s.len() > 256 {
        let mut end = 256;
        while !s.is_char_boundary(end) {
            end -= 1;
        }
        s.truncate(end);
    }
    Some(s)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn raw(buf: &[u8], w: u32, h: u32, stride: isize) -> RawPicture {
        let p = RawPlane {
            ptr: buf.as_ptr(),
            stride,
        };
        RawPicture {
            width: w,
            height: h,
            bit_depth: 8,
            high: false,
            chroma: Chroma::Cs420,
            planes: [p; 3],
            pts: 7,
            cicp: Cicp::UNSPECIFIED,
        }
    }

    #[test]
    fn copies_and_packs_planes() {
        let buf: Vec<u8> = (0..64).collect();
        // SAFETY: 3x3 luma rows of stride 8 and 2x2 chroma rows fit in 64 bytes.
        let pic = unsafe { copy_picture(&raw(&buf, 3, 3, 8)) }.unwrap();
        assert_eq!(pic.planes, [(0, 3), (9, 2), (13, 2)]);
        assert_eq!(pic.plane(0), &[0, 1, 2, 8, 9, 10, 16, 17, 18]);
        assert_eq!(pic.plane(1), &[0, 1, 8, 9]);
        assert_eq!(pic.data.len(), 17);
        assert_eq!(pic.pts, 7);
    }

    #[test]
    fn refuses_inconsistent_pictures() {
        let buf = [0u8; 64];
        for r in [
            raw(&buf, 3, 3, 2),     // stride < row
            raw(&buf, 3, 3, -8),    // negative stride
            raw(&buf, 0, 3, 8),     // empty
            raw(&buf, 9000, 3, 8),  // too wide
            raw(&buf, 3, 10000, 8), // too tall
        ] {
            // SAFETY: every case is refused before any read.
            assert!(unsafe { copy_picture(&r) }.is_err());
        }
        let mut r = raw(&buf, 3, 3, 8);
        r.planes[2].ptr = std::ptr::null();
        // SAFETY: refused before any read.
        assert!(unsafe { copy_picture(&r) }.is_err());
        let mut r = raw(&buf, 3, 3, 8);
        r.bit_depth = 10;
        // SAFETY: refused (10-bit needs 16-bit storage) before any read.
        assert!(unsafe { copy_picture(&r) }.is_err());
    }
}
