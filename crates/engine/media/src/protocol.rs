//! Messages between renderers, media processes and the browser
//! (docs/design-media.md §5.1).
//!
//! Three links, one per pair of processes:
//!
//! - renderer ↔ browser, inside the renderer protocol: [`MediaRequest`]
//!   (`FromRenderer::Media`) and [`MediaReply`] (`ToRenderer::Media`). The
//!   browser brokers players: it launches the renderer's media process,
//!   allocates [`PlayerKey`]s and hands the renderer a direct link to the
//!   media process.
//! - browser ↔ media process (the media process's control link):
//!   [`ToMedia`] and [`FromMedia`]. The browser creates every shared-memory
//!   ring and moves it to the media process.
//! - renderer ↔ media process (brokered by the browser):
//!   [`RendererToMedia`] (element commands) and [`MediaToRenderer`]
//!   (element state and events).
//!
//! **Player keys are capabilities.** Only the browser allocates them, for
//! one renderer connection; it tells the renderer's media process which
//! keys exist. A renderer message naming a key the browser did not create
//! for that renderer is a protocol violation (the renderer is terminated),
//! exactly like an unknown resource key in a display list (SEC-004).
//! Media processes are untrusted too: the browser drops a media process
//! that names a key it does not own.

use rustomium_ipc::os::TransferToken;
use rustomium_ipc::{Validate, ValidationError};
use rustomium_net::SiteLock;
use serde::{Deserialize, Serialize};

use crate::ring::pcm::PcmFormat;
use crate::ring::video::{MAX_SIDE, PixelFormat};

/// Names one player (one media element's pipeline) across processes.
/// Allocated by the browser only; never reused within a browser session.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct PlayerKey(pub u64);

/// Most players one renderer may have at once.
pub const MAX_PLAYERS: usize = 256;
/// Longest media URL accepted (the network service's limit).
pub const MAX_MEDIA_URL: usize = rustomium_net::protocol::MAX_URL_LENGTH;
/// Longest error message a media process may send.
pub const MAX_MESSAGE: usize = 4096;

fn check(ok: bool, reason: &str) -> Result<(), ValidationError> {
    if ok {
        Ok(())
    } else {
        Err(ValidationError::new(reason))
    }
}

// ------------------------------------------------------------------ renderer ↔ browser

/// A renderer's media request to the browser (`FromRenderer::Media`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum MediaRequest {
    /// A media element needs a player. Answered with
    /// [`MediaReply::PlayerCreated`] (after [`MediaReply::Connected`] when
    /// the media process was started for it) or
    /// [`MediaReply::PlayerRefused`].
    CreatePlayer {
        /// Echoed in the answer.
        request: u64,
    },
    /// The element is gone; the key becomes invalid. Naming a key the
    /// browser did not create for this renderer is a violation.
    DestroyPlayer {
        /// The player.
        key: PlayerKey,
    },
}

impl Validate for MediaRequest {
    fn validate(&self) -> Result<(), ValidationError> {
        // Fixed-size fields only; key ownership is checked by the host.
        Ok(())
    }
}

/// The browser's answers and notices for a renderer (`ToRenderer::Media`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum MediaReply {
    /// A (new) link to this renderer's media process; replaces any
    /// earlier one. Carries [`RendererToMedia`] / [`MediaToRenderer`].
    Connected {
        /// The renderer's end of the link.
        link: TransferToken,
    },
    /// The player for `request` exists in the media process.
    PlayerCreated {
        /// The request.
        request: u64,
        /// Its key.
        key: PlayerKey,
    },
    /// No player for `request` (too many players, or no media process).
    PlayerRefused {
        /// The request.
        request: u64,
    },
    /// The media process ended (crashed, or exited when idle): every
    /// player of this renderer is gone (`MEDIA_ERR_DECODE` for elements
    /// that were playing).
    ProcessGone {
        /// It crashed (rather than exiting normally).
        crashed: bool,
    },
}

// ------------------------------------------------------------------ browser ↔ media process

