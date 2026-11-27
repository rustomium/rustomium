//! What this build can play through MSE, honestly: `MediaSource.isTypeSupported()`,
//! the codec string checks `canPlayType()` shares, and the
//! `MediaCapabilities.decodingInfo()` answer.
//!
//! Supported: WebM and fragmented MP4 byte streams with VP8 (WebM), VP9
//! profiles 0 and 2 (8 and 10 bit, 4:2:0), AV1 main profile (8 and 10 bit,
//! 4:2:0 or monochrome), Opus, and Vorbis (WebM); MP3 in MP4. H.264
//! (Constrained Baseline, Main, High), HEVC (Main, Main 10) and AAC (LC,
//! HE-AAC v1/v2) only where the OS decodes them ([`crate::caps`], M4):
//! elsewhere sites pick VP9/AV1 and Opus.

use crate::caps::os_codecs;
use crate::decode::{AudioCodec, decodes};
use crate::demux::aac::{mp4a_is_aac, parse_mp4a_codec};
use crate::demux::avc::parse_avc_codec;

/// Whether this build decodes video (VP8, VP9, AV1).
fn video() -> bool {
    cfg!(feature = "native")
}

/// The numeric fields of a dotted codec string after its prefix.
fn fields(rest: &str) -> Option<Vec<&str>> {
    let f: Vec<&str> = rest.split('.').collect();
    f.iter()
        .all(|x| !x.is_empty() && x.len() <= 4 && x.chars().all(|c| c.is_ascii_alphanumeric()))
        .then_some(f)
}

/// `vp09.PP.LL.DD[.CC.cp.tc.mc.FF]` (VP9 codec ISO-BMFF binding): profiles
/// 0 and 2, 8 or 10 bit, 4:2:0.
fn vp09(rest: &str) -> bool {
    let Some(f) = fields(rest) else { return false };
    if f.len() < 3 || f.len() > 8 {
        return false;
    }
    let num = |s: &str| s.parse::<u32>().ok();
    let (Some(profile), Some(_level), Some(depth)) = (num(f[0]), num(f[1]), num(f[2])) else {
        return false;
    };
    let chroma_ok = f.get(3).is_none_or(|c| matches!(num(c), Some(0 | 1)));
    matches!(profile, 0 | 2) && matches!(depth, 8 | 10) && (profile == 2 || depth == 8) && chroma_ok
}

/// `av01.P.LLT.DD[.M.CCC.cp.tc.mc.F]` (AV1 codec ISO-BMFF binding): main
/// profile, 8 or 10 bit, 4:2:0 (or monochrome).
fn av01(rest: &str) -> bool {
    let Some(f) = fields(rest) else { return false };
    if f.len() < 3 || f.len() > 9 {
        return false;
    }
    let num = |s: &str| s.parse::<u32>().ok();
    let level_ok =
        f[1].len() == 3 && f[1][..2].parse::<u32>().is_ok() && matches!(&f[1][2..], "M" | "H");
    let (Some(profile), Some(depth)) = (num(f[0]), num(f[2])) else {
        return false;
    };
    // Chroma subsampling "110" (4:2:0) with any sample position.
    let chroma_ok = f.get(4).is_none_or(|c| c.len() == 3 && c.starts_with("11"));
    profile == 0 && level_ok && matches!(depth, 8 | 10) && chroma_ok
}

/// `avc1.PPCCLL` / `avc3.PPCCLL`: a profile the OS H.264 decoders take
/// (Media Foundation: Baseline/Constrained Baseline, Main, High; 8-bit
/// 4:2:0, so not High 10, 4:2:2, 4:4:4, Extended or MVC).
pub fn avc_supported(codec: &str) -> bool {
    matches!(parse_avc_codec(codec), Some((66 | 77 | 100, _, level)) if level <= 62)
}

/// `hvc1.P.C.TL.B` / `hev1...`: Main (1) or Main 10 (2) profile, with an
/// optional profile space letter.
pub fn hevc_supported(codec: &str) -> bool {
    let lower = codec.trim().to_ascii_lowercase();
    let Some(rest) = lower
        .strip_prefix("hvc1.")
        .or_else(|| lower.strip_prefix("hev1."))
    else {
        return false;
    };
    let profile = rest.split('.').next().unwrap_or("");
    let profile = profile.trim_start_matches(['a', 'b', 'c']);
    matches!(profile, "1" | "2") && rest.split('.').count() >= 3
}

/// Whether an `mp4a` codec string is MP3 (`mp4a.69`, `mp4a.6B`,
/// `mp4a.40.34`).
fn mp4a_is_mp3(codec: &str) -> bool {
    matches!(
        parse_mp4a_codec(codec),
        Some((0x69 | 0x6B, None) | (0x40, Some(34)))
    )
}

/// What one entry of a `codecs` parameter names.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CodecKind {
    /// A video codec this build decodes.
    Video,
    /// An audio codec this build decodes.
    Audio,
}

