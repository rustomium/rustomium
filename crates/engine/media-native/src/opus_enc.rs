//! The bundled libopus encoder (WebRTC v3, docs/design-webrtc.md §13.5)
//! behind a safe API: [`OpusEncoder`] encodes 48 kHz `f32` PCM (mono or
//! stereo) into Opus packets for RTP (RFC 7587), one packet per call.

use std::ffi::{c_int, c_uchar};
use std::fmt;

use crate::opus::{OPUS_RATE, OpusError};

/// libopus's encoder state (opaque).
#[repr(C)]
struct OpusEncoderRaw {
    _private: [u8; 0],
}

/// libopus's repacketizer state (opaque).
#[repr(C)]
struct OpusRepacketizerRaw {
    _private: [u8; 0],
}

// SAFETY: the documented libopus 1.5 encoder entry points
// (`include/opus.h`), compiled into this crate by build.rs. `opus_int32`
// is `int` on every supported target; `opus_encoder_ctl` is variadic and
// takes one `opus_int32` for the setters used here (one `opus_int32 *`
// for the getter). The repacketizer joins frames into one packet.
unsafe extern "C" {
    fn opus_repacketizer_create() -> *mut OpusRepacketizerRaw;
    fn opus_repacketizer_cat(rp: *mut OpusRepacketizerRaw, data: *const c_uchar, len: i32)
    -> c_int;
    fn opus_repacketizer_out(rp: *mut OpusRepacketizerRaw, data: *mut c_uchar, maxlen: i32) -> i32;
    fn opus_repacketizer_destroy(rp: *mut OpusRepacketizerRaw);
    fn opus_encoder_create(
        fs: i32,
        channels: c_int,
        application: c_int,
        error: *mut c_int,
    ) -> *mut OpusEncoderRaw;
    fn opus_encode_float(
        st: *mut OpusEncoderRaw,
        pcm: *const f32,
        frame_size: c_int,
        data: *mut c_uchar,
        max_data_bytes: i32,
    ) -> i32;
    fn opus_encoder_ctl(st: *mut OpusEncoderRaw, request: c_int, ...) -> c_int;
    fn opus_encoder_destroy(st: *mut OpusEncoderRaw);
}

/// `OPUS_APPLICATION_VOIP`.
const APPLICATION_VOIP: c_int = 2048;
/// `OPUS_APPLICATION_AUDIO`.
const APPLICATION_AUDIO: c_int = 2049;
/// `OPUS_SET_BITRATE_REQUEST`.
const SET_BITRATE: c_int = 4002;
/// `OPUS_SET_COMPLEXITY_REQUEST`.
const SET_COMPLEXITY: c_int = 4010;
/// `OPUS_SET_INBAND_FEC_REQUEST`.
const SET_INBAND_FEC: c_int = 4012;
/// `OPUS_SET_PACKET_LOSS_PERC_REQUEST`.
const SET_PACKET_LOSS_PERC: c_int = 4014;
/// `OPUS_SET_DTX_REQUEST`.
const SET_DTX: c_int = 4016;
/// `OPUS_SET_VBR_REQUEST`.
const SET_VBR: c_int = 4006;
/// `OPUS_GET_LOOKAHEAD_REQUEST`.
const GET_LOOKAHEAD: c_int = 4027;

/// The frame length the encoder takes: 20 ms at 48 kHz (WebRTC's
/// `ptime`).
pub const FRAME_SAMPLES: usize = 960;
/// The frame sizes [`OpusEncoder::encode_frame`] takes (samples per
/// channel at 48 kHz).
pub const FRAME_SIZES: [usize; 9] = [120, 240, 480, 960, 1920, 2880, 3840, 4800, 5760];
/// Lowest and highest bitrates accepted (bit/s).
pub const MIN_BITRATE: u32 = 6_000;
/// See [`MIN_BITRATE`].
pub const MAX_BITRATE: u32 = 510_000;
/// The largest packet asked for (RFC 6716 §3.4: 1275 bytes per frame).
const MAX_PACKET: usize = 1_500;

