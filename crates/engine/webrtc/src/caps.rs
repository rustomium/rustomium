//! Codec and header extension capabilities: what offers and answers
//! advertise and what `RTCRtpSender/Receiver.getCapabilities()` return.
//!
//! The tables are Chrome 158's (captured from `createOffer` and
//! `getCapabilities` on Windows, see `docs/design-webrtc.md` §5): same
//! payload types, order, `a=fmtp` and `a=rtcp-fb` lines, so descriptions
//! and capability lists do not single us out. Codecs we cannot decode are
//! left out: H.264 needs the OS decoder (Media Foundation on Windows).

/// A media kind.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Kind {
    /// Audio.
    Audio,
    /// Video.
    Video,
}

impl Kind {
    /// The `m=` value and `MediaStreamTrack.kind`.
    pub fn as_str(self) -> &'static str {
        match self {
            Kind::Audio => "audio",
            Kind::Video => "video",
        }
    }

    /// Parses an `m=` kind.
    pub fn parse(s: &str) -> Option<Kind> {
        match s {
            "audio" => Some(Kind::Audio),
            "video" => Some(Kind::Video),
            _ => None,
        }
    }
}

/// A codec as an `m=` section lists it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Codec {
    /// The payload type.
    pub pt: u8,
    /// The encoding name (`opus`, `VP8`, `rtx`, …).
    pub name: &'static str,
    /// The clock rate.
    pub clock: u32,
    /// Channels (audio; `None`: not written, 1).
    pub channels: Option<u8>,
    /// The `a=fmtp` parameters.
    pub fmtp: Option<&'static str>,
    /// The `a=rtcp-fb` values.
    pub feedback: &'static [&'static str],
    /// Whether only receivers list it (`getCapabilities` of senders omit it).
    pub receive_only: bool,
    /// Whether it needs the OS H.264 decoder.
    pub h264: bool,
}

const VIDEO_FB: &[&str] = &["goog-remb", "transport-cc", "ccm fir", "nack", "nack pli"];

const fn audio(
    pt: u8,
    name: &'static str,
    clock: u32,
    channels: Option<u8>,
    fmtp: Option<&'static str>,
    feedback: &'static [&'static str],
) -> Codec {
    Codec {
        pt,
        name,
        clock,
        channels,
        fmtp,
        feedback,
        receive_only: false,
        h264: false,
    }
}

const fn video(pt: u8, name: &'static str, fmtp: Option<&'static str>) -> Codec {
    Codec {
        pt,
        name,
        clock: 90_000,
        channels: None,
        fmtp,
        feedback: VIDEO_FB,
        receive_only: false,
        h264: false,
    }
}

const fn rtx(pt: u8, apt: &'static str) -> Codec {
    Codec {
        pt,
        name: "rtx",
        clock: 90_000,
        channels: None,
        fmtp: Some(apt),
        feedback: &[],
        receive_only: false,
        h264: false,
    }
}

const fn recv_only(mut c: Codec) -> Codec {
    c.receive_only = true;
    c
}

const fn h264(mut c: Codec) -> Codec {
    c.h264 = true;
    c
}

/// Chrome's audio codecs, in offer order.
pub const AUDIO: &[Codec] = &[
    audio(
        111,
        "opus",
        48_000,
        Some(2),
        Some("minptime=10;useinbandfec=1"),
        &["transport-cc"],
    ),
    audio(63, "red", 48_000, Some(2), Some("111/111"), &[]),
    audio(9, "G722", 8_000, None, None, &[]),
    audio(0, "PCMU", 8_000, None, None, &[]),
    audio(8, "PCMA", 8_000, None, None, &[]),
    audio(13, "CN", 8_000, None, None, &[]),
    audio(110, "telephone-event", 48_000, None, None, &[]),
    audio(126, "telephone-event", 8_000, None, None, &[]),
];