/// Whether `codec` (one `codecs` entry, as written) is supported in
/// `container` (a MIME essence, lower case), and what it is.
pub fn codec_in(container: &str, codec: &str) -> Option<CodecKind> {
    let lower = codec.trim().to_ascii_lowercase();
    let audio = |c: AudioCodec| decodes(c).then_some(CodecKind::Audio);
    let vid = |ok: bool| (ok && video()).then_some(CodecKind::Video);
    let os = os_codecs();
    match (container, lower.as_str()) {
        ("video/mp4", c) if c.starts_with("avc1.") || c.starts_with("avc3.") => {
            vid(os.h264 && avc_supported(c))
        }
        ("video/mp4", c) if c.starts_with("hvc1.") || c.starts_with("hev1.") => {
            vid(os.hevc && hevc_supported(c))
        }
        ("video/mp4" | "audio/mp4", c) if mp4a_is_aac(c) => audio(AudioCodec::Aac),
        ("video/mp4" | "audio/mp4", c) if mp4a_is_mp3(c) => audio(AudioCodec::Mp3),
        ("video/webm" | "audio/webm", "opus") => audio(AudioCodec::Opus),
        ("video/webm" | "audio/webm", "vorbis") => audio(AudioCodec::Vorbis),
        ("video/mp4" | "audio/mp4", "opus") => audio(AudioCodec::Opus),
        ("video/webm", "vp8" | "vp8.0") => vid(true),
        ("video/webm", "vp9" | "vp9.0") => vid(true),
        ("video/webm" | "video/mp4", c) if c.starts_with("vp09.") => vid(vp09(&c[5..])),
        ("video/webm" | "video/mp4", c) if c.starts_with("av01.") => {
            // Case matters for the level's tier letter.
            vid(av01(&codec.trim()[5..]))
        }
        _ => None,
    }
}

/// The essence and `codecs` list of a MIME type (`None` for no `codecs`
/// parameter; `None` if malformed).
pub fn parse_mime(mime: &str) -> Option<(String, Option<Vec<String>>)> {
    let mut parts = mime.split(';');
    let essence = parts.next().unwrap_or("").trim().to_ascii_lowercase();
    if essence.is_empty() || !essence.contains('/') {
        return None;
    }
    let mut codecs = None;
    for p in parts {
        let Some((k, v)) = p.split_once('=') else {
            continue;
        };
        if k.trim().eq_ignore_ascii_case("codecs") {
            let v = v.trim();
            let v = v
                .strip_prefix('"')
                .and_then(|v| v.strip_suffix('"'))
                .unwrap_or(v);
            codecs = Some(
                v.split(',')
                    .map(|c| c.trim().to_owned())
                    .filter(|c| !c.is_empty())
                    .collect(),
            );
        }
    }
    Some((essence, codecs))
}

/// `MediaSource.isTypeSupported(type)`: a WebM or MP4 byte stream whose
/// codecs (if listed) this build plays. Without `codecs` the container
/// alone decides (as in Chrome and Firefox).
pub fn is_type_supported(mime: &str) -> bool {
    let Some((essence, codecs)) = parse_mime(mime) else {
        return false;
    };
    let is_video = essence.starts_with("video/");
    match essence.as_str() {
        "video/webm" | "video/mp4" if !video() => return false,
        "video/webm" | "audio/webm" | "video/mp4" | "audio/mp4" => {}
        _ => return false,
    }
    match codecs {
        None => true,
        Some(list) if list.is_empty() => false,
        Some(list) => list.iter().all(|c| match codec_in(&essence, c) {
            Some(CodecKind::Video) => is_video,
            Some(CodecKind::Audio) => true,
            None => false,
        }),
    }
}