/// Messages from the browser to a media process (its control link).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ToMedia {
    /// First message.
    Init {
        /// The site lock of the renderer this process serves.
        lock: SiteLock,
        /// The process's own network connection, bound to `lock`.
        net: Option<TransferToken>,
        /// Exit after this long without players (0: never).
        idle_exit_ms: u64,
    },
    /// The link to the renderer (replaces any earlier one). The process
    /// exits when the renderer's end closes.
    Renderer {
        /// The media process's end.
        link: TransferToken,
    },
    /// The browser created `key` for the renderer.
    CreatePlayer {
        /// The player.
        key: PlayerKey,
    },
    /// The player is gone (the renderer destroyed it).
    DestroyPlayer {
        /// The player.
        key: PlayerKey,
    },
    /// The PCM ring a player asked for with [`FromMedia::NeedAudioRing`].
    AudioRing {
        /// The player.
        key: PlayerKey,
        /// The ring's shared memory.
        ring: TransferToken,
    },
    /// The frame ring a player asked for with [`FromMedia::NeedVideoRing`].
    VideoRing {
        /// The player.
        key: PlayerKey,
        /// The ring's shared memory.
        ring: TransferToken,
    },
    /// Report which OS decoders work in this process
    /// ([`FromMedia::Decoders`]).
    ProbeDecoders,
    /// Exit now.
    Shutdown,
}

/// An OS decoder that works inside the media process.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DecoderSupport {
    /// The codec (`"H264"`, `"Aac"`, ...).
    pub codec: String,
    /// The OS decoder's name.
    pub name: String,
    /// A hardware decoder.
    pub hardware: bool,
}

/// Messages from a media process to the browser.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum FromMedia {
    /// Initialized.
    Ready,
    /// A player is about to produce audio in this format: the browser
    /// creates a PCM ring, adds it to the audio service and answers with
    /// [`ToMedia::AudioRing`].
    NeedAudioRing {
        /// The player.
        key: PlayerKey,
        /// The decoded audio's format.
        format: PcmFormat,
    },
    /// A player is about to produce video frames of this size and format:
    /// the browser creates a frame ring and answers with
    /// [`ToMedia::VideoRing`].
    NeedVideoRing {
        /// The player.
        key: PlayerKey,
        /// Width in pixels.
        width: u32,
        /// Height in pixels.
        height: u32,
        /// Sample layout.
        format: PixelFormat,
    },
    /// The answer to [`ToMedia::ProbeDecoders`].
    Decoders(Vec<DecoderSupport>),
    /// The renderer broke the protocol (e.g. named a key it does not own):
    /// the browser terminates it.
    RendererViolation(String),
    /// Exiting: no players for the idle time.
    Idle,
    /// Exiting: the renderer's link closed (the renderer is gone).
    RendererGone,
}

impl Validate for FromMedia {
    fn validate(&self) -> Result<(), ValidationError> {
        match self {
            FromMedia::Ready | FromMedia::Idle | FromMedia::RendererGone => Ok(()),
            FromMedia::NeedAudioRing { format, .. } => {
                check(format.validate().is_ok(), "bad audio format")
            }
            FromMedia::NeedVideoRing { width, height, .. } => check(
                (1..=MAX_SIDE).contains(width) && (1..=MAX_SIDE).contains(height),
                "bad video size",
            ),
            FromMedia::Decoders(list) => check(
                list.len() <= 64
                    && list
                        .iter()
                        .all(|d| d.codec.len() <= 64 && d.name.len() <= 1024),
                "decoder list too large",
            ),
            FromMedia::RendererViolation(reason) => {
                check(reason.len() <= MAX_MESSAGE, "violation report too long")
            }
        }
    }
}

// ------------------------------------------------------------------ renderer ↔ media process

/// The `crossorigin` state of a media element
/// (<https://html.spec.whatwg.org/#cors-settings-attribute>).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum CorsMode {
    /// No attribute: a no-CORS request; cross-origin media plays but is
    /// opaque (tainted canvases, silent Web Audio).
    #[default]
    NoCors,
    /// `anonymous`: CORS, credentials for same-origin only.
    Anonymous,
    /// `use-credentials`: CORS with credentials.
    UseCredentials,
}

