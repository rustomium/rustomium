//! Native code of the media pipeline (decision D-24, D11): every FFI call
//! into codec libraries and OS media frameworks lives here, behind small
//! safe APIs, so that every other media crate can stay
//! `#![forbid(unsafe_code)]`.
//!
//! - [`opus`]: the bundled libopus decoder (milestone M1); [`opus_enc`]: its
//!   encoder (WebRTC v3).
//! - [`vpx`] (libvpx: VP8, VP9) and [`av1`] (rav1d): the bundled video
//!   decoders (milestone M2), producing [`video::Picture`]s.
//! - The OS decoder probe: on Windows it starts Media Foundation and
//!   activates its H.264/AAC/... decoder transforms ([`probe_os_decoder`]);
//!   on Linux it loads the system's FFmpeg (`dlopen`) and opens its
//!   decoders; elsewhere it reports [`ProbeStage::Unsupported`].
//! - [`os`]: the OS decoders themselves (milestone M4): H.264/HEVC video
//!   and AAC audio through Media Foundation on Windows and FFmpeg on Linux;
//!   elsewhere they cannot be created (VideoToolbox comes later).
//!
//! The probe runs inside the media process, so it works under that
//! process's sandbox: what fails there and why is in
//! `docs/design-media.md` §15.

// This crate is one of the few allowed to use `unsafe` (D-16 list, amended
// by D-24); every block needs a `// SAFETY:` comment. All of it is in the
// per-OS modules and the codec wrappers.

pub mod av1;
pub mod camera;
#[cfg(all(target_os = "linux", target_pointer_width = "64"))]
mod ffmpeg;
#[cfg(windows)]
mod mf;
#[cfg(windows)]
mod mf_dec;
#[cfg(windows)]
mod mf_enc;
pub mod opus;
pub mod opus_enc;
pub mod os;
pub mod video;
pub mod vpx;
pub mod vpx_enc;

use std::fmt;

/// A codec the OS may decode for us (never bundled: patent-encumbered or
/// hardware-only).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum OsCodec {
    /// H.264 / AVC video.
    H264,
    /// H.265 / HEVC video.
    Hevc,
    /// VP9 video (OS hardware decoders).
    Vp9,
    /// AV1 video (OS hardware decoders, or the Store extension).
    Av1,
    /// AAC audio (LC and HE).
    Aac,
}

impl OsCodec {
    /// Every codec, in probe order.
    pub const ALL: [OsCodec; 5] = [
        OsCodec::H264,
        OsCodec::Hevc,
        OsCodec::Vp9,
        OsCodec::Av1,
        OsCodec::Aac,
    ];

    /// Whether this is a video codec.
    pub fn is_video(self) -> bool {
        self != OsCodec::Aac
    }
}

/// An OS decoder that could be created and accepted the codec.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DecoderInfo {
    /// The codec.
    pub codec: OsCodec,
    /// The decoder's name as the OS reports it.
    pub name: String,
    /// Whether it is a hardware decoder.
    pub hardware: bool,
    /// The output formats it offers for the probe's input (`"NV12"`,
    /// `"I420"`, `"P010"`, `"f32"`, ...), best first.
    pub outputs: Vec<String>,
}

/// Where a probe stopped.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ProbeStage {
    /// No OS decoder support on this platform (yet).
    Unsupported,
    /// COM could not be initialized on the probing thread.
    ComInit,
    /// The media framework's library could not be loaded (Windows N
    /// editions without the Media Feature Pack lack `mfplat.dll`).
    LoadLibrary,
    /// The library lacks a function we need.
    Exports,
    /// The media framework did not start (`MFStartup`).
    Startup,
    /// Listing decoders failed (`MFTEnumEx`).
    Enumerate,
    /// No decoder for the codec is installed.
    NoDecoder,
    /// The decoder could not be created (`IMFActivate::ActivateObject`).
    Activate,
    /// A media type could not be created.
    MediaType,
    /// The decoder refused the codec's input type.
    InputType,
    /// The decoder offered no usable output type.
    OutputType,
}

/// Why an OS decoder probe failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProbeError {
    /// Where it failed.
    pub stage: ProbeStage,
    /// The OS error (an `HRESULT` or Win32 error code; 0 if none).
    pub code: i32,
}

impl fmt::Display for ProbeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "OS decoder probe failed at {:?}", self.stage)?;
        if self.code != 0 {
            write!(f, " (error {:#010x})", self.code as u32)?;
        }
        Ok(())
    }
}

impl std::error::Error for ProbeError {}

/// Creates the OS decoder for `codec` (software decoders first, then
/// hardware ones), gives it a minimal input type and lists its output
/// formats; everything is released again before returning. Call it from a
/// thread that may initialize COM (multithreaded apartment) on Windows.
pub fn probe_os_decoder(codec: OsCodec) -> Result<DecoderInfo, ProbeError> {
    probe(codec, &[false, true])
}

/// Like [`probe_os_decoder`], but only hardware decoders (DXVA on
/// Windows). Creating one does not open a GPU device yet; decoding with
/// it needs one (milestone M6).
pub fn probe_os_hardware_decoder(codec: OsCodec) -> Result<DecoderInfo, ProbeError> {
    probe(codec, &[true])
}

fn probe(codec: OsCodec, hardware: &[bool]) -> Result<DecoderInfo, ProbeError> {
    #[cfg(windows)]
    {
        mf::probe(codec, hardware)
    }
    #[cfg(all(target_os = "linux", target_pointer_width = "64"))]
    {
        ffmpeg::probe(codec, hardware)
    }
    #[cfg(not(any(windows, all(target_os = "linux", target_pointer_width = "64"))))]
    {
        let _ = (codec, hardware);
        Err(ProbeError {
            stage: ProbeStage::Unsupported,
            code: 0,
        })
    }
}

/// Loads the OS decoder libraries now, if they are loaded at run time
/// (FFmpeg on Linux), so that a process can do it before it enters its
/// sandbox. Returns what was loaded (`None` where nothing is loaded
/// up front), or why it could not be.
pub fn preload_os_decoders() -> Option<Result<String, String>> {
    #[cfg(all(target_os = "linux", target_pointer_width = "64"))]
    {
        Some(ffmpeg::preload())
    }
    #[cfg(not(all(target_os = "linux", target_pointer_width = "64")))]
    {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn errors_show_the_stage_and_code() {
        let e = ProbeError {
            stage: ProbeStage::Startup,
            code: 0x8007_0005_u32 as i32,
        };
        assert_eq!(
            e.to_string(),
            "OS decoder probe failed at Startup (error 0x80070005)"
        );
    }

    #[test]
    fn probe_reports_a_result_without_panicking() {
        // Machines without the codecs (Windows N, CI images, other OSes)
        // report an error; none may crash.
        for codec in OsCodec::ALL {
            match probe_os_decoder(codec) {
                Ok(info) => {
                    assert_eq!(info.codec, codec);
                    assert!(!info.outputs.is_empty(), "{info:?}");
                }
                Err(e) => eprintln!("{codec:?}: {e}"),
            }
        }
    }
}
