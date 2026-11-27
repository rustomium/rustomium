//! OS decoders (docs/design-media.md §3.1, milestone M4): codecs that are
//! never bundled (H.264, HEVC, AAC) decoded by the operating system's
//! media framework, behind the same shape of safe API as the bundled
//! decoders.
//!
//! - Windows: Media Foundation's software decoder transforms (Microsoft
//!   H264 Video Decoder MFT, the HEVC Store extension if installed,
//!   Microsoft AAC Audio Decoder MFT), loaded at run time; Windows N
//!   editions without the Media Feature Pack have none, and creating a
//!   decoder fails (as [`crate::probe_os_decoder`] predicts).
//! - Elsewhere: not available yet (VideoToolbox, `dlopen`ed FFmpeg).
//!
//! Video input is one access unit in Annex B form (start codes, parameter
//! sets in band before key frames; `rustomium-media`'s `NalConfig`
//! converts MP4 samples). Audio input is one raw AAC frame.

use std::fmt;

use crate::OsCodec;
use crate::video::{Picture, VideoError};

/// An OS video decoder.
pub struct OsVideoDecoder {
    #[cfg(windows)]
    inner: crate::mf_dec::VideoDecoder,
    codec: OsCodec,
}

impl fmt::Debug for OsVideoDecoder {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OsVideoDecoder")
            .field("codec", &self.codec)
            .field("name", &self.name())
            .finish()
    }
}

impl OsVideoDecoder {
    /// A decoder for `codec` (a video codec); `width`/`height` are the
    /// container's coded size (0 if unknown), a hint only.
    pub fn new(codec: OsCodec, width: u32, height: u32) -> Result<OsVideoDecoder, VideoError> {
        #[cfg(windows)]
        {
            let inner =
                crate::mf_dec::VideoDecoder::new(codec, width, height).map_err(VideoError::Init)?;
            Ok(OsVideoDecoder { inner, codec })
        }
        #[cfg(not(windows))]
        {
            let _ = (width, height);
            Err(VideoError::Init(format!(
                "no OS decoder for {codec:?} on this platform"
            )))
        }
    }

    /// The codec.
    pub fn codec(&self) -> OsCodec {
        self.codec
    }

    /// The OS decoder's name.
    pub fn name(&self) -> &str {
        #[cfg(windows)]
        {
            self.inner.name()
        }
        #[cfg(not(windows))]
        {
            ""
        }
    }

    /// Decodes one access unit (Annex B) presented at `pts` (passed
    /// through to its picture, in the 100 ns precision of the OS: any µs
    /// value round-trips). Returns the pictures that came out, in
    /// presentation order: the decoder reorders and may hold several
    /// frames, so they need not belong to this access unit.
    pub fn decode(
        &mut self,
        data: &[u8],
        pts: i64,
        keyframe: bool,
    ) -> Result<Vec<Picture>, VideoError> {
        #[cfg(windows)]
        {
            self.inner.decode(data, pts, keyframe)
        }
        #[cfg(not(windows))]
        {
            let _ = (data, pts, keyframe);
            Ok(Vec::new())
        }
    }

    /// The pictures still inside the decoder (end of stream); decoding
    /// can go on afterwards.
    pub fn drain(&mut self) -> Result<Vec<Picture>, VideoError> {
        #[cfg(windows)]
        {
            self.inner.drain()
        }
        #[cfg(not(windows))]
        {
            Ok(Vec::new())
        }
    }

    /// Forgets the frames in flight (the next access unit is a key frame).
    pub fn flush(&mut self) {
        #[cfg(windows)]
        self.inner.flush();
    }
}

/// An OS AAC decoder producing interleaved `f32`.
pub struct OsAudioDecoder {
    #[cfg(windows)]
    inner: crate::mf_dec::AudioDecoder,
}

impl fmt::Debug for OsAudioDecoder {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OsAudioDecoder")
            .field("rate", &self.rate())
            .field("channels", &self.channels())
            .finish()
    }
}

impl OsAudioDecoder {
    /// An AAC decoder (LC, HE-AAC v1/v2) for the `AudioSpecificConfig`
    /// `asc`, with the stream's sample rate and channel count.
    pub fn new_aac(asc: &[u8], sample_rate: u32, channels: u32) -> Result<OsAudioDecoder, String> {
        #[cfg(windows)]
        {
            let inner = crate::mf_dec::AudioDecoder::new_aac(asc, sample_rate, channels)?;
            Ok(OsAudioDecoder { inner })
        }
        #[cfg(not(windows))]
        {
            let _ = (asc, sample_rate, channels);
            Err("no OS AAC decoder on this platform".into())
        }
    }

    /// Output sample rate (HE-AAC: the rate with SBR).
    pub fn rate(&self) -> u32 {
        #[cfg(windows)]
        {
            self.inner.rate()
        }
        #[cfg(not(windows))]
        {
            0
        }
    }

    /// Output channels.
    pub fn channels(&self) -> u32 {
        #[cfg(windows)]
        {
            self.inner.channels()
        }
        #[cfg(not(windows))]
        {
            0
        }
    }

    /// Decodes one raw AAC frame, appending its samples to `out`.
    pub fn decode(&mut self, data: &[u8], pts_us: i64, out: &mut Vec<f32>) -> Result<(), String> {
        #[cfg(windows)]
        {
            self.inner.decode(data, pts_us, out)
        }
        #[cfg(not(windows))]
        {
            let _ = (data, pts_us, out);
            Err("no OS AAC decoder on this platform".into())
        }
    }

    /// Forgets the decoder state (after a seek).
    pub fn flush(&mut self) {
        #[cfg(windows)]
        self.inner.flush();
    }
}