/// Commands of a renderer's media element for its player.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum RendererToMedia {
    /// Load `url` (the resource selection algorithm's choice).
    Load {
        /// The player.
        key: PlayerKey,
        /// Absolute URL (`http`, `https`, `data`, `blob` later).
        url: String,
        /// The element's `crossorigin` state.
        cors: CorsMode,
    },
    /// `play()` (after the autoplay policy allowed it).
    Play {
        /// The player.
        key: PlayerKey,
    },
    /// `pause()`.
    Pause {
        /// The player.
        key: PlayerKey,
    },
    /// Seek to `seconds`.
    Seek {
        /// The player.
        key: PlayerKey,
        /// The target time.
        seconds: f64,
    },
    /// `volume` (0–1) and `muted`.
    SetVolume {
        /// The player.
        key: PlayerKey,
        /// The volume.
        volume: f32,
        /// Muted.
        muted: bool,
    },
    /// `playbackRate` and `preservesPitch`.
    SetRate {
        /// The player.
        key: PlayerKey,
        /// The rate (0 pauses; negative rates are not supported).
        rate: f64,
        /// Keep the pitch when not 1.
        preserves_pitch: bool,
    },
}

impl RendererToMedia {
    /// The player the command is for.
    pub fn key(&self) -> PlayerKey {
        match self {
            RendererToMedia::Load { key, .. }
            | RendererToMedia::Play { key }
            | RendererToMedia::Pause { key }
            | RendererToMedia::Seek { key, .. }
            | RendererToMedia::SetVolume { key, .. }
            | RendererToMedia::SetRate { key, .. } => *key,
        }
    }
}

impl Validate for RendererToMedia {
    fn validate(&self) -> Result<(), ValidationError> {
        match self {
            RendererToMedia::Load { url, .. } => {
                check(url.len() <= MAX_MEDIA_URL, "URL too long")?;
                let parsed = rustomium_url::Url::parse(url)
                    .map_err(|_| ValidationError::new("invalid URL"))?;
                check(
                    matches!(parsed.scheme(), "http" | "https" | "data" | "blob"),
                    "unsupported media URL scheme",
                )
            }
            RendererToMedia::Play { .. } | RendererToMedia::Pause { .. } => Ok(()),
            RendererToMedia::Seek { seconds, .. } => {
                check(seconds.is_finite() && *seconds >= 0.0, "bad seek time")
            }
            RendererToMedia::SetVolume { volume, .. } => {
                check((0.0..=1.0).contains(volume), "bad volume")
            }
            // HTML allows any rate; engines support about 1/16 to 16.
            RendererToMedia::SetRate { rate, .. } => {
                check(rate.is_finite() && (0.0..=16.0).contains(rate), "bad rate")
            }
        }
    }
}

/// `HTMLMediaElement.networkState`-relevant player states and readiness
/// (<https://html.spec.whatwg.org/#ready-states>).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ReadyState {
    /// `HAVE_NOTHING`.
    Nothing,
    /// `HAVE_METADATA`.
    Metadata,
    /// `HAVE_CURRENT_DATA`.
    CurrentData,
    /// `HAVE_FUTURE_DATA`.
    FutureData,
    /// `HAVE_ENOUGH_DATA`.
    EnoughData,
}

/// `MediaError.code` (<https://html.spec.whatwg.org/#mediaerror>).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum MediaErrorCode {
    /// `MEDIA_ERR_ABORTED`.
    Aborted,
    /// `MEDIA_ERR_NETWORK`.
    Network,
    /// `MEDIA_ERR_DECODE`.
    Decode,
    /// `MEDIA_ERR_SRC_NOT_SUPPORTED`.
    SrcNotSupported,
}

impl MediaErrorCode {
    /// The DOM value.
    pub fn dom_code(self) -> u16 {
        match self {
            MediaErrorCode::Aborted => 1,
            MediaErrorCode::Network => 2,
            MediaErrorCode::Decode => 3,
            MediaErrorCode::SrcNotSupported => 4,
        }
    }
}

