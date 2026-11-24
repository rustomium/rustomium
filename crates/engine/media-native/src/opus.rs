//! The bundled libopus decoder (docs/design-media.md §3.2, D2) behind a
//! safe API: [`OpusDecoder`] decodes Opus packets of one stream as Ogg Opus
//! (RFC 7845) and WebM describe it, to interleaved `f32` at 48 kHz.
//!
//! libopus is built from vendored sources by `build.rs` (decoder files
//! only, no SIMD). Every call goes through the multistream decoder, which
//! also covers the one-stream mono/stereo case (mapping family 0).

use std::ffi::{c_int, c_uchar};
use std::fmt;

/// libopus's decoder state (opaque).
#[repr(C)]
struct OpusMsDecoderRaw {
    _private: [u8; 0],
}

// SAFETY: these are the documented libopus 1.5 entry points
// (`include/opus_multistream.h`, `include/opus.h`), compiled into this
// crate by build.rs, with matching C signatures (`opus_int32` is `int` on
// every supported target).
unsafe extern "C" {
    fn opus_multistream_decoder_create(
        fs: i32,
        channels: c_int,
        streams: c_int,
        coupled_streams: c_int,
        mapping: *const c_uchar,
        error: *mut c_int,
    ) -> *mut OpusMsDecoderRaw;
    fn opus_multistream_decode_float(
        st: *mut OpusMsDecoderRaw,
        data: *const c_uchar,
        len: i32,
        pcm: *mut f32,
        frame_size: c_int,
        decode_fec: c_int,
    ) -> c_int;
    fn opus_multistream_decoder_destroy(st: *mut OpusMsDecoderRaw);
}

/// Opus always decodes at (and this decoder always outputs) 48 kHz.
pub const OPUS_RATE: u32 = 48_000;
/// Most frames (per channel) one packet can hold: 120 ms at 48 kHz.
pub const MAX_PACKET_FRAMES: usize = 5_760;
/// Most channels an Opus stream may have (RFC 7845 mapping family 1).
pub const MAX_CHANNELS: u8 = 8;
/// Longest packet accepted (Opus packets are at most 1275 bytes per frame,
/// 48 frames per packet).
pub const MAX_PACKET_BYTES: usize = 64 * 1024;

/// Why a decoder could not be made or a packet not decoded.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OpusError {
    /// The stream layout is invalid (channel count, stream counts, mapping).
    BadLayout,
    /// The packet is empty, too long or corrupt (libopus's error code).
    BadPacket(i32),
    /// libopus could not allocate its state.
    Alloc,
}

impl fmt::Display for OpusError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            OpusError::BadLayout => f.write_str("invalid Opus channel layout"),
            OpusError::BadPacket(code) => write!(f, "invalid Opus packet ({code})"),
            OpusError::Alloc => f.write_str("cannot allocate an Opus decoder"),
        }
    }
}

impl std::error::Error for OpusError {}

/// How the coded streams of an Opus track map to output channels (the
/// channel mapping table of RFC 7845 §5.1.1).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OpusLayout {
    /// Output channels (1–8).
    pub channels: u8,
    /// Coded streams.
    pub streams: u8,
    /// Of those, coupled (stereo) streams.
    pub coupled: u8,
    /// For each output channel, the decoded channel it takes (255:
    /// silence).
    pub mapping: Vec<u8>,
}

impl OpusLayout {
    /// The layout of mapping family 0: one stream, mono or stereo.
    pub fn simple(channels: u8) -> Result<OpusLayout, OpusError> {
        match channels {
            1 => Ok(OpusLayout {
                channels: 1,
                streams: 1,
                coupled: 0,
                mapping: vec![0],
            }),
            2 => Ok(OpusLayout {
                channels: 2,
                streams: 1,
                coupled: 1,
                mapping: vec![0, 1],
            }),
            _ => Err(OpusError::BadLayout),
        }
    }

    /// Checks the layout as libopus would (so a bad one is reported before
    /// any FFI call).
    pub fn validate(&self) -> Result<(), OpusError> {
        let decoded = u16::from(self.streams) + u16::from(self.coupled);
        let ok = (1..=MAX_CHANNELS).contains(&self.channels)
            && self.streams >= 1
            && self.coupled <= self.streams
            && decoded <= 255
            && self.mapping.len() == usize::from(self.channels)
            && self
                .mapping
                .iter()
                .all(|&m| m == 255 || u16::from(m) < decoded);
        if ok {
            Ok(())
        } else {
            Err(OpusError::BadLayout)
        }
    }
}

/// An Opus decoder for one track.
pub struct OpusDecoder {
    raw: *mut OpusMsDecoderRaw,
    channels: usize,
}

// SAFETY: the decoder state is plain memory owned by this value and used
// only through `&mut self`; libopus keeps no thread-local or global state.
unsafe impl Send for OpusDecoder {}

impl fmt::Debug for OpusDecoder {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OpusDecoder")
            .field("channels", &self.channels)
            .finish_non_exhaustive()
    }
}

