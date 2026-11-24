//! The video frame ring: decoded YUV frames from a media process to the
//! browser's compositor (docs/design-media.md §5.3).
//!
//! The ring has a 64-byte header (magic `VID1`, version, slot count, slot
//! data size) and a few slots, each a 128-byte slot header followed by the
//! frame's planes. A slot is guarded by a sequence counter (a seqlock):
//! the writer makes it odd, writes the header and planes, then makes it
//! even again; the reader copies the header and planes out and accepts
//! them only if the counter was even and unchanged across the copy. The
//! writer fills slots round robin, so the reader can always find the
//! newest complete frame; frames it never picked up were dropped (the
//! compositor counts them for `getVideoPlaybackQuality()`).
//!
//! Slot header (little-endian): sequence `u64` @0, frame number `u64` @8,
//! pts in µs `i64` @16, duration in µs `u32` @24, width @28, height @32,
//! pixel format `u8` @36, matrix @37, range @38, transfer @39, primaries
//! @40, three planes of (offset `u32`, stride `u32`) @44, bytes used
//! `u32` @68.
//!
//! [`FrameInfo::parse`] validates a copied-out slot header completely
//! (sizes, plane bounds, enumerations) before anything uses it.

use std::io;
use std::sync::atomic::{Ordering, fence};

use rustomium_ipc::os::SharedMemory;
use serde::{Deserialize, Serialize};

use super::{RingError, put_u32, put_u64, u32_at, u64_at};

/// `VID1`.
pub const MAGIC: u32 = u32::from_le_bytes(*b"VID1");
/// The layout version.
pub const VERSION: u32 = 1;
/// Bytes of the ring header.
pub const HEADER_SIZE: usize = 64;
/// Bytes of each slot header.
pub const SLOT_HEADER_SIZE: usize = 128;
/// Largest frame width or height (what the decoders allow).
pub const MAX_SIDE: u32 = 8192;
/// Fewest and most slots.
pub const SLOTS: std::ops::RangeInclusive<u32> = 2..=8;

const SEQ_AT: usize = 0;
const FRAME_AT: usize = 8;
const PTS_AT: usize = 16;
const DURATION_AT: usize = 24;
const WIDTH_AT: usize = 28;
const HEIGHT_AT: usize = 32;
const FORMAT_AT: usize = 36;
const MATRIX_AT: usize = 37;
const RANGE_AT: usize = 38;
const TRANSFER_AT: usize = 39;
const PRIMARIES_AT: usize = 40;
const PLANES_AT: usize = 44;
const DATA_LEN_AT: usize = 68;

/// How a frame's samples are laid out. All are 4:2:0.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum PixelFormat {
    /// 8-bit Y, U, V planes.
    I420,
    /// 8-bit Y plane and interleaved UV plane.
    Nv12,
    /// 10-bit samples in 16-bit little-endian words, Y, U, V planes.
    I420P10,
    /// 10-bit samples in the high bits of 16-bit words, Y and UV planes.
    P010,
}

impl PixelFormat {
    fn code(self) -> u8 {
        match self {
            PixelFormat::I420 => 1,
            PixelFormat::Nv12 => 2,
            PixelFormat::I420P10 => 3,
            PixelFormat::P010 => 4,
        }
    }

    fn from_code(code: u8) -> Option<PixelFormat> {
        Some(match code {
            1 => PixelFormat::I420,
            2 => PixelFormat::Nv12,
            3 => PixelFormat::I420P10,
            4 => PixelFormat::P010,
            _ => return None,
        })
    }

    /// Number of planes.
    pub fn planes(self) -> usize {
        match self {
            PixelFormat::I420 | PixelFormat::I420P10 => 3,
            PixelFormat::Nv12 | PixelFormat::P010 => 2,
        }
    }

    /// Bits per sample.
    pub fn bit_depth(self) -> u8 {
        match self {
            PixelFormat::I420 | PixelFormat::Nv12 => 8,
            PixelFormat::I420P10 | PixelFormat::P010 => 10,
        }
    }

