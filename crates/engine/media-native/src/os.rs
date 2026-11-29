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
//! - Linux: the system's FFmpeg (`libavcodec.so.58` to `.62`), loaded
//!   with `dlopen` at run time; without it (or without its patented
//!   decoders) creating a decoder fails the same way.
//! - Elsewhere: not available yet (VideoToolbox).
//!
//! Video input is one access unit in Annex B form (start codes, parameter
//! sets in band before key frames; `rustomium-media`'s `NalConfig`
//! converts MP4 samples). Audio input is one raw AAC frame.

use std::fmt;

use crate::OsCodec;
use crate::video::{Picture, VideoError};

#[cfg(all(target_os = "linux", target_pointer_width = "64"))]
use crate::ffmpeg::{AudioDecoder as AudioImpl, VideoDecoder as VideoImpl};
#[cfg(windows)]
use crate::mf_dec::{AudioDecoder as AudioImpl, VideoDecoder as VideoImpl};

/// Uninhabited stand-ins where there are no OS decoders.
#[cfg(not(any(windows, all(target_os = "linux", target_pointer_width = "64"))))]
mod none {
    use crate::video::{Picture, VideoError};

    pub(crate) enum VideoImpl {}
    pub(crate) enum AudioImpl {}

    impl VideoImpl {
        pub(crate) fn name(&self) -> &str {
            match *self {}
        }
        pub(crate) fn decode(
            &mut self,
            _: &[u8],
            _: i64,
            _: bool,
        ) -> Result<Vec<Picture>, VideoError> {
            match *self {}
        }
        pub(crate) fn drain(&mut self) -> Result<Vec<Picture>, VideoError> {
            match *self {}
        }
        pub(crate) fn flush(&mut self) {
            match *self {}
        }
    }

    impl AudioImpl {
        pub(crate) fn rate(&self) -> u32 {
            match *self {}
        }
        pub(crate) fn channels(&self) -> u32 {
            match *self {}
        }
        pub(crate) fn decode(&mut self, _: &[u8], _: i64, _: &mut Vec<f32>) -> Result<(), String> {
            match *self {}
        }
        pub(crate) fn flush(&mut self) {
            match *self {}
        }
    }
}
#[cfg(not(any(windows, all(target_os = "linux", target_pointer_width = "64"))))]
use none::{AudioImpl, VideoImpl};

/// An OS video decoder.
pub struct OsVideoDecoder {
    inner: VideoImpl,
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
        Self::create(codec, width, height, false)
    }

    /// A decoder for a live stream (WebRTC): pictures come out as soon as
    /// possible, without the delay of frame-parallel decoding. (Media
    /// Foundation's decoders always run in low-latency mode.)
    pub fn new_low_latency(codec: OsCodec) -> Result<OsVideoDecoder, VideoError> {
        Self::create(codec, 0, 0, true)
    }

    fn create(
        codec: OsCodec,
        width: u32,
        height: u32,
        low_latency: bool,
    ) -> Result<OsVideoDecoder, VideoError> {
        #[cfg(windows)]
        let inner = {
            let _ = low_latency;
            VideoImpl::new(codec, width, height).map_err(VideoError::Init)?
        };
        #[cfg(all(target_os = "linux", target_pointer_width = "64"))]
        let inner = {
            let _ = (width, height);
            VideoImpl::new(codec, low_latency).map_err(VideoError::Init)?
        };
        #[cfg(not(any(windows, all(target_os = "linux", target_pointer_width = "64"))))]
        let inner: VideoImpl = {
            let _ = (width, height, low_latency);
            return Err(VideoError::Init(format!(
                "no OS decoder for {codec:?} on this platform"
            )));
        };
        Ok(OsVideoDecoder { inner, codec })
    }

    /// The codec.
    pub fn codec(&self) -> OsCodec {
        self.codec
    }

    /// The OS decoder's name.
    pub fn name(&self) -> &str {
        self.inner.name()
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
        self.inner.decode(data, pts, keyframe)
    }

    /// The pictures still inside the decoder (end of stream); decoding
    /// can go on afterwards.
    pub fn drain(&mut self) -> Result<Vec<Picture>, VideoError> {
        self.inner.drain()
    }

    /// Forgets the frames in flight (the next access unit is a key frame).
    pub fn flush(&mut self) {
        self.inner.flush();
    }
}

/// An OS AAC decoder producing interleaved `f32`.
pub struct OsAudioDecoder {
    inner: AudioImpl,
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
        #[cfg(any(windows, all(target_os = "linux", target_pointer_width = "64")))]
        {
            let inner = AudioImpl::new_aac(asc, sample_rate, channels)?;
            Ok(OsAudioDecoder { inner })
        }
        #[cfg(not(any(windows, all(target_os = "linux", target_pointer_width = "64"))))]
        {
            let _ = (asc, sample_rate, channels);
            Err("no OS AAC decoder on this platform".into())
        }
    }

    /// Output sample rate (HE-AAC: the rate with SBR).
    pub fn rate(&self) -> u32 {
        self.inner.rate()
    }

    /// Output channels.
    pub fn channels(&self) -> u32 {
        self.inner.channels()
    }

    /// Decodes one raw AAC frame, appending its samples to `out`.
    pub fn decode(&mut self, data: &[u8], pts_us: i64, out: &mut Vec<f32>) -> Result<(), String> {
        self.inner.decode(data, pts_us, out)
    }

    /// Forgets the decoder state (after a seek).
    pub fn flush(&mut self) {
        self.inner.flush();
    }
}