impl OpusDecoder {
    /// A decoder for streams laid out as `layout`, producing 48 kHz audio.
    pub fn new(layout: &OpusLayout) -> Result<OpusDecoder, OpusError> {
        layout.validate()?;
        let mut error: c_int = 0;
        // SAFETY: `mapping` has `channels` entries (validated above) and
        // outlives the call, which copies it; `error` is a valid out
        // pointer.
        let raw = unsafe {
            opus_multistream_decoder_create(
                OPUS_RATE as i32,
                c_int::from(layout.channels),
                c_int::from(layout.streams),
                c_int::from(layout.coupled),
                layout.mapping.as_ptr(),
                &mut error,
            )
        };
        if raw.is_null() {
            return Err(if error == -7 {
                OpusError::Alloc
            } else {
                OpusError::BadLayout
            });
        }
        Ok(OpusDecoder {
            raw,
            channels: usize::from(layout.channels),
        })
    }

    /// Output channels.
    pub fn channels(&self) -> usize {
        self.channels
    }

    /// Decodes one packet into `out` (interleaved; resized to the decoded
    /// length) and returns the number of frames. An empty `packet` asks for
    /// packet loss concealment of one 20 ms frame.
    pub fn decode(&mut self, packet: &[u8], out: &mut Vec<f32>) -> Result<usize, OpusError> {
        if packet.len() > MAX_PACKET_BYTES {
            return Err(OpusError::BadPacket(-4));
        }
        let frames = if packet.is_empty() {
            960
        } else {
            MAX_PACKET_FRAMES
        };
        out.clear();
        out.resize(frames * self.channels, 0.0);
        let (data, len) = if packet.is_empty() {
            (std::ptr::null(), 0)
        } else {
            (packet.as_ptr(), packet.len() as i32)
        };
        // SAFETY: `self.raw` is a live decoder (freed only in Drop);
        // `data` points to `len` readable bytes (or is null for loss
        // concealment, which libopus accepts); `out` holds `frames` frames
        // of `channels` floats, the most libopus writes for `frame_size =
        // frames`.
        let n = unsafe {
            opus_multistream_decode_float(self.raw, data, len, out.as_mut_ptr(), frames as c_int, 0)
        };
        if n < 0 {
            out.clear();
            return Err(OpusError::BadPacket(n));
        }
        let n = (n as usize).min(frames);
        out.truncate(n * self.channels);
        Ok(n)
    }
}

impl Drop for OpusDecoder {
    fn drop(&mut self) {
        // SAFETY: `raw` came from `opus_multistream_decoder_create` and is
        // destroyed exactly once.
        unsafe { opus_multistream_decoder_destroy(self.raw) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn layouts_are_checked() {
        assert!(OpusLayout::simple(1).is_ok());
        assert!(OpusLayout::simple(2).is_ok());
        assert_eq!(OpusLayout::simple(3), Err(OpusError::BadLayout));
        let bad = OpusLayout {
            channels: 2,
            streams: 1,
            coupled: 0,
            mapping: vec![0, 1],
        };
        assert_eq!(bad.validate(), Err(OpusError::BadLayout));
        let silent = OpusLayout {
            channels: 2,
            streams: 1,
            coupled: 0,
            mapping: vec![0, 255],
        };
        assert!(silent.validate().is_ok());
        assert!(OpusDecoder::new(&bad).is_err());
    }

    #[test]
    fn packets_decode_to_48k_frames() {
        let mut d = OpusDecoder::new(&OpusLayout::simple(2).unwrap()).unwrap();
        let mut out = Vec::new();
        // TOC 0xFC: CELT-only fullband 20 ms, one frame; any payload is a
        // decodable (if noisy) CELT frame.
        let mut packet = vec![0xFC];
        packet.extend((0..60u8).map(|i| i.wrapping_mul(37)));
        assert_eq!(d.decode(&packet, &mut out).unwrap(), 960);
        assert_eq!(out.len(), 960 * 2);
        assert!(out.iter().all(|v| v.is_finite()));
        // Packet loss concealment.
        assert_eq!(d.decode(&[], &mut out).unwrap(), 960);
        // Code 3 with an impossible frame count.
        assert!(matches!(
            d.decode(&[0xFF, 0x3F], &mut out),
            Err(OpusError::BadPacket(_))
        ));
        assert!(d.decode(&vec![0; MAX_PACKET_BYTES + 1], &mut out).is_err());
        // Surround: 6 channels as 4 streams, 2 coupled (RFC 7845 5.1).
        let surround = OpusLayout {
            channels: 6,
            streams: 4,
            coupled: 2,
            mapping: vec![0, 4, 1, 2, 3, 5],
        };
        let mut d = OpusDecoder::new(&surround).unwrap();
        // Self-delimited framing is used for all but the last stream; a
        // short garbage packet must fail cleanly or decode, never crash.
        let _ = d.decode(&[0xFC, 1, 2, 3, 4], &mut out);
    }
}