    /// Bytes per row and rows of `plane` for a `width` × `height` frame.
    pub fn plane_size(self, plane: usize, width: u32, height: u32) -> (u64, u64) {
        let sample = if self.bit_depth() > 8 { 2 } else { 1 };
        let (w, h) = (u64::from(width), u64::from(height));
        let (cw, ch) = (w.div_ceil(2), h.div_ceil(2));
        match (plane, self.planes()) {
            (0, _) => (w * sample, h),
            // Interleaved UV.
            (1, 2) => (cw * 2 * sample, ch),
            _ => (cw * sample, ch),
        }
    }
}

/// YUV→RGB matrix coefficients.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[allow(missing_docs)]
pub enum Matrix {
    /// Not signalled: BT.601 below 720 lines, BT.709 above.
    #[default]
    Unspecified,
    Bt601,
    Bt709,
    Bt2020Ncl,
}

/// Sample range.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ColorRange {
    /// Video ("TV") range: 16–235 for 8-bit luma.
    #[default]
    Limited,
    /// Full ("PC") range.
    Full,
}

/// Transfer characteristics.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[allow(missing_docs)]
pub enum Transfer {
    #[default]
    Unspecified,
    Bt709,
    Srgb,
    /// SMPTE ST 2084 (HDR10); tone-mapped to SDR at first.
    Pq,
    /// Hybrid log-gamma.
    Hlg,
}

/// Colour primaries.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[allow(missing_docs)]
pub enum Primaries {
    #[default]
    Unspecified,
    Bt709,
    Bt601,
    Bt2020,
}

macro_rules! codes {
    ($t:ty: $($v:ident = $c:literal),*) => {
        impl $t {
            fn code(self) -> u8 {
                match self { $(<$t>::$v => $c),* }
            }
            fn from_code(code: u8) -> Option<$t> {
                match code { $($c => Some(<$t>::$v),)* _ => None }
            }
        }
    };
}
codes!(Matrix: Unspecified = 0, Bt601 = 1, Bt709 = 2, Bt2020Ncl = 3);
codes!(ColorRange: Limited = 0, Full = 1);
codes!(Transfer: Unspecified = 0, Bt709 = 1, Srgb = 2, Pq = 3, Hlg = 4);
codes!(Primaries: Unspecified = 0, Bt709 = 1, Bt601 = 2, Bt2020 = 3);

/// How to turn a frame's samples into colours.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ColorInfo {
    /// Matrix coefficients.
    pub matrix: Matrix,
    /// Sample range.
    pub range: ColorRange,
    /// Transfer function.
    pub transfer: Transfer,
    /// Primaries.
    pub primaries: Primaries,
}

/// Where a plane starts in the slot's data and its row pitch.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub struct Plane {
    /// Byte offset of the first row.
    pub offset: u32,
    /// Bytes from one row to the next.
    pub stride: u32,
}

/// A frame's description (a slot header).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct FrameInfo {
    /// Increasing frame number (per player).
    pub frame: u64,
    /// Presentation time, µs.
    pub pts_us: i64,
    /// Duration, µs.
    pub duration_us: u32,
    /// Width in pixels.
    pub width: u32,
    /// Height in pixels.
    pub height: u32,
    /// Sample layout.
    pub format: PixelFormat,
    /// Colour description.
    pub color: ColorInfo,
    /// Planes (only the first [`PixelFormat::planes`] are used).
    pub planes: [Plane; 3],
    /// Bytes of slot data the frame uses.
    pub data_len: u32,
}

/// Bytes a tightly packed frame needs (`None` if the size is out of range).
pub fn frame_bytes(width: u32, height: u32, format: PixelFormat) -> Option<usize> {
    if !(1..=MAX_SIDE).contains(&width) || !(1..=MAX_SIDE).contains(&height) {
        return None;
    }
    let total: u64 = (0..format.planes())
        .map(|p| {
            let (row, rows) = format.plane_size(p, width, height);
            row * rows
        })
        .sum();
    usize::try_from(total).ok()
}

