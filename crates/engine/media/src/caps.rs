//! Which OS decoders this system has (docs/design-media.md §3.1, M4):
//! H.264, HEVC and AAC are never bundled, so `canPlayType()`,
//! `MediaSource.isTypeSupported()` and `MediaCapabilities.decodingInfo()`
//! report them only when the OS can decode them (Media Foundation on
//! Windows, the system's FFmpeg loaded with `dlopen` on Linux), and Windows N
//! editions without the Media Feature Pack, Linux systems without FFmpeg
//! (or with a build lacking these decoders) and macOS (not implemented
//! yet) honestly say "no".
//!
//! The answer is probed **once per browser run**, in the browser process
//! at startup ([`probe`]: create each decoder, set its input type, release
//! it), and handed to every child process on its command line
//! ([`SWITCH`]), so renderers never load Media Foundation or FFmpeg and every process
//! gives the same answer. A process that was not told (single-process
//! mode, tests) probes on first use. The `RUSTOMIUM_OS_CODECS` environment
//! variable overrides the probe (`none` simulates a system without OS
//! decoders).

use std::sync::OnceLock;

/// The command-line switch that tells a child process the OS codecs:
/// `--os-codecs=h264,aac` (an empty list: none).
pub const SWITCH: &str = "--os-codecs=";

/// Environment variable overriding the probe: a [`OsCodecs::to_list`]
/// list, or `none`.
pub const ENV: &str = "RUSTOMIUM_OS_CODECS";

/// The OS decoders available.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub struct OsCodecs {
    /// H.264 / AVC video (Microsoft H264 Video Decoder MFT; FFmpeg `h264`).
    pub h264: bool,
    /// H.265 / HEVC video (the HEVC Video Extensions from the Store; FFmpeg
    /// `hevc`).
    pub hevc: bool,
    /// AAC audio, LC and HE (Microsoft AAC Audio Decoder MFT; FFmpeg `aac`).
    pub aac: bool,
}

impl OsCodecs {
    /// No OS decoders.
    pub const NONE: OsCodecs = OsCodecs {
        h264: false,
        hevc: false,
        aac: false,
    };

    /// The comma-separated list [`SWITCH`] carries (`""` for none).
    pub fn to_list(self) -> String {
        let mut v = Vec::new();
        if self.h264 {
            v.push("h264");
        }
        if self.hevc {
            v.push("hevc");
        }
        if self.aac {
            v.push("aac");
        }
        v.join(",")
    }

    /// Parses [`OsCodecs::to_list`]'s output (unknown names are ignored;
    /// `none` is the empty list).
    pub fn from_list(list: &str) -> OsCodecs {
        let mut c = OsCodecs::NONE;
        for name in list.split(',').map(str::trim) {
            match name {
                "h264" => c.h264 = true,
                "hevc" => c.hevc = true,
                "aac" => c.aac = true,
                _ => {}
            }
        }
        c
    }

    /// Whether `codec` is available.
    #[cfg(feature = "native")]
    pub fn has(self, codec: rustomium_media_native::OsCodec) -> bool {
        use rustomium_media_native::OsCodec as C;
        match codec {
            C::H264 => self.h264,
            C::Hevc => self.hevc,
            C::Aac => self.aac,
            // Bundled decoders handle these.
            C::Vp9 | C::Av1 => false,
        }
    }
}

static GLOBAL: OnceLock<OsCodecs> = OnceLock::new();

/// Sets this process's answer (from [`SWITCH`], or the browser's probe).
/// Only the first call counts; returns whether it did.
pub fn set_os_codecs(codecs: OsCodecs) -> bool {
    GLOBAL.set(codecs).is_ok()
}

/// Takes [`SWITCH`] from a child process's arguments, if present.
pub fn set_from_args(args: &[String]) {
    if let Some(list) = args.iter().find_map(|a| a.strip_prefix(SWITCH)) {
        set_os_codecs(OsCodecs::from_list(list));
    }
}