/// Chrome's video codecs, in offer order (each followed by its `rtx`).
pub const VIDEO: &[Codec] = &[
    video(96, "VP8", None),
    rtx(97, "apt=96"),
    video(98, "VP9", Some("profile-id=0")),
    rtx(99, "apt=98"),
    video(100, "VP9", Some("profile-id=2")),
    rtx(101, "apt=100"),
    recv_only(video(35, "VP9", Some("profile-id=1"))),
    recv_only(rtx(36, "apt=35")),
    recv_only(video(37, "VP9", Some("profile-id=3"))),
    recv_only(rtx(38, "apt=37")),
    h264(video(
        102,
        "H264",
        Some("level-asymmetry-allowed=1;packetization-mode=1;profile-level-id=42001f"),
    )),
    h264(rtx(103, "apt=102")),
    h264(video(
        104,
        "H264",
        Some("level-asymmetry-allowed=1;packetization-mode=0;profile-level-id=42001f"),
    )),
    h264(rtx(107, "apt=104")),
    h264(video(
        108,
        "H264",
        Some("level-asymmetry-allowed=1;packetization-mode=1;profile-level-id=42e01f"),
    )),
    h264(rtx(109, "apt=108")),
    h264(video(
        114,
        "H264",
        Some("level-asymmetry-allowed=1;packetization-mode=0;profile-level-id=42e01f"),
    )),
    h264(rtx(115, "apt=114")),
    h264(video(
        116,
        "H264",
        Some("level-asymmetry-allowed=1;packetization-mode=1;profile-level-id=4d001f"),
    )),
    h264(rtx(117, "apt=116")),
    h264(video(
        39,
        "H264",
        Some("level-asymmetry-allowed=1;packetization-mode=0;profile-level-id=4d001f"),
    )),
    h264(rtx(40, "apt=39")),
    recv_only(h264(video(
        41,
        "H264",
        Some("level-asymmetry-allowed=1;packetization-mode=1;profile-level-id=f4001f"),
    ))),
    recv_only(h264(rtx(42, "apt=41"))),
    recv_only(h264(video(
        43,
        "H264",
        Some("level-asymmetry-allowed=1;packetization-mode=0;profile-level-id=f4001f"),
    ))),
    recv_only(h264(rtx(44, "apt=43"))),
    video(45, "AV1", Some("level-idx=5;profile=0;tier=0")),
    rtx(46, "apt=45"),
    recv_only(video(47, "AV1", Some("level-idx=5;profile=1;tier=0"))),
    recv_only(rtx(48, "apt=47")),
    Codec {
        feedback: &[],
        ..video(118, "red", None)
    },
    rtx(119, "apt=118"),
    Codec {
        feedback: &[],
        ..video(120, "ulpfec", None)
    },
    recv_only(Codec {
        feedback: &["goog-remb", "transport-cc"],
        ..video(49, "flexfec-03", Some("repair-window=10000000"))
    }),
];

/// Order of `RTCRtpSender.getCapabilities('video')` (Chrome lists H.264
/// before VP9 there, unlike in offers).
const SENDER_VIDEO_ORDER: &[&str] = &["VP8", "rtx", "H264", "AV1", "VP9", "red", "ulpfec"];

/// A header extension.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Extension {
    /// The id offers use.
    pub id: u8,
    /// The URI.
    pub uri: &'static str,
}

/// Chrome's audio header extensions, in offer order.
pub const AUDIO_EXTENSIONS: &[Extension] = &[
    Extension {
        id: 1,
        uri: "urn:ietf:params:rtp-hdrext:ssrc-audio-level",
    },
    Extension {
        id: 2,
        uri: "http://www.webrtc.org/experiments/rtp-hdrext/abs-send-time",
    },
    Extension {
        id: 3,
        uri: "http://www.ietf.org/id/draft-holmer-rmcat-transport-wide-cc-extensions-01",
    },
    Extension {
        id: 4,
        uri: "urn:ietf:params:rtp-hdrext:sdes:mid",
    },
];