impl FrameInfo {
    /// A tightly packed frame (planes back to back, stride = row bytes).
    pub fn packed(
        frame: u64,
        pts_us: i64,
        duration_us: u32,
        (width, height): (u32, u32),
        format: PixelFormat,
        color: ColorInfo,
    ) -> Result<FrameInfo, RingError> {
        let total = frame_bytes(width, height, format).ok_or(RingError::Field("size"))?;
        let mut planes = [Plane::default(); 3];
        let mut offset = 0u64;
        for (p, plane) in planes.iter_mut().enumerate().take(format.planes()) {
            let (row, rows) = format.plane_size(p, width, height);
            *plane = Plane {
                offset: u32::try_from(offset).map_err(|_| RingError::Field("size"))?,
                stride: u32::try_from(row).map_err(|_| RingError::Field("size"))?,
            };
            offset += row * rows;
        }
        Ok(FrameInfo {
            frame,
            pts_us,
            duration_us,
            width,
            height,
            format,
            color,
            planes,
            data_len: u32::try_from(total).map_err(|_| RingError::Field("size"))?,
        })
    }

    /// Checks sizes and plane bounds against a slot of `slot_size` bytes.
    pub fn validate(&self, slot_size: u64) -> Result<(), RingError> {
        if !(1..=MAX_SIDE).contains(&self.width) || !(1..=MAX_SIDE).contains(&self.height) {
            return Err(RingError::Field("size"));
        }
        if u64::from(self.data_len) > slot_size {
            return Err(RingError::Field("data length"));
        }
        for (p, plane) in self.planes.iter().enumerate().take(self.format.planes()) {
            let (row, rows) = self.format.plane_size(p, self.width, self.height);
            let stride = u64::from(plane.stride);
            // A stride below the row size would overlap rows; one far
            // above it is nonsense (and could hide a huge plane).
            if stride < row || stride > row + 4096 {
                return Err(RingError::Field("stride"));
            }
            let end = u64::from(plane.offset) + stride * (rows - 1) + row;
            if end > u64::from(self.data_len) {
                return Err(RingError::Field("plane"));
            }
        }
        Ok(())
    }

    /// The bytes of the slot header (without the sequence counter).
    fn encode(&self) -> [u8; SLOT_HEADER_SIZE] {
        let mut h = [0u8; SLOT_HEADER_SIZE];
        put_u64(&mut h, FRAME_AT, self.frame);
        put_u64(&mut h, PTS_AT, self.pts_us as u64);
        put_u32(&mut h, DURATION_AT, self.duration_us);
        put_u32(&mut h, WIDTH_AT, self.width);
        put_u32(&mut h, HEIGHT_AT, self.height);
        h[FORMAT_AT] = self.format.code();
        h[MATRIX_AT] = self.color.matrix.code();
        h[RANGE_AT] = self.color.range.code();
        h[TRANSFER_AT] = self.color.transfer.code();
        h[PRIMARIES_AT] = self.color.primaries.code();
        for (i, p) in self.planes.iter().enumerate() {
            put_u32(&mut h, PLANES_AT + i * 8, p.offset);
            put_u32(&mut h, PLANES_AT + i * 8 + 4, p.stride);
        }
        put_u32(&mut h, DATA_LEN_AT, self.data_len);
        h
    }

    /// Parses and validates a copied-out slot header for a slot of
    /// `slot_size` data bytes.
    pub fn parse(h: &[u8], slot_size: u64) -> Result<FrameInfo, RingError> {
        if h.len() < SLOT_HEADER_SIZE {
            return Err(RingError::Size);
        }
        let field = |name| RingError::Field(name);
        let mut planes = [Plane::default(); 3];
        for (i, p) in planes.iter_mut().enumerate() {
            *p = Plane {
                offset: u32_at(h, PLANES_AT + i * 8),
                stride: u32_at(h, PLANES_AT + i * 8 + 4),
            };
        }
        let info = FrameInfo {
            frame: u64_at(h, FRAME_AT),
            pts_us: u64_at(h, PTS_AT) as i64,
            duration_us: u32_at(h, DURATION_AT),
            width: u32_at(h, WIDTH_AT),
            height: u32_at(h, HEIGHT_AT),
            format: PixelFormat::from_code(h[FORMAT_AT]).ok_or(field("format"))?,
            color: ColorInfo {
                matrix: Matrix::from_code(h[MATRIX_AT]).ok_or(field("matrix"))?,
                range: ColorRange::from_code(h[RANGE_AT]).ok_or(field("range"))?,
                transfer: Transfer::from_code(h[TRANSFER_AT]).ok_or(field("transfer"))?,
                primaries: Primaries::from_code(h[PRIMARIES_AT]).ok_or(field("primaries"))?,
            },
            planes,
            data_len: u32_at(h, DATA_LEN_AT),
        };
        info.validate(slot_size)?;
        Ok(info)
    }
}