/// The OS decoders of this system: what [`set_os_codecs`] said, else
/// [`ENV`], else a [`probe`] (once).
pub fn os_codecs() -> OsCodecs {
    *GLOBAL.get_or_init(|| match std::env::var(ENV) {
        Ok(list) => OsCodecs::from_list(&list),
        Err(_) => probe(),
    })
}

/// Loads the OS decoder libraries that are loaded at run time (FFmpeg on
/// Linux) if this process's codec list says there are any: the media
/// process calls it before it enters its sandbox. Returns a line for the
/// log, if something was attempted.
pub fn preload_decoders() -> Option<String> {
    #[cfg(feature = "native")]
    {
        let codecs = os_codecs();
        if codecs == OsCodecs::NONE {
            return None;
        }
        match rustomium_media_native::preload_os_decoders()? {
            Ok(lib) => Some(format!("OS decoders: {lib}")),
            Err(e) => Some(format!("OS decoders unavailable: {e}")),
        }
    }
    #[cfg(not(feature = "native"))]
    {
        None
    }
}

/// Asks the OS which decoders exist and accept their codec (on a thread
/// of its own, so the caller's COM state is untouched). Takes a few tens
/// of milliseconds on Windows; without the `native` feature, and on other
/// systems for now, the answer is [`OsCodecs::NONE`].
pub fn probe() -> OsCodecs {
    #[cfg(feature = "native")]
    {
        use rustomium_media_native::{OsCodec, probe_os_decoder};
        let run = || {
            use rustomium_media_native::ProbeStage;
            // The framework missing altogether is said once, not per codec.
            let mut missing = false;
            let mut ok = |c: OsCodec| match probe_os_decoder(c) {
                Ok(_) => true,
                Err(e) if e.stage == ProbeStage::LoadLibrary => {
                    if !std::mem::replace(&mut missing, true) {
                        eprintln!("rustomium: media: no OS decoders (H.264, HEVC, AAC): {e}");
                    }
                    false
                }
                Err(e) => {
                    if e.stage != ProbeStage::Unsupported {
                        eprintln!("rustomium: media: no OS {c:?} decoder: {e}");
                    }
                    false
                }
            };
            OsCodecs {
                h264: ok(OsCodec::H264),
                hevc: ok(OsCodec::Hevc),
                aac: ok(OsCodec::Aac),
            }
        };
        std::thread::Builder::new()
            .name("rustomium-media-probe".into())
            .spawn(run)
            .ok()
            .and_then(|t| t.join().ok())
            .unwrap_or(OsCodecs::NONE)
    }
    #[cfg(not(feature = "native"))]
    {
        OsCodecs::NONE
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lists_round_trip() {
        let all = OsCodecs {
            h264: true,
            hevc: true,
            aac: true,
        };
        assert_eq!(all.to_list(), "h264,hevc,aac");
        assert_eq!(OsCodecs::from_list(&all.to_list()), all);
        assert_eq!(OsCodecs::NONE.to_list(), "");
        assert_eq!(OsCodecs::from_list(""), OsCodecs::NONE);
        assert_eq!(OsCodecs::from_list("none"), OsCodecs::NONE);
        assert_eq!(
            OsCodecs::from_list(" aac ,vp9,h264"),
            OsCodecs {
                h264: true,
                hevc: false,
                aac: true,
            }
        );
    }

    #[test]
    fn the_probe_matches_the_platform() {
        let c = probe();
        // Windows: Media Foundation; Linux: FFmpeg, if installed.
        let os_decoders =
            cfg!(windows) || cfg!(all(target_os = "linux", target_pointer_width = "64"));
        if !(os_decoders && cfg!(feature = "native")) {
            assert_eq!(c, OsCodecs::NONE);
        }
        eprintln!("OS codecs: {c:?}");
    }
}