/// Settings of an encoder.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OpusEncoderConfig {
    /// Channels of the PCM (1 or 2).
    pub channels: u8,
    /// Target bitrate (bit/s).
    pub bitrate: u32,
    /// In-band forward error correction (`useinbandfec=1`).
    pub fec: bool,
    /// Discontinuous transmission (`usedtx=1`).
    pub dtx: bool,
    /// `OPUS_APPLICATION_AUDIO` (general audio, as WebCodecs encodes)
    /// instead of `OPUS_APPLICATION_VOIP` (speech, as WebRTC sends).
    pub music: bool,
}

impl Default for OpusEncoderConfig {
    /// Chrome's: mono, 32 kbit/s, FEC on, DTX off.
    fn default() -> OpusEncoderConfig {
        OpusEncoderConfig {
            channels: 1,
            bitrate: 32_000,
            fec: true,
            dtx: false,
            music: false,
        }
    }
}

/// An Opus encoder (48 kHz, VoIP mode).
pub struct OpusEncoder {
    raw: *mut OpusEncoderRaw,
    channels: usize,
    bitrate: u32,
}

// SAFETY: the encoder state is plain memory owned by this value and used
// only through `&mut self`; libopus keeps no thread-local or global state.
unsafe impl Send for OpusEncoder {}

impl fmt::Debug for OpusEncoder {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OpusEncoder")
            .field("channels", &self.channels)
            .field("bitrate", &self.bitrate)
            .finish_non_exhaustive()
    }
}