/// The geometry of a video ring.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VideoLayout {
    /// Number of slots.
    pub slots: u32,
    /// Data bytes per slot.
    pub slot_size: u64,
}

impl VideoLayout {
    /// A layout whose slots hold tightly packed frames of this size.
    pub fn for_frames(
        slots: u32,
        width: u32,
        height: u32,
        format: PixelFormat,
    ) -> Result<VideoLayout, RingError> {
        let size = frame_bytes(width, height, format).ok_or(RingError::Field("size"))?;
        VideoLayout::new(slots, size as u64)
    }

    /// A validated layout.
    pub fn new(slots: u32, slot_size: u64) -> Result<VideoLayout, RingError> {
        if !SLOTS.contains(&slots) {
            return Err(RingError::Field("slots"));
        }
        // The largest frame: 8192² 4:2:0 with 16-bit samples, plus padding.
        let max = frame_bytes(MAX_SIDE, MAX_SIDE, PixelFormat::P010).unwrap_or(0) as u64 + 65_536;
        if slot_size == 0 || slot_size > max {
            return Err(RingError::Field("slot size"));
        }
        let layout = VideoLayout { slots, slot_size };
        usize::try_from(layout.byte_len_u64()).map_err(|_| RingError::Size)?;
        Ok(layout)
    }

    fn byte_len_u64(&self) -> u64 {
        HEADER_SIZE as u64 + u64::from(self.slots) * (SLOT_HEADER_SIZE as u64 + self.slot_size)
    }

    /// Size of the shared memory section.
    pub fn byte_len(&self) -> usize {
        self.byte_len_u64() as usize
    }

    fn slot_base(&self, slot: u32) -> usize {
        HEADER_SIZE + slot as usize * (SLOT_HEADER_SIZE + self.slot_size as usize)
    }

    /// Parses and validates a copied-out ring header of a section of
    /// `section_len` bytes.
    pub fn parse(h: &[u8], section_len: usize) -> Result<VideoLayout, RingError> {
        if h.len() < HEADER_SIZE {
            return Err(RingError::Size);
        }
        if u32_at(h, 0) != MAGIC {
            return Err(RingError::Magic);
        }
        if u32_at(h, 4) != VERSION {
            return Err(RingError::Version);
        }
        let layout = VideoLayout::new(u32_at(h, 8), u64_at(h, 16))?;
        if layout.byte_len_u64() > section_len as u64 {
            return Err(RingError::Size);
        }
        Ok(layout)
    }

    fn header(&self) -> [u8; HEADER_SIZE] {
        let mut h = [0u8; HEADER_SIZE];
        put_u32(&mut h, 0, MAGIC);
        put_u32(&mut h, 4, VERSION);
        put_u32(&mut h, 8, self.slots);
        put_u64(&mut h, 16, self.slot_size);
        h
    }
}

/// Creates a ring (in the browser): its shared memory, to be moved to the
/// media process, and the compositor's reader.
pub fn create(layout: VideoLayout) -> io::Result<(SharedMemory, VideoRingReader)> {
    let layout = VideoLayout::new(layout.slots, layout.slot_size)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e.to_string()))?;
    let shm = SharedMemory::create(layout.byte_len())?;
    shm.write(0, &layout.header())
        .map_err(|e| io::Error::other(e.to_string()))?;
    let reader =
        VideoRingReader::new(shm.clone(), layout).map_err(|e| io::Error::other(e.to_string()))?;
    Ok((shm, reader))
}

fn read_u64(shm: &SharedMemory, at: usize) -> u64 {
    let mut b = [0u8; 8];
    let _ = shm.read_into(at, &mut b);
    u64::from_le_bytes(b)
}

/// The producer's side (media process).
#[derive(Debug)]
pub struct VideoRingWriter {
    shm: SharedMemory,
    layout: VideoLayout,
    next: u32,
    seqs: Vec<u64>,
}