/// Element state and events from a player.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum MediaToRenderer {
    /// Duration and tracks are known.
    Metadata {
        /// The player.
        key: PlayerKey,
        /// Duration in seconds (`f64::INFINITY` for live streams).
        duration: f64,
        /// It has an audio track.
        audio: bool,
        /// Video size, if it has a video track.
        video: Option<(u32, u32)>,
    },
    /// The ready state changed.
    ReadyState {
        /// The player.
        key: PlayerKey,
        /// The new state.
        state: ReadyState,
    },
    /// The playback position (`timeupdate`, at most 4 Hz).
    Time {
        /// The player.
        key: PlayerKey,
        /// Seconds.
        seconds: f64,
    },
    /// Playback reached the end.
    Ended {
        /// The player.
        key: PlayerKey,
    },
    /// Loading or decoding failed.
    Error {
        /// The player.
        key: PlayerKey,
        /// The `MediaError` code.
        code: MediaErrorCode,
        /// `MediaError.message`.
        message: String,
    },
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn renderer_commands_are_validated() {
        let key = PlayerKey(1);
        let load = |url: &str| RendererToMedia::Load {
            key,
            url: url.into(),
            cors: CorsMode::NoCors,
        };
        assert!(load("https://example.com/a.mp3").validate().is_ok());
        assert!(load("data:audio/wav;base64,AAAA").validate().is_ok());
        assert!(load("file:///etc/passwd").validate().is_err());
        assert!(load("javascript:alert(1)").validate().is_err());
        assert!(load("not a url").validate().is_err());
        assert!(
            RendererToMedia::Seek {
                key,
                seconds: f64::NAN
            }
            .validate()
            .is_err()
        );
        assert!(
            RendererToMedia::Seek { key, seconds: 1.5 }
                .validate()
                .is_ok()
        );
        for (volume, ok) in [(0.0, true), (1.0, true), (1.01, false), (f32::NAN, false)] {
            let m = RendererToMedia::SetVolume {
                key,
                volume,
                muted: false,
            };
            assert_eq!(m.validate().is_ok(), ok, "{volume}");
        }
        for (rate, ok) in [
            (1.0, true),
            (0.0, true),
            (-1.0, false),
            (f64::INFINITY, false),
        ] {
            let m = RendererToMedia::SetRate {
                key,
                rate,
                preserves_pitch: true,
            };
            assert_eq!(m.validate().is_ok(), ok, "{rate}");
        }
        assert_eq!(RendererToMedia::Play { key }.key(), key);
    }

    #[test]
    fn media_process_messages_are_validated() {
        let key = PlayerKey(7);
        let audio = |sample_rate, channels| FromMedia::NeedAudioRing {
            key,
            format: PcmFormat {
                sample_rate,
                channels,
            },
        };
        assert!(audio(44_100, 2).validate().is_ok());
        assert!(audio(44_100, 0).validate().is_err());
        assert!(audio(10, 2).validate().is_err());
        let video = |width, height| FromMedia::NeedVideoRing {
            key,
            width,
            height,
            format: PixelFormat::I420,
        };
        assert!(video(1920, 1080).validate().is_ok());
        assert!(video(0, 1080).validate().is_err());
        assert!(video(1920, 9000).validate().is_err());
        assert!(
            FromMedia::RendererViolation("x".repeat(MAX_MESSAGE + 1))
                .validate()
                .is_err()
        );
    }

    #[test]
    fn messages_survive_the_wire() {
        use rustomium_ipc::wire::{decode, encode};
        let m = RendererToMedia::SetRate {
            key: PlayerKey(3),
            rate: 1.25,
            preserves_pitch: false,
        };
        assert_eq!(decode::<RendererToMedia>(&encode(&m).unwrap()).unwrap(), m);
        let m = FromMedia::NeedVideoRing {
            key: PlayerKey(u64::MAX),
            width: 640,
            height: 360,
            format: PixelFormat::P010,
        };
        assert_eq!(decode::<FromMedia>(&encode(&m).unwrap()).unwrap(), m);
        assert_eq!(MediaErrorCode::SrcNotSupported.dom_code(), 4);
    }
}