/// Chrome's video header extensions, in offer order.
pub const VIDEO_EXTENSIONS: &[Extension] = &[
    Extension {
        id: 14,
        uri: "urn:ietf:params:rtp-hdrext:toffset",
    },
    Extension {
        id: 2,
        uri: "http://www.webrtc.org/experiments/rtp-hdrext/abs-send-time",
    },
    Extension {
        id: 13,
        uri: "urn:3gpp:video-orientation",
    },
    Extension {
        id: 3,
        uri: "http://www.ietf.org/id/draft-holmer-rmcat-transport-wide-cc-extensions-01",
    },
    Extension {
        id: 5,
        uri: "http://www.webrtc.org/experiments/rtp-hdrext/playout-delay",
    },
    Extension {
        id: 6,
        uri: "http://www.webrtc.org/experiments/rtp-hdrext/video-content-type",
    },
    Extension {
        id: 7,
        uri: "http://www.webrtc.org/experiments/rtp-hdrext/video-timing",
    },
    Extension {
        id: 8,
        uri: "http://www.webrtc.org/experiments/rtp-hdrext/color-space",
    },
    Extension {
        id: 4,
        uri: "urn:ietf:params:rtp-hdrext:sdes:mid",
    },
    Extension {
        id: 10,
        uri: "urn:ietf:params:rtp-hdrext:sdes:rtp-stream-id",
    },
    Extension {
        id: 11,
        uri: "urn:ietf:params:rtp-hdrext:sdes:repaired-rtp-stream-id",
    },
];

/// What this browser can do (the parts that vary by system).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Capabilities {
    /// The OS H.264 decoder is present.
    pub h264: bool,
}

// (Not derived: the value is `false` on some systems only.)
#[allow(clippy::derivable_impls)]
impl Default for Capabilities {
    fn default() -> Capabilities {
        Capabilities {
            // Systems with an OS H.264 decoder: Media Foundation (Windows),
            // FFmpeg (Linux, when installed; the bindings ask the probe).
            h264: cfg!(any(
                windows,
                all(target_os = "linux", target_pointer_width = "64")
            )),
        }
    }
}

impl Capabilities {
    /// The codecs of `kind` that descriptions list.
    pub fn codecs(&self, kind: Kind) -> impl Iterator<Item = &'static Codec> + '_ {
        let table = match kind {
            Kind::Audio => AUDIO,
            Kind::Video => VIDEO,
        };
        table.iter().filter(move |c| !c.h264 || self.h264)
    }

    /// The header extensions of `kind`.
    pub fn extensions(&self, kind: Kind) -> &'static [Extension] {
        match kind {
            Kind::Audio => AUDIO_EXTENSIONS,
            Kind::Video => VIDEO_EXTENSIONS,
        }
    }

    /// `getCapabilities()`: the codec list of a sender or receiver. Each
    /// distinct (name, clock, channels, fmtp) once; `rtx` once.
    pub fn capability_codecs(&self, kind: Kind, sender: bool) -> Vec<&'static Codec> {
        let mut out: Vec<&'static Codec> = Vec::new();
        for c in self.codecs(kind) {
            if sender && c.receive_only {
                continue;
            }
            if c.name == "rtx" && out.iter().any(|o| o.name == "rtx") {
                continue;
            }
            out.push(c);
        }
        if sender && kind == Kind::Video {
            out.sort_by_key(|c| {
                SENDER_VIDEO_ORDER
                    .iter()
                    .position(|n| *n == c.name)
                    .unwrap_or(usize::MAX)
            });
        }
        out
    }
}

/// The MIME type of a codec (`audio/opus`, `video/VP8`).
pub fn mime_type(kind: Kind, codec: &Codec) -> String {
    format!("{}/{}", kind.as_str(), codec.name)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn capability_lists_match_chrome() {
        let caps = Capabilities { h264: true };
        let names = |kind, sender| -> Vec<String> {
            caps.capability_codecs(kind, sender)
                .iter()
                .map(|c| {
                    format!(
                        "{}{}",
                        c.name,
                        c.fmtp.map(|f| format!(" {f}")).unwrap_or_default()
                    )
                })
                .collect()
        };
        let sender = names(Kind::Video, true);
        assert_eq!(sender[0], "VP8");
        assert_eq!(sender[1], "rtx apt=96");
        assert!(sender[2].starts_with("H264 "));
        assert_eq!(sender.len(), 13);
        assert_eq!(sender[8], "AV1 level-idx=5;profile=0;tier=0");
        assert_eq!(sender[9], "VP9 profile-id=0");
        let receiver = names(Kind::Video, false);
        assert_eq!(receiver.len(), 19);
        assert_eq!(receiver[18], "flexfec-03 repair-window=10000000");
        assert_eq!(names(Kind::Audio, true).len(), 8);
        let no_h264 = Capabilities { h264: false };
        assert!(no_h264.codecs(Kind::Video).all(|c| c.name != "H264"));
    }
}