impl VideoRingWriter {
    /// Opens a ring created by the browser.
    pub fn open(shm: SharedMemory) -> Result<VideoRingWriter, RingError> {
        let header = shm.read(0, HEADER_SIZE.min(shm.len()))?;
        let layout = VideoLayout::parse(&header, shm.len())?;
        let seqs = (0..layout.slots)
            .map(|s| read_u64(&shm, layout.slot_base(s)) & !1)
            .collect();
        Ok(VideoRingWriter {
            shm,
            layout,
            next: 0,
            seqs,
        })
    }

    /// The ring's geometry.
    pub fn layout(&self) -> VideoLayout {
        self.layout
    }

    /// Publishes a frame in the next slot (overwriting the oldest one).
    /// `data` holds the planes as `info` describes them.
    pub fn push(&mut self, info: &FrameInfo, data: &[u8]) -> Result<(), RingError> {
        info.validate(self.layout.slot_size)?;
        let used = data
            .get(..info.data_len as usize)
            .ok_or(RingError::Field("data length"))?;
        let slot = self.next;
        let base = self.layout.slot_base(slot);
        let seq = &mut self.seqs[slot as usize];
        *seq = seq.wrapping_add(1) | 1;
        self.shm.write(base + SEQ_AT, &seq.to_le_bytes())?;
        fence(Ordering::Release);
        self.shm.write(base + 8, &info.encode()[8..])?;
        self.shm.write(base + SLOT_HEADER_SIZE, used)?;
        fence(Ordering::Release);
        *seq = seq.wrapping_add(1);
        self.shm.write(base + SEQ_AT, &seq.to_le_bytes())?;
        self.next = (slot + 1) % self.layout.slots;
        Ok(())
    }
}

/// A frame copied out of the ring and validated.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VideoFrame {
    /// Its description.
    pub info: FrameInfo,
    /// The slot data it uses (`info.data_len` bytes).
    pub data: Vec<u8>,
}

impl VideoFrame {
    /// The rows of plane `p` (stride apart), or `None` past the format's
    /// planes. Cannot fail for a validated frame.
    pub fn plane(&self, p: usize) -> Option<&[u8]> {
        if p >= self.info.format.planes() {
            return None;
        }
        let (row, rows) = self
            .info
            .format
            .plane_size(p, self.info.width, self.info.height);
        let plane = self.info.planes[p];
        let start = plane.offset as usize;
        let end = start + plane.stride as usize * (rows as usize - 1) + row as usize;
        self.data.get(start..end)
    }
}

/// The consumer's side (compositor).
#[derive(Debug)]
pub struct VideoRingReader {
    shm: SharedMemory,
    layout: VideoLayout,
    last: Option<u64>,
    rejected: u64,
}

impl VideoRingReader {
    /// A reader for a ring created with `layout` (the creator's copy).
    pub fn new(shm: SharedMemory, layout: VideoLayout) -> Result<VideoRingReader, RingError> {
        let layout = VideoLayout::new(layout.slots, layout.slot_size)?;
        if layout.byte_len() > shm.len() {
            return Err(RingError::Size);
        }
        Ok(VideoRingReader {
            shm,
            layout,
            last: None,
            rejected: 0,
        })
    }

    /// The ring's geometry.
    pub fn layout(&self) -> VideoLayout {
        self.layout
    }

    /// Slots that failed validation or changed while read.
    pub fn rejected(&self) -> u64 {
        self.rejected
    }

    /// Copies slot `slot` out: `Ok(None)` if it is empty or being written.
    pub fn read_slot(&self, slot: u32) -> Result<Option<VideoFrame>, RingError> {
        if slot >= self.layout.slots {
            return Err(RingError::Field("slot"));
        }
        let base = self.layout.slot_base(slot);
        let before = read_u64(&self.shm, base + SEQ_AT);
        if before == 0 || before & 1 == 1 {
            return Ok(None);
        }
        fence(Ordering::Acquire);
        let header = self.shm.read(base, SLOT_HEADER_SIZE)?;
        let parsed = FrameInfo::parse(&header, self.layout.slot_size);
        let frame = parsed.and_then(|info| {
            let data = self
                .shm
                .read(base + SLOT_HEADER_SIZE, info.data_len as usize)?;
            Ok(VideoFrame { info, data })
        });
        fence(Ordering::Acquire);
        if read_u64(&self.shm, base + SEQ_AT) != before {
            return Err(RingError::Torn);
        }
        frame.map(Some)
    }