/// `MediaCapabilities.decodingInfo()` for one video configuration:
/// `(supported, smooth)`. Smooth is what software decoding keeps up with
/// on a desktop CPU: up to 1080p at 60 fps (VP9, AV1 8-bit) or 30 fps
/// (10-bit, AV1 above 1080p30 is not promised); H.264 through the OS's
/// decoder also 4K at 30 fps.
pub fn video_decoding(mime: &str, width: u32, height: u32, framerate: f64) -> (bool, bool) {
    if !is_type_supported(mime) {
        return (false, false);
    }
    let codecs = parse_mime(mime).and_then(|(_, c)| c).unwrap_or_default();
    let high_depth = codecs.iter().any(|c| {
        let f: Vec<&str> = c.split('.').collect();
        f.get(3).is_some_and(|d| *d == "10")
    });
    let pixels = u64::from(width) * u64::from(height);
    let fps = if framerate.is_finite() && framerate > 0.0 {
        framerate
    } else {
        30.0
    };
    let max_fps = if high_depth { 30.0 } else { 60.0 };
    let h264 = codecs.iter().any(|c| parse_avc_codec(c).is_some());
    let smooth = (pixels <= 1920 * 1080 && fps <= max_fps + 0.5)
        || (h264 && pixels <= 4096 * 2304 && fps <= 30.5);
    (true, smooth)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn youtube_probes() {
        let native = cfg!(feature = "native");
        assert_eq!(
            is_type_supported(r#"video/webm; codecs="vp09.00.51.08.01.01.01.01.00""#),
            native
        );
        assert_eq!(is_type_supported(r#"video/webm; codecs="vp9""#), native);
        assert_eq!(
            is_type_supported(r#"video/mp4; codecs="av01.0.05M.08""#),
            native
        );
        assert_eq!(
            is_type_supported(r#"video/mp4; codecs="av01.0.12M.10.0.110.09.16.09.0""#),
            native
        );
        assert_eq!(is_type_supported(r#"audio/webm; codecs="opus""#), native);
        assert!(is_type_supported(r#"audio/webm; codecs="vorbis""#));
        assert_eq!(is_type_supported(r#"audio/mp4; codecs="opus""#), native);
        // OS decoders: as the system says.
        let os = os_codecs();
        assert_eq!(
            is_type_supported(r#"video/mp4; codecs="avc1.4d401e""#),
            native && os.h264
        );
        assert_eq!(
            is_type_supported(r#"audio/mp4; codecs="mp4a.40.2""#),
            os.aac
        );
        assert_eq!(
            is_type_supported(r#"video/mp4; codecs="hev1.1.6.L93.B0""#),
            native && os.hevc
        );
        assert_eq!(
            is_type_supported(r#"video/mp4; codecs="avc1.64001f, mp4a.40.2""#),
            native && os.h264 && os.aac
        );
        assert_eq!(
            is_type_supported(r#"audio/mp4; codecs="mp4a.40.5""#),
            os.aac
        );
        // Never: High 10, AAC Main, H.264 in WebM, video codecs in audio/mp4.
        assert!(!is_type_supported(r#"video/mp4; codecs="avc1.6e0028""#));
        assert!(!is_type_supported(r#"audio/mp4; codecs="mp4a.40.1""#));
        assert!(!is_type_supported(r#"video/webm; codecs="avc1.42E01E""#));
        assert!(!is_type_supported(r#"audio/mp4; codecs="avc1.42E01E""#));
        assert!(is_type_supported(r#"audio/mp4; codecs="mp4a.6B""#));
        // Profile 1 (4:4:4), 12 bit, AV1 high profile.
        assert!(!is_type_supported(r#"video/webm; codecs="vp09.01.10.08""#));
        assert!(!is_type_supported(r#"video/webm; codecs="vp09.02.10.12""#));
        assert!(!is_type_supported(r#"video/mp4; codecs="av01.1.05M.08""#));
        assert!(!is_type_supported(r#"video/mp4; codecs="av01.0.05M.12""#));
        // Video codecs in an audio type, unknown types, empty codecs.
        assert!(!is_type_supported(r#"audio/webm; codecs="vp9""#));
        assert!(!is_type_supported("video/x-matroska"));
        assert!(!is_type_supported(r#"video/webm; codecs="""#));
        assert!(!is_type_supported(""));
        assert_eq!(is_type_supported("video/webm"), native);
        assert!(is_type_supported("audio/webm"));
    }

    #[test]
    fn codec_strings() {
        for yes in [
            "avc1.42E01E",
            "avc1.42001e",
            "avc1.4D401F",
            "avc1.640028",
            "avc3.640033",
            "avc1.66.30",
            "avc1.100.40",
        ] {
            assert!(avc_supported(yes), "{yes}");
        }
        for no in [
            "avc1.6E0028",
            "avc1.7A0028",
            "avc1.F40028",
            "avc1.580028",
            "avc1.760028",
            "avc1",
            "avc1.42E0",
        ] {
            assert!(!avc_supported(no), "{no}");
        }
        for yes in ["hvc1.1.6.L93.B0", "hev1.2.4.L120.B0", "hvc1.A1.6.L93.90"] {
            assert!(hevc_supported(yes), "{yes}");
        }
        for no in ["hvc1.4.10.L120.B0", "hvc1", "hvc1.1", "avc1.1.6.L93"] {
            assert!(!hevc_supported(no), "{no}");
        }
        assert!(mp4a_is_mp3("mp4a.69") && mp4a_is_mp3("mp4a.40.34"));
        assert!(!mp4a_is_mp3("mp4a.40.2"));
    }

    #[test]
    fn decoding_info() {
        if !cfg!(feature = "native") {
            return;
        }
        let vp9 = r#"video/webm; codecs="vp09.00.40.08""#;
        assert_eq!(video_decoding(vp9, 1920, 1080, 60.0), (true, true));
        assert_eq!(video_decoding(vp9, 3840, 2160, 30.0), (true, false));
        let hdr = r#"video/webm; codecs="vp09.02.51.10.01.09.16.09.00""#;
        assert_eq!(video_decoding(hdr, 1920, 1080, 60.0), (true, false));
        let h264 = r#"video/mp4; codecs="avc1.640033""#;
        if os_codecs().h264 {
            assert_eq!(video_decoding(h264, 1920, 1080, 60.0), (true, true));
            assert_eq!(video_decoding(h264, 3840, 2160, 30.0), (true, true));
            assert_eq!(video_decoding(h264, 3840, 2160, 60.0), (true, false));
        } else {
            assert_eq!(video_decoding(h264, 640, 360, 30.0), (false, false));
        }
    }
}