impl OpusEncoder {
    /// A new encoder.
    pub fn new(config: OpusEncoderConfig) -> Result<OpusEncoder, OpusError> {
        if !(1..=2).contains(&config.channels) {
            return Err(OpusError::BadLayout);
        }
        let mut error: c_int = 0;
        // SAFETY: plain arguments and a valid out pointer.
        let raw = unsafe {
            opus_encoder_create(
                OPUS_RATE as i32,
                c_int::from(config.channels),
                if config.music {
                    APPLICATION_AUDIO
                } else {
                    APPLICATION_VOIP
                },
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
        let mut e = OpusEncoder {
            raw,
            channels: usize::from(config.channels),
            bitrate: 0,
        };
        e.ctl(SET_COMPLEXITY, 9);
        e.ctl(SET_INBAND_FEC, i32::from(config.fec));
        // FEC only helps when the encoder expects loss.
        e.ctl(SET_PACKET_LOSS_PERC, if config.fec { 10 } else { 0 });
        e.ctl(SET_DTX, i32::from(config.dtx));
        e.set_bitrate(config.bitrate);
        Ok(e)
    }

    fn ctl(&mut self, request: c_int, value: i32) -> c_int {
        // SAFETY: `self.raw` is a live encoder; the setter requests used
        // here take exactly one `opus_int32`.
        unsafe { opus_encoder_ctl(self.raw, request, value) }
    }

    /// Samples (per channel, at 48 kHz) the encoder delays its input by:
    /// the `OpusHead` pre-skip a decoder drops.
    pub fn lookahead(&mut self) -> u32 {
        let mut v: i32 = 0;
        // SAFETY: `self.raw` is a live encoder; OPUS_GET_LOOKAHEAD takes
        // exactly one `opus_int32 *`, which points at `v` (live for the
        // call).
        let r = unsafe { opus_encoder_ctl(self.raw, GET_LOOKAHEAD, &mut v as *mut i32) };
        if r < 0 { 0 } else { v.max(0) as u32 }
    }

    /// Variable (the default) or constant bitrate.
    pub fn set_vbr(&mut self, vbr: bool) {
        self.ctl(SET_VBR, i32::from(vbr));
    }

    /// Encodes `samples` samples per channel (interleaved): any multiple
    /// of 2.5 ms up to 120 ms. Durations Opus has are one frame; others
    /// are frames of a size that divides them, joined into one packet.
    pub fn encode_packet(&mut self, pcm: &[f32], samples: usize) -> Result<Vec<u8>, OpusError> {
        if FRAME_SIZES.contains(&samples) {
            return self.encode_frame(pcm, samples);
        }
        let Some(&size) = FRAME_SIZES[..6]
            .iter()
            .rev()
            .find(|&&n| samples.is_multiple_of(n) && samples / n <= 48)
        else {
            return Err(OpusError::BadPacket(-1));
        };
        if pcm.len() != samples * self.channels {
            return Err(OpusError::BadPacket(-1));
        }
        let frames = pcm
            .chunks_exact(size * self.channels)
            .map(|f| self.encode_frame(f, size))
            .collect::<Result<Vec<_>, _>>()?;
        let total: usize = frames.iter().map(Vec::len).sum::<usize>() + 2 * frames.len() + 8;
        let mut out = vec![0u8; total];
        // SAFETY: the repacketizer is created, used and destroyed here;
        // each `cat` points at a packet of `frames`, which outlives the
        // `out` call that reads them; `out` has `total` writable bytes,
        // the bound passed.
        let n = unsafe {
            let rp = opus_repacketizer_create();
            if rp.is_null() {
                return Err(OpusError::Alloc);
            }
            let mut r = 0;
            for f in &frames {
                r = opus_repacketizer_cat(rp, f.as_ptr(), f.len() as i32);
                if r != 0 {
                    break;
                }
            }
            let n = if r == 0 {
                opus_repacketizer_out(rp, out.as_mut_ptr(), total as i32)
            } else {
                r
            };
            opus_repacketizer_destroy(rp);
            n
        };
        if n < 0 {
            return Err(OpusError::BadPacket(n));
        }
        out.truncate(n as usize);
        Ok(out)
    }

    /// Channels of the PCM it takes.
    pub fn channels(&self) -> usize {
        self.channels
    }

    /// The target bitrate (bit/s).
    pub fn bitrate(&self) -> u32 {
        self.bitrate
    }

    /// Changes the target bitrate (clamped to what Opus supports).
    pub fn set_bitrate(&mut self, bitrate: u32) {
        let b = bitrate.clamp(MIN_BITRATE, MAX_BITRATE);
        if b != self.bitrate {
            self.bitrate = b;
            self.ctl(SET_BITRATE, b as i32);
        }
    }

    /// Encodes one 20 ms frame ([`FRAME_SAMPLES`] samples per channel,
    /// interleaved) into a packet.
    pub fn encode(&mut self, pcm: &[f32]) -> Result<Vec<u8>, OpusError> {
        self.encode_frame(pcm, FRAME_SAMPLES)
    }

    /// Encodes one frame of `samples` samples per channel (interleaved):
    /// 2.5, 5, 10, 20, 40, 60, 80, 100 or 120 ms at 48 kHz (see
    /// [`FRAME_SIZES`]).
    pub fn encode_frame(&mut self, pcm: &[f32], samples: usize) -> Result<Vec<u8>, OpusError> {
        if !FRAME_SIZES.contains(&samples) || pcm.len() != samples * self.channels {
            return Err(OpusError::BadPacket(-1));
        }
        // A packet of up to 120 ms holds several frames.
        let max = MAX_PACKET * samples.div_ceil(FRAME_SAMPLES);
        let mut out = vec![0u8; max];
        // SAFETY: `self.raw` is live; `pcm` holds `samples` frames of
        // `channels` floats (checked above); `out` has `max` writable
        // bytes, the bound passed.
        let n = unsafe {
            opus_encode_float(
                self.raw,
                pcm.as_ptr(),
                samples as c_int,
                out.as_mut_ptr(),
                max as i32,
            )
        };
        if n < 0 {
            return Err(OpusError::BadPacket(n));
        }
        out.truncate(n as usize);
        Ok(out)
    }
}

impl Drop for OpusEncoder {
    fn drop(&mut self) {
        // SAFETY: `raw` came from `opus_encoder_create` and is destroyed
        // exactly once.
        unsafe { opus_encoder_destroy(self.raw) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::opus::{OpusDecoder, OpusLayout};

    fn tone(n: usize, offset: usize) -> Vec<f32> {
        (0..n)
            .map(|i| {
                0.3 * (2.0 * std::f32::consts::PI * 440.0 * (i + offset) as f32 / 48_000.0).sin()
            })
            .collect()
    }

    #[test]
    fn a_tone_survives_a_round_trip() {
        let mut enc = OpusEncoder::new(OpusEncoderConfig::default()).unwrap();
        let mut dec = OpusDecoder::new(&OpusLayout::simple(1).unwrap()).unwrap();
        let mut decoded = Vec::new();
        let mut out = Vec::new();
        let mut bytes = 0;
        for f in 0..50 {
            let pcm = tone(FRAME_SAMPLES, f * FRAME_SAMPLES);
            let packet = enc.encode(&pcm).unwrap();
            assert!(!packet.is_empty() && packet.len() < 400);
            bytes += packet.len();
            assert_eq!(dec.decode(&packet, &mut out).unwrap(), FRAME_SAMPLES);
            decoded.extend_from_slice(&out);
        }
        // About 32 kbit/s: 4000 bytes per second.
        assert!((2_000..8_000).contains(&bytes), "{bytes} bytes");
        // Skip the codec's start-up; compare levels and frequency (the
        // decoder's output is delayed, so compare RMS and zero crossings).
        let tail = &decoded[48_000 / 2..];
        let rms = (tail.iter().map(|v| v * v).sum::<f32>() / tail.len() as f32).sqrt();
        let expected = 0.3 / std::f32::consts::SQRT_2;
        assert!((rms - expected).abs() < 0.03, "rms {rms}");
        let crossings = tail
            .windows(2)
            .filter(|w| (w[0] < 0.0) != (w[1] < 0.0))
            .count();
        let seconds = tail.len() as f32 / 48_000.0;
        let freq = crossings as f32 / 2.0 / seconds;
        assert!((freq - 440.0).abs() < 10.0, "{freq} Hz");
    }

    #[test]
    fn packets_of_multiples_of_2_5_ms() {
        let mut enc = OpusEncoder::new(OpusEncoderConfig {
            music: true,
            ..OpusEncoderConfig::default()
        })
        .unwrap();
        assert!(enc.lookahead() > 0);
        let mut dec = OpusDecoder::new(&OpusLayout::simple(1).unwrap()).unwrap();
        let mut out = Vec::new();
        // 7.5 ms (3 × 2.5 ms) and 30 ms (3 × 10 ms) in one packet each.
        for samples in [360, 1440, 960, 5760] {
            let packet = enc.encode_packet(&tone(samples, 0), samples).unwrap();
            assert_eq!(dec.decode(&packet, &mut out).unwrap(), samples);
        }
        assert!(enc.encode_packet(&tone(100, 0), 100).is_err());
    }

    #[test]
    fn bitrate_changes_and_bad_input() {
        let mut enc = OpusEncoder::new(OpusEncoderConfig {
            channels: 2,
            ..OpusEncoderConfig::default()
        })
        .unwrap();
        assert_eq!(enc.channels(), 2);
        enc.set_bitrate(1);
        assert_eq!(enc.bitrate(), MIN_BITRATE);
        enc.set_bitrate(64_000);
        assert_eq!(enc.bitrate(), 64_000);
        assert!(enc.encode(&[0.0; FRAME_SAMPLES]).is_err());
        assert!(enc.encode(&vec![0.0; FRAME_SAMPLES * 2]).is_ok());
        assert!(
            OpusEncoder::new(OpusEncoderConfig {
                channels: 3,
                ..OpusEncoderConfig::default()
            })
            .is_err()
        );
    }
}