    /// The newest complete frame not returned before, if any.
    pub fn newest(&mut self) -> Option<VideoFrame> {
        let mut order: Vec<(u64, u32)> = (0..self.layout.slots)
            .filter_map(|s| {
                let base = self.layout.slot_base(s);
                let seq = read_u64(&self.shm, base + SEQ_AT);
                (seq != 0 && seq & 1 == 0).then(|| (read_u64(&self.shm, base + FRAME_AT), s))
            })
            .filter(|(frame, _)| self.last.is_none_or(|l| *frame > l))
            .collect();
        order.sort_unstable_by(|a, b| b.cmp(a));
        for (_, slot) in order {
            match self.read_slot(slot) {
                Ok(Some(frame)) if self.last.is_none_or(|l| frame.info.frame > l) => {
                    self.last = Some(frame.info.frame);
                    return Some(frame);
                }
                Ok(_) => {}
                Err(_) => self.rejected += 1,
            }
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame(n: u64, w: u32, h: u32, format: PixelFormat) -> (FrameInfo, Vec<u8>) {
        let info = FrameInfo::packed(
            n,
            n as i64 * 33_333,
            33_333,
            (w, h),
            format,
            ColorInfo {
                matrix: Matrix::Bt709,
                ..ColorInfo::default()
            },
        )
        .unwrap();
        let data = (0..info.data_len).map(|i| (i as u64 + n) as u8).collect();
        (info, data)
    }

    #[test]
    fn frames_round_trip_and_the_newest_wins() {
        let layout = VideoLayout::for_frames(3, 33, 17, PixelFormat::Nv12).unwrap();
        let (shm, mut reader) = create(layout).unwrap();
        let mut writer = VideoRingWriter::open(shm).unwrap();
        assert_eq!(reader.newest(), None);
        for n in 1..=5 {
            let (info, data) = frame(n, 33, 17, PixelFormat::Nv12);
            writer.push(&info, &data).unwrap();
        }
        // Frames 1 and 2 were overwritten; 5 is the newest.
        let newest = reader.newest().unwrap();
        assert_eq!(newest.info.frame, 5);
        assert_eq!(newest, {
            let (info, data) = frame(5, 33, 17, PixelFormat::Nv12);
            VideoFrame { info, data }
        });
        assert_eq!(newest.plane(0).unwrap().len(), 33 * 17);
        assert_eq!(newest.plane(1).unwrap().len(), 34 * 9);
        assert_eq!(newest.plane(2), None);
        // Nothing newer yet.
        assert_eq!(reader.newest(), None);
        let (info, data) = frame(6, 33, 17, PixelFormat::Nv12);
        writer.push(&info, &data).unwrap();
        assert_eq!(reader.newest().unwrap().info.frame, 6);
        assert_eq!(reader.rejected(), 0);
    }

    #[test]
    fn a_slot_being_written_or_changed_is_not_used() {
        let layout = VideoLayout::for_frames(2, 16, 16, PixelFormat::I420).unwrap();
        let (shm, reader) = create(layout).unwrap();
        let mut writer = VideoRingWriter::open(shm.clone()).unwrap();
        let (info, data) = frame(1, 16, 16, PixelFormat::I420);
        writer.push(&info, &data).unwrap();
        assert!(reader.read_slot(0).unwrap().is_some());
        // An odd sequence: the writer is in the middle of the slot.
        let base = layout.slot_base(0);
        shm.write(base, &3u64.to_le_bytes()).unwrap();
        assert_eq!(reader.read_slot(0), Ok(None));
        // An empty slot.
        assert_eq!(reader.read_slot(1), Ok(None));
        assert_eq!(reader.read_slot(2), Err(RingError::Field("slot")));
    }

    #[test]
    fn hostile_slot_headers_are_rejected() {
        let (info, _) = frame(1, 64, 48, PixelFormat::I420P10);
        let slot = frame_bytes(64, 48, PixelFormat::I420P10).unwrap() as u64;
        let good = info.encode();
        assert_eq!(FrameInfo::parse(&good, slot), Ok(info));
        let with = |f: &dyn Fn(&mut [u8; SLOT_HEADER_SIZE])| {
            let mut h = good;
            f(&mut h);
            FrameInfo::parse(&h, slot)
        };
        assert_eq!(
            with(&|h| put_u32(h, WIDTH_AT, 0)),
            Err(RingError::Field("size"))
        );
        assert_eq!(
            with(&|h| put_u32(h, HEIGHT_AT, MAX_SIDE + 1)),
            Err(RingError::Field("size"))
        );
        assert_eq!(with(&|h| h[FORMAT_AT] = 9), Err(RingError::Field("format")));
        assert_eq!(with(&|h| h[MATRIX_AT] = 9), Err(RingError::Field("matrix")));
        assert_eq!(
            with(&|h| put_u32(h, DATA_LEN_AT, slot as u32 + 1)),
            Err(RingError::Field("data length"))
        );
        // A stride below the row: rows would overlap.
        assert_eq!(
            with(&|h| put_u32(h, PLANES_AT + 4, 10)),
            Err(RingError::Field("stride"))
        );
        // The last plane pushed past the data.
        assert_eq!(
            with(&|h| put_u32(h, PLANES_AT + 16, info.planes[2].offset + 1)),
            Err(RingError::Field("plane"))
        );
        assert_eq!(FrameInfo::parse(&good[..20], slot), Err(RingError::Size));
        // Through the ring: a corrupted header is counted, not returned.
        let layout = VideoLayout::new(2, slot).unwrap();
        let (shm, mut reader) = create(layout).unwrap();
        let mut writer = VideoRingWriter::open(shm.clone()).unwrap();
        let (info, data) = frame(1, 64, 48, PixelFormat::I420P10);
        writer.push(&info, &data).unwrap();
        shm.write(layout.slot_base(0) + WIDTH_AT, &9000u32.to_le_bytes())
            .unwrap();
        assert_eq!(reader.newest(), None);
        assert_eq!(reader.rejected(), 1);
    }

    #[test]
    fn ring_headers_are_validated() {
        let layout = VideoLayout::for_frames(4, 3840, 2160, PixelFormat::Nv12).unwrap();
        assert_eq!(layout.slot_size, 3840 * 2160 * 3 / 2);
        let h = layout.header();
        assert_eq!(VideoLayout::parse(&h, layout.byte_len()), Ok(layout));
        assert_eq!(
            VideoLayout::parse(&h, layout.byte_len() - 1),
            Err(RingError::Size)
        );
        let mut bad = h;
        put_u32(&mut bad, 8, 1);
        assert_eq!(
            VideoLayout::parse(&bad, usize::MAX),
            Err(RingError::Field("slots"))
        );
        let mut bad = h;
        put_u64(&mut bad, 16, u64::MAX);
        assert_eq!(
            VideoLayout::parse(&bad, usize::MAX),
            Err(RingError::Field("slot size"))
        );
        assert!(VideoLayout::for_frames(2, MAX_SIDE + 1, 2, PixelFormat::I420).is_err());
        assert_eq!(frame_bytes(3, 3, PixelFormat::I420), Some(9 + 4 + 4));
        assert_eq!(frame_bytes(3, 3, PixelFormat::P010), Some(18 + 16));
    }

    #[test]
    fn writers_refuse_frames_that_do_not_fit() {
        let layout = VideoLayout::for_frames(2, 16, 16, PixelFormat::I420).unwrap();
        let (shm, _reader) = create(layout).unwrap();
        let mut writer = VideoRingWriter::open(shm).unwrap();
        let (info, data) = frame(1, 32, 32, PixelFormat::I420);
        assert_eq!(
            writer.push(&info, &data),
            Err(RingError::Field("data length"))
        );
        let (info, data) = frame(1, 16, 16, PixelFormat::I420);
        assert_eq!(
            writer.push(&info, &data[..10]),
            Err(RingError::Field("data length"))
        );
    }
}
