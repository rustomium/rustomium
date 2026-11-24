//! Shared-memory rings between the media process and the browser
//! (docs/design-media.md §5.3–§5.5).
//!
//! - [`pcm`]: decoded audio (interleaved `f32`), media process → audio
//!   service. Single producer, single consumer.
//! - [`video`]: decoded YUV frames, media process → compositor. A few
//!   slots, each guarded by a sequence counter.
//!
//! The browser creates every ring (as it creates the renderers' frame
//! buffers) and moves it to the media process. Rings are plain
//! [`SharedMemory`](rustomium_ipc::os::SharedMemory): bytes are copied in
//! and out, never referenced, and the reading side treats everything it
//! copies out as untrusted (D-16): positions are re-checked against its
//! own copy of the ring's geometry, headers are parsed and validated with
//! the functions below (which the `media_ring` fuzz target exercises), and
//! samples are scrubbed before mixing. A hostile media process can make a
//! player show garbage or go silent, nothing more.
//!
//! Ordering: the writer copies the payload, then issues a release fence,
//! then publishes the position (or sequence number); the reader reads the
//! position, issues an acquire fence, then copies the payload. The OS
//! mapping is outside Rust's memory model, so the fences are the best a
//! safe copy-only API can do; torn reads are caught by the sequence
//! counters (video) or bounded to garbage samples (audio).

pub mod convert;
pub mod pcm;
pub mod video;

use std::fmt;

/// A ring header, slot or position failed validation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RingError {
    /// Wrong magic number: not a ring of this kind.
    Magic,
    /// A layout version this build does not know.
    Version,
    /// A field is out of range (the field's name).
    Field(&'static str),
    /// The ring or a slot does not fit the shared memory section.
    Size,
    /// The writer changed the slot while it was being read.
    Torn,
}

impl fmt::Display for RingError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            RingError::Magic => f.write_str("not a media ring"),
            RingError::Version => f.write_str("unknown media ring version"),
            RingError::Field(name) => write!(f, "media ring field out of range: {name}"),
            RingError::Size => f.write_str("media ring larger than its shared memory"),
            RingError::Torn => f.write_str("media ring slot changed while read"),
        }
    }
}

impl std::error::Error for RingError {}

impl From<rustomium_ipc::os::OutOfBounds> for RingError {
    fn from(_: rustomium_ipc::os::OutOfBounds) -> RingError {
        RingError::Size
    }
}

/// Little-endian field access on a copied-out header.
pub(crate) fn u32_at(b: &[u8], at: usize) -> u32 {
    let mut v = [0u8; 4];
    if let Some(s) = b.get(at..at + 4) {
        v.copy_from_slice(s);
    }
    u32::from_le_bytes(v)
}

pub(crate) fn u64_at(b: &[u8], at: usize) -> u64 {
    let mut v = [0u8; 8];
    if let Some(s) = b.get(at..at + 8) {
        v.copy_from_slice(s);
    }
    u64::from_le_bytes(v)
}

pub(crate) fn put_u32(b: &mut [u8], at: usize, v: u32) {
    b[at..at + 4].copy_from_slice(&v.to_le_bytes());
}

pub(crate) fn put_u64(b: &mut [u8], at: usize, v: u64) {
    b[at..at + 8].copy_from_slice(&v.to_le_bytes());
}

#[cfg(test)]
mod tests {
    use super::pcm::{PcmLayout, PcmRingReader};
    use super::video::{FrameInfo, PixelFormat, VideoLayout};

    /// A cheap stand-in for the `media_ring` fuzz target that runs on
    /// stable: random headers and ring contents never panic a parser or a
    /// reader, and what the readers return is bounded.
    #[test]
    fn random_ring_bytes_never_panic() {
        let mut state = 0x2545_F491_4F6C_DD1D_u64;
        let mut next = move || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state
        };
        let pcm_layout = PcmLayout::new(
            super::pcm::PcmFormat {
                sample_rate: 44_100,
                channels: 2,
            },
            32,
        )
        .unwrap();
        let (pcm_shm, mut pcm_reader): (_, PcmRingReader) = super::pcm::create(pcm_layout).unwrap();
        let video_layout = VideoLayout::for_frames(2, 8, 8, PixelFormat::Nv12).unwrap();
        let (video_shm, mut video_reader) = super::video::create(video_layout).unwrap();
        for _ in 0..5_000 {
            let len = (next() % 192) as usize;
            // Bytes biased towards small values, so fields are often in range.
            let bytes: Vec<u8> = (0..len)
                .map(|_| {
                    let v = next();
                    if v % 3 == 0 { v as u8 } else { (v % 5) as u8 }
                })
                .collect();
            let _ = PcmLayout::parse(&bytes, 1 << 20);
            let _ = VideoLayout::parse(&bytes, 1 << 20);
            if let Ok(info) = FrameInfo::parse(&bytes, 4096) {
                assert!(info.validate(4096).is_ok());
            }
            let at = (next() as usize) % pcm_shm.len();
            let n = bytes.len().min(pcm_shm.len() - at);
            pcm_shm.write(at, &bytes[..n]).unwrap();
            let mut out = [0f32; 80];
            assert!(pcm_reader.read(&mut out) <= 32);
            assert!(
                out.iter()
                    .all(|v| v.is_finite() && (-1.0..=1.0).contains(v))
            );
            let at = 64 + (next() as usize) % (video_shm.len() - 64);
            let n = bytes.len().min(video_shm.len() - at);
            video_shm.write(at, &bytes[..n]).unwrap();
            if let Some(f) = video_reader.newest() {
                for p in 0..f.info.format.planes() {
                    assert!(f.plane(p).is_some());
                }
            }
        }
    }
}
