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
    /// An `AudioContext` needs an output: the browser creates a PCM ring
    /// mixed into the tab's audio and answers with
    /// [`MediaReply::AudioOutput`] (or [`MediaReply::AudioOutputRefused`]).
    /// No media process is involved: the renderer renders the audio.
    CreateAudioOutput {
        /// Echoed in the answer; names the output afterwards.
        request: u64,
        /// The context's rate and channels.
        format: crate::ring::pcm::PcmFormat,
    },
    /// The context closed: stop mixing its ring.
    DestroyAudioOutput {
        /// The [`MediaRequest::CreateAudioOutput`] request.
        request: u64,
    },
    /// `createMediaElementSource()`: the player's audio goes to the
    /// renderer's audio graph instead of the audio service, from now on
    /// (each of its PCM rings arrives as [`MediaReply::CapturedAudio`]).
    CaptureAudio {
        /// The element's player.
        key: PlayerKey,
    },
}

impl Validate for MediaRequest {
    fn validate(&self) -> Result<(), ValidationError> {
        // Fixed-size fields; key ownership is checked by the host.
        match self {
            MediaRequest::CreateAudioOutput { format, .. } => {
                check(format.validate().is_ok(), "bad audio output format")
            }
            _ => Ok(()),
        }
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
    /// The PCM ring for [`MediaRequest::CreateAudioOutput`]: the renderer
    /// writes the context's output into it.
    AudioOutput {
        /// The request.
        request: u64,
        /// The ring's shared memory.
        ring: TransferToken,
        /// The audio service's latency after the ring, in µs.
        latency_us: u64,
    },
    /// No output for [`MediaRequest::CreateAudioOutput`] (too many, or no
    /// audio service): the context renders silently.
    AudioOutputRefused {
        /// The request.
        request: u64,
    },
    /// A PCM ring of a captured player ([`MediaRequest::CaptureAudio`]):
    /// the renderer reads it (replacing any earlier one of the player).
    CapturedAudio {
        /// The player.
        key: PlayerKey,
        /// The ring's shared memory (the renderer is its consumer).
        ring: TransferToken,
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
    /// A capture source the browser granted the renderer (WebRTC v3): its
    /// ring and geometry. The id is the renderer's name for it.
    CaptureSource {
        /// The source id.
        source: u64,
        /// The ring's shared memory.
        ring: TransferToken,
        /// Its geometry.
        layout: crate::capture::SourceRing,
    },
    /// A capture source ended (stopped, revoked, device gone).
    CaptureEnded {
        /// The source id.
        source: u64,
    },
    /// Report which OS decoders work in this process
    /// ([`FromMedia::Decoders`]).
    ProbeDecoders,
    /// Performance tracing: start, or send what was recorded as
    /// [`FromMedia::Trace`] chunks.
    Trace(rustomium_base::trace::Control),
    /// The answer to [`FromMedia::Fence`]: everything the browser sent
    /// before the question has been received.
    Fence,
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
    /// Asks for a [`ToMedia::Fence`]. The renderer's link and the browser's
    /// are not ordered with each other: a command for a player can come in
    /// before the player itself. After the answer it must be known.
    Fence,
    /// Exiting: no players for the idle time.
    Idle,
    /// Exiting: the renderer's link closed (the renderer is gone).
    RendererGone,
    /// What the process recorded, answering [`ToMedia::Trace`].
    Trace(Box<rustomium_base::trace::ProcessTrace>),
}

impl Validate for FromMedia {
    fn validate(&self) -> Result<(), ValidationError> {
        match self {
            FromMedia::Ready | FromMedia::Fence | FromMedia::Idle | FromMedia::RendererGone => {
                Ok(())
            }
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
            FromMedia::Trace(t) => t.check().map_err(ValidationError::new),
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

/// The `preload` state of a media element
/// (<https://html.spec.whatwg.org/#attr-media-preload>).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Preload {
    /// `none`: fetch nothing until playback is asked for.
    None,
    /// `metadata`: fetch the metadata and a little data, then suspend.
    #[default]
    Metadata,
    /// `auto` (or `""`): download as much as is useful.
    Auto,
}

impl Preload {
    /// Parses the attribute value (`None`: attribute absent; HTML's
    /// missing and invalid value default is `metadata`, as in Chrome and
    /// Firefox).
    pub fn parse(value: Option<&str>) -> Preload {
        match value.map(|v| v.trim().to_ascii_lowercase()) {
            Some(v) if v == "none" => Preload::None,
            Some(v) if v.is_empty() || v == "auto" => Preload::Auto,
            _ => Preload::Metadata,
        }
    }

    /// The IDL value.
    pub fn as_str(self) -> &'static str {
        match self {
            Preload::None => "none",
            Preload::Metadata => "metadata",
            Preload::Auto => "auto",
        }
    }
}

/// Most tracks of a [`RendererToMedia::LoadStream`].
pub const MAX_STREAM_TRACKS: usize = 16;

/// A track of a `MediaStream` a media element plays (`srcObject`): a
/// remote WebRTC track, named by its receiving section's token (the media
/// process subscribes to it on its own site-locked network connection,
/// `docs/design-webrtc.md` §3.3), or a local capture source (WebRTC v3).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct StreamTrack {
    /// Audio or video.
    pub kind: rustomium_net::rtc_protocol::MediaKind,
    /// Where it comes from.
    pub source: TrackSource,
    /// The track is enabled (`MediaStreamTrack.enabled`; a disabled track
    /// renders silence or black).
    pub enabled: bool,
}

/// Where a [`StreamTrack`]'s media comes from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum TrackSource {
    /// A remote track: its receiving section's token.
    Remote(rustomium_net::rtc_protocol::TrackToken),
    /// A capture source the browser granted the renderer (its id).
    Capture(u64),
}

/// A codec a sender may encode (the negotiated ones, in the answer's order
/// of preference).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SendCodec {
    /// The negotiated payload type.
    pub pt: u8,
    /// The encoding name (`opus`, `VP8`, `VP9`, `H264`, ...).
    pub name: String,
    /// The RTP clock rate.
    pub clock: u32,
    /// Audio channels of the format.
    pub channels: Option<u8>,
    /// `a=fmtp`.
    pub fmtp: Option<String>,
}

/// `RTCRtpEncodingParameters` a sender applies.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct SendEncoding {
    /// `active`.
    pub active: bool,
    /// `maxBitrate` (bit/s).
    pub max_bitrate: Option<u32>,
    /// `maxFramerate`.
    pub max_framerate: Option<f64>,
    /// `scaleResolutionDownBy` (≥ 1).
    pub scale_down: f64,
    /// `degradationPreference` is `maintain-resolution`: a low bitrate
    /// lowers quality or frame rate, never the size.
    pub maintain_resolution: bool,
}

impl Default for SendEncoding {
    fn default() -> SendEncoding {
        SendEncoding {
            active: true,
            max_bitrate: None,
            max_framerate: None,
            scale_down: 1.0,
            maintain_resolution: false,
        }
    }
}

/// Most codecs of a [`RendererToMedia::Send`].
pub const MAX_SEND_CODECS: usize = 64;
/// Most senders of one renderer.
pub const MAX_SENDERS: usize = 512;

/// Commands of a renderer's media element for its player.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum RendererToMedia {
    /// Load `url` (the resource selection algorithm's candidate); replaces
    /// whatever the player had. Events carry `load` so the renderer can
    /// drop those of an earlier load.
    Load {
        /// The player.
        key: PlayerKey,
        /// Identifies this load in the player's events.
        load: u64,
        /// Absolute URL (`http`, `https`, `data`).
        url: String,
        /// The element's `crossorigin` state.
        cors: CorsMode,
        /// The document's origin (ASCII serialization; empty: opaque).
        origin: String,
        /// The `Referer` to send.
        referrer: Option<String>,
        /// How much to fetch before playback is asked for.
        preload: Preload,
        /// The element is a `<video>`: its video track is decoded (an
        /// `<audio>` element plays only the audio of a video file).
        video: bool,
        /// Play once enough data is there (autoplay, or `play()` before the
        /// load).
        play: bool,
        /// `url` is a `MediaSource` object URL: nothing is fetched, the
        /// page appends the media ([`RendererToMedia::Mse`]).
        mse: bool,
        /// What redirects are checked against (the document's Content
        /// Security Policy).
        #[serde(default)]
        csp: Option<Box<rustomium_csp::Guard>>,
    },
    /// Play a `MediaStream` (`srcObject`) as load `load`: live media, no
    /// duration, not seekable (replaces whatever the player had).
    LoadStream {
        /// The player.
        key: PlayerKey,
        /// Identifies this load in the player's events.
        load: u64,
        /// The stream's tracks (the first audio and video ones play).
        tracks: Vec<StreamTrack>,
        /// The element is a `<video>`.
        video: bool,
        /// Play at once (autoplay, or `play()` before the load).
        play: bool,
    },
    /// The stream of load `load` gained or lost tracks, or one was
    /// enabled or disabled.
    StreamTracks {
        /// The player.
        key: PlayerKey,
        /// The load.
        load: u64,
        /// All its tracks now.
        tracks: Vec<StreamTrack>,
    },
    /// A `MediaSource` command of the load `load` (ignored for other
    /// loads, and when the load is not a `MediaSource` one).
    Mse {
        /// The player.
        key: PlayerKey,
        /// The load the media source is attached to.
        load: u64,
        /// The command.
        cmd: MseCommand,
    },
    /// Forget the resource (the element was emptied).
    Reset {
        /// The player.
        key: PlayerKey,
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
    /// The `preload` attribute changed.
    SetPreload {
        /// The player.
        key: PlayerKey,
        /// The new state.
        preload: Preload,
    },
    /// The `loop` attribute changed.
    SetLoop {
        /// The player.
        key: PlayerKey,
        /// Loop at the end.
        looping: bool,
    },
    /// The element's document became hidden or visible (§7): a hidden
    /// player stops decoding video (audio continues) and resumes from the
    /// current position when shown again.
    SetVisible {
        /// The player.
        key: PlayerKey,
        /// The page is visible.
        visible: bool,
    },
    /// Report each presented video frame ([`PlayerEvent::Frame`]) or stop
    /// (`requestVideoFrameCallback()` has callbacks waiting).
    WatchFrames {
        /// The player.
        key: PlayerKey,
        /// Report frames.
        watch: bool,
    },
    /// Copy the current video frame as RGBA (`drawImage(video)`,
    /// `createImageBitmap(video)`); answered with
    /// [`PlayerEvent::FrameGrab`].
    GrabFrame {
        /// The player.
        key: PlayerKey,
        /// Echoed in the answer.
        request: u64,
    },
    /// Start or reconfigure an `RTCRtpSender` (WebRTC v3): encode capture
    /// source `source` (none: send nothing) with the first codec of
    /// `codecs` this process can encode and publish the frames with the
    /// sending section's `token`. A sender is the renderer's own number,
    /// not a player key.
    Send {
        /// The renderer's sender id.
        sender: u64,
        /// The sending section's token ([`rustomium_net::rtc_protocol::RtcEvent::Sender`]).
        token: rustomium_net::rtc_protocol::TrackToken,
        /// Audio or video.
        kind: rustomium_net::rtc_protocol::MediaKind,
        /// The capture source (`replaceTrack(null)`: none).
        source: Option<u64>,
        /// The track is enabled (else black frames or silence are sent).
        enabled: bool,
        /// The negotiated codecs, preferred first.
        codecs: Vec<SendCodec>,
        /// The encoding parameters.
        encoding: SendEncoding,
        /// The track's id (`media-source` `trackIdentifier`).
        track_id: String,
    },
    /// Stop a sender (`stop()`, the transceiver stopped, the connection
    /// closed).
    StopSend {
        /// The renderer's sender id.
        sender: u64,
    },
    /// A local audio source the renderer feeds itself (a Web Audio
    /// `MediaStreamAudioDestinationNode`'s track) with [`Self::SourceAudio`]:
    /// senders and stream players take it as they take a capture source.
    /// Ignored if `source` names an existing source.
    PushSource {
        /// The source id (the renderer's choice).
        source: u64,
    },
    /// Audio of a [`Self::PushSource`] source: 48 kHz mono, at most
    /// [`MAX_PUSHED_SAMPLES`].
    SourceAudio {
        /// The source.
        source: u64,
        /// The samples.
        samples: Vec<f32>,
    },
    /// A local video source the renderer feeds itself (a canvas's or a
    /// media element's `captureStream()` track) with [`Self::SourceVideo`].
    /// Ignored if `source` names an existing source.
    PushVideo {
        /// The source id (the renderer's choice).
        source: u64,
    },
    /// A picture of a [`Self::PushVideo`] source: packed I420, even sides
    /// of at most [`MAX_PUSHED_SIDE`].
    SourceVideo {
        /// The source.
        source: u64,
        /// Width in pixels.
        width: u32,
        /// Height in pixels.
        height: u32,
        /// The Y, U and V planes back to back.
        data: Vec<u8>,
    },
    /// A media job of the renderer (a `MediaRecorder`, WebCodecs codecs):
    /// runs beside the players; its events come back as
    /// [`PlayerEvent::Job`] of player `key`.
    Job {
        /// The player (any of the renderer's: the job runs beside it).
        key: PlayerKey,
        /// The renderer's job id.
        job: u64,
        /// What to do.
        cmd: crate::jobs::JobCommand,
    },
    /// A [`Self::PushSource`] source ended (its subscribers see it close).
    EndSource {
        /// The source.
        source: u64,
    },
    /// Part of a compressed audio file to decode whole
    /// (`decodeAudioData`); the file is decoded once `last` arrives and
    /// answered with [`PlayerEvent::AudioDecoded`] chunks.
    DecodeAudio {
        /// The player (any of the renderer's: the decoder runs beside it).
        key: PlayerKey,
        /// Identifies the file.
        request: u64,
        /// The next bytes (at most [`MAX_DECODE_CHUNK`]).
        bytes: Vec<u8>,
        /// This is the end of the file.
        last: bool,
    },
}

/// Most bytes of a [`RendererToMedia::DecodeAudio`] chunk.
pub const MAX_DECODE_CHUNK: usize = 4 << 20;
/// Largest file `decodeAudioData` may send.
pub const MAX_DECODE_FILE: usize = 512 << 20;
/// Most samples in one [`RendererToMedia::SourceAudio`] (100 ms).
pub const MAX_PUSHED_SAMPLES: usize = 4800;

/// Most [`RendererToMedia::PushSource`] sources of a renderer.
pub const MAX_PUSHED_SOURCES: usize = 64;

/// Longest side of a [`RendererToMedia::SourceVideo`] picture.
pub const MAX_PUSHED_SIDE: u32 = 4096;

/// Most samples in one [`PlayerEvent::AudioDecoded`] chunk.
pub const MAX_DECODED_CHUNK: usize = 1 << 21;

impl RendererToMedia {
    /// The player the command is for.
    pub fn key(&self) -> PlayerKey {
        match self {
            RendererToMedia::Load { key, .. }
            | RendererToMedia::LoadStream { key, .. }
            | RendererToMedia::StreamTracks { key, .. }
            | RendererToMedia::Reset { key }
            | RendererToMedia::Play { key }
            | RendererToMedia::Pause { key }
            | RendererToMedia::Seek { key, .. }
            | RendererToMedia::SetVolume { key, .. }
            | RendererToMedia::SetRate { key, .. }
            | RendererToMedia::SetPreload { key, .. }
            | RendererToMedia::SetLoop { key, .. }
            | RendererToMedia::SetVisible { key, .. }
            | RendererToMedia::GrabFrame { key, .. }
            | RendererToMedia::WatchFrames { key, .. }
            | RendererToMedia::DecodeAudio { key, .. }
            | RendererToMedia::Job { key, .. }
            | RendererToMedia::Mse { key, .. } => *key,
            // Not a player's (handled before players are looked up).
            RendererToMedia::Send { .. }
            | RendererToMedia::StopSend { .. }
            | RendererToMedia::PushSource { .. }
            | RendererToMedia::SourceAudio { .. }
            | RendererToMedia::PushVideo { .. }
            | RendererToMedia::SourceVideo { .. }
            | RendererToMedia::EndSource { .. } => PlayerKey(0),
        }
    }
}

impl Validate for RendererToMedia {
    fn validate(&self) -> Result<(), ValidationError> {
        match self {
            RendererToMedia::Load {
                url,
                origin,
                referrer,
                ..
            } => {
                check(url.len() <= MAX_MEDIA_URL, "URL too long")?;
                check(origin.len() <= MAX_MEDIA_URL, "origin too long")?;
                check(
                    referrer.as_ref().is_none_or(|r| r.len() <= MAX_MEDIA_URL),
                    "referrer too long",
                )?;
                let parsed = rustomium_url::Url::parse(url)
                    .map_err(|_| ValidationError::new("invalid URL"))?;
                check(
                    matches!(parsed.scheme(), "http" | "https" | "data" | "blob"),
                    "unsupported media URL scheme",
                )
            }
            RendererToMedia::LoadStream { tracks, .. }
            | RendererToMedia::StreamTracks { tracks, .. } => {
                check(tracks.len() <= MAX_STREAM_TRACKS, "too many stream tracks")
            }
            RendererToMedia::Reset { .. }
            | RendererToMedia::Play { .. }
            | RendererToMedia::Pause { .. }
            | RendererToMedia::SetPreload { .. }
            | RendererToMedia::SetLoop { .. }
            | RendererToMedia::SetVisible { .. }
            | RendererToMedia::WatchFrames { .. }
            | RendererToMedia::GrabFrame { .. } => Ok(()),
            RendererToMedia::Seek { seconds, .. } => {
                check(seconds.is_finite() && *seconds >= 0.0, "bad seek time")
            }
            RendererToMedia::Mse { cmd, .. } => cmd.validate(),
            RendererToMedia::Send {
                codecs,
                encoding,
                track_id,
                ..
            } => {
                check(codecs.len() <= MAX_SEND_CODECS, "too many codecs")?;
                check(
                    codecs.iter().all(|c| {
                        c.pt < 128
                            && !c.name.is_empty()
                            && c.name.len() <= 32
                            && c.clock > 0
                            && c.fmtp.as_ref().is_none_or(|f| f.len() <= 1024)
                    }),
                    "bad send codec",
                )?;
                check(track_id.len() <= 64, "bad track id")?;
                check(
                    encoding.scale_down.is_finite()
                        && encoding.scale_down >= 1.0
                        && encoding.scale_down <= 1024.0
                        && encoding
                            .max_framerate
                            .is_none_or(|f| f.is_finite() && f >= 0.0),
                    "bad encoding",
                )
            }
            RendererToMedia::StopSend { .. }
            | RendererToMedia::PushSource { .. }
            | RendererToMedia::PushVideo { .. }
            | RendererToMedia::EndSource { .. } => Ok(()),
            RendererToMedia::SourceVideo {
                width,
                height,
                data,
                ..
            } => check(
                (2..=MAX_PUSHED_SIDE).contains(width)
                    && (2..=MAX_PUSHED_SIDE).contains(height)
                    && width % 2 == 0
                    && height % 2 == 0
                    && crate::ring::video::frame_bytes(*width, *height, PixelFormat::I420)
                        == Some(data.len()),
                "bad source video",
            ),
            RendererToMedia::Job { cmd, .. } => cmd.validate(),
            RendererToMedia::SourceAudio { samples, .. } => check(
                samples.len() <= MAX_PUSHED_SAMPLES && samples.iter().all(|v| v.is_finite()),
                "bad source audio",
            ),
            RendererToMedia::DecodeAudio { bytes, .. } => {
                check(bytes.len() <= MAX_DECODE_CHUNK, "decode chunk too large")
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

/// `HTMLMediaElement.readyState` (<https://html.spec.whatwg.org/#ready-states>).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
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

impl ReadyState {
    /// The DOM value.
    pub fn dom_value(self) -> u16 {
        match self {
            ReadyState::Nothing => 0,
            ReadyState::Metadata => 1,
            ReadyState::CurrentData => 2,
            ReadyState::FutureData => 3,
            ReadyState::EnoughData => 4,
        }
    }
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

/// What the download is doing (for `progress`, `suspend`, `stalled` and
/// `networkState`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum NetworkActivity {
    /// Bytes are arriving (`progress`).
    Progress,
    /// Paused: enough is buffered, or `preload` says so (`suspend`).
    Suspended,
    /// Waiting for data that does not come (`stalled`).
    Stalled,
    /// The whole resource is downloaded.
    Complete,
}

/// Most RGBA bytes a [`PlayerEvent::FrameGrab`] may carry (larger frames
/// are scaled down before sending).
pub const MAX_GRAB_BYTES: usize = 32 * 1024 * 1024;

/// A video frame copied out for a canvas.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GrabbedFrame {
    /// Width in pixels.
    pub width: u32,
    /// Height in pixels.
    pub height: u32,
    /// Presentation time, µs (the renderer caches per frame).
    pub pts_us: i64,
    /// Non-premultiplied RGBA8, `width * height * 4` bytes.
    #[serde(with = "rustomium_base::bulk")]
    pub rgba: Vec<u8>,
}

/// Most ranges a `Buffered` event may list.
pub const MAX_RANGES: usize = 64;

/// One event of a player.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum PlayerEvent {
    /// Duration and tracks are known.
    Metadata {
        /// Duration in seconds (`f64::INFINITY`: unknown or live).
        duration: f64,
        /// The media can be seeked anywhere in [0, duration].
        seekable: bool,
        /// Video size, if it has a video track.
        video: Option<(u32, u32)>,
    },
    /// The ready state changed.
    ReadyState(ReadyState),
    /// The playback position (`timeupdate`; at most 4 Hz while playing).
    Time {
        /// Seconds.
        seconds: f64,
        /// The position advances (playing, not waiting).
        advancing: bool,
    },
    /// A seek finished at `seconds`.
    Seeked {
        /// Seconds.
        seconds: f64,
    },
    /// Playback wrapped around to the start (`loop`).
    Looped,
    /// Playback reached the end.
    Ended,
    /// What the download does.
    Network(NetworkActivity),
    /// Buffered time ranges (sorted, disjoint, in seconds).
    Buffered(Vec<(f64, f64)>),
    /// The duration changed (it was unknown and the end was found).
    Duration(f64),
    /// The video's display size changed (`resize`; also sent after
    /// `Metadata` when the first frame's size differs from the container's).
    VideoSize {
        /// Width in CSS pixels at 1x (display aspect applied).
        width: u32,
        /// Height.
        height: u32,
    },
    /// Video frame counters for `getVideoPlaybackQuality()` (sent with
    /// `Time` updates while they change).
    Quality {
        /// Frames decoded and presented or dropped since the load.
        total: u64,
        /// Frames dropped (late) since the load.
        dropped: u64,
    },
    /// A video frame was presented (while watched:
    /// [`RendererToMedia::WatchFrames`]).
    Frame {
        /// Frames presented by the player so far (increasing).
        presented: u64,
        /// The frame's media time, microseconds.
        pts_us: i64,
        /// Its pixel size.
        width: u32,
        /// Height.
        height: u32,
    },
    /// The answer to [`RendererToMedia::GrabFrame`] (`None`: no frame yet,
    /// or no video track).
    FrameGrab {
        /// The request.
        request: u64,
        /// The frame.
        frame: Option<GrabbedFrame>,
    },
    /// The media source's state after a command (`MediaSource` loads).
    Mse(MseReport),
    /// Decoded audio for [`RendererToMedia::DecodeAudio`]: interleaved
    /// samples, in order; the one with `last` ends the answer (`error`:
    /// the file could not be decoded).
    AudioDecoded {
        /// The request.
        request: u64,
        /// The file's rate and channels.
        format: crate::ring::pcm::PcmFormat,
        /// Interleaved samples (at most [`MAX_DECODED_CHUNK`]).
        samples: Vec<f32>,
        /// The answer is complete.
        last: bool,
        /// Why decoding failed.
        error: Option<String>,
    },
    /// An event of the renderer's media job `job`
    /// ([`RendererToMedia::Job`]).
    Job {
        /// The job.
        job: u64,
        /// What happened.
        event: crate::jobs::JobEvent,
    },
    /// Loading or decoding failed.
    Error {
        /// The `MediaError` code.
        code: MediaErrorCode,
        /// `MediaError.message`.
        message: String,
    },
}

/// An event of player `key` for its load `load`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MediaToRenderer {
    /// The player.
    pub key: PlayerKey,
    /// The [`RendererToMedia::Load`] the event belongs to (0: none).
    pub load: u64,
    /// The event.
    pub event: PlayerEvent,
}

fn time_ok(t: f64) -> bool {
    t.is_finite() && t >= 0.0
}

impl Validate for MediaToRenderer {
    fn validate(&self) -> Result<(), ValidationError> {
        match &self.event {
            PlayerEvent::Metadata {
                duration, video, ..
            } => {
                check(
                    time_ok(*duration) || *duration == f64::INFINITY,
                    "bad duration",
                )?;
                check(
                    video.is_none_or(|(w, h)| {
                        (1..=MAX_SIDE).contains(&w) && (1..=MAX_SIDE).contains(&h)
                    }),
                    "bad video size",
                )
            }
            PlayerEvent::Duration(d) => check(time_ok(*d) || *d == f64::INFINITY, "bad duration"),
            PlayerEvent::Time { seconds, .. } | PlayerEvent::Seeked { seconds } => {
                check(time_ok(*seconds), "bad time")
            }
            PlayerEvent::Buffered(ranges) => {
                check(ranges.len() <= MAX_RANGES, "too many ranges")?;
                let mut last = 0.0;
                for &(a, b) in ranges {
                    check(
                        time_ok(a) && time_ok(b) && a <= b && a >= last,
                        "bad ranges",
                    )?;
                    last = b;
                }
                Ok(())
            }
            PlayerEvent::Error { message, .. } => {
                check(message.len() <= MAX_MESSAGE, "error message too long")
            }
            PlayerEvent::VideoSize { width, height } => check(
                (1..=MAX_SIDE).contains(width) && (1..=MAX_SIDE).contains(height),
                "bad video size",
            ),
            PlayerEvent::Quality { total, dropped } => {
                check(dropped <= total, "more dropped than total frames")
            }
            PlayerEvent::Frame { width, height, .. } => {
                check(*width <= MAX_SIDE && *height <= MAX_SIDE, "bad frame size")
            }
            PlayerEvent::FrameGrab { frame, .. } => check(
                frame.as_ref().is_none_or(|f| {
                    (1..=MAX_SIDE).contains(&f.width)
                        && (1..=MAX_SIDE).contains(&f.height)
                        && f.rgba.len() <= MAX_GRAB_BYTES
                        && f.rgba.len() as u64 == u64::from(f.width) * u64::from(f.height) * 4
                }),
                "bad grabbed frame",
            ),
            PlayerEvent::Mse(report) => report.validate(),
            PlayerEvent::AudioDecoded {
                format,
                samples,
                error,
                ..
            } => {
                check(
                    samples.len() <= MAX_DECODED_CHUNK,
                    "decoded chunk too large",
                )?;
                check(
                    error.as_ref().is_none_or(|e| e.len() <= MAX_MESSAGE),
                    "error message too long",
                )?;
                check(
                    error.is_some() || format.validate().is_ok(),
                    "bad decoded format",
                )
            }
            PlayerEvent::Job { event, .. } => event.validate(),
            PlayerEvent::ReadyState(_)
            | PlayerEvent::Looped
            | PlayerEvent::Ended
            | PlayerEvent::Network(_) => Ok(()),
        }
    }
}

// ------------------------------------------------------------------ Media Source Extensions

/// Most bytes of one [`MseCommand::Append`] chunk (larger appends are
/// split by the renderer).
pub const MAX_APPEND_CHUNK: usize = 4 << 20;
/// Longest MIME type accepted in MSE commands.
pub const MAX_MIME: usize = 256;
/// Most source buffers of one media source.
pub const MAX_SOURCE_BUFFERS: usize = 8;

/// `SourceBuffer.mode` (<https://w3c.github.io/media-source/#dom-appendmode>).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum AppendMode {
    /// `"segments"`: the media's timestamps place the frames.
    #[default]
    Segments,
    /// `"sequence"`: frames follow each other in append order.
    Sequence,
}

/// The error of `MediaSource.endOfStream(error)`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum EndOfStreamError {
    /// `"network"`.
    Network,
    /// `"decode"`.
    Decode,
}

/// A `MediaSource`/`SourceBuffer` operation for the media process (W3C
/// Media Source Extensions); source buffers are numbered by the renderer.
/// Bytes are parsed (and all untrusted media handled) in the media
/// process; it answers with [`PlayerEvent::Mse`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum MseCommand {
    /// `addSourceBuffer(type)` (the renderer checked the type).
    AddSourceBuffer {
        /// The new buffer's number.
        id: u32,
        /// Its MIME type with `codecs`.
        mime: String,
    },
    /// `removeSourceBuffer()`.
    RemoveSourceBuffer {
        /// The buffer.
        id: u32,
    },
    /// Bytes of `appendBuffer()`; one append may come in several chunks,
    /// answered (with `seq`) after the last.
    Append {
        /// The buffer.
        id: u32,
        /// The append's number (echoed in the answer).
        seq: u64,
        /// At most [`MAX_APPEND_CHUNK`] bytes.
        data: Vec<u8>,
        /// The last chunk of the append.
        last: bool,
    },
    /// `abort()`: the parser drops partial input.
    Abort {
        /// The buffer.
        id: u32,
    },
    /// `remove(start, end)`, answered with `seq`.
    Remove {
        /// The buffer.
        id: u32,
        /// The operation's number.
        seq: u64,
        /// Start, seconds.
        start: f64,
        /// End, seconds (may be +∞).
        end: f64,
    },
    /// `mode` changed.
    SetMode {
        /// The buffer.
        id: u32,
        /// The mode.
        mode: AppendMode,
    },
    /// `timestampOffset` was set.
    SetTimestampOffset {
        /// The buffer.
        id: u32,
        /// Seconds.
        offset: f64,
    },
    /// `appendWindowStart`/`appendWindowEnd` changed (or were reset by
    /// `abort()`).
    SetAppendWindow {
        /// The buffer.
        id: u32,
        /// Start, seconds.
        start: f64,
        /// End, seconds (may be +∞).
        end: f64,
    },
    /// `changeType(type)`.
    ChangeType {
        /// The buffer.
        id: u32,
        /// The new MIME type.
        mime: String,
    },
    /// `MediaSource.duration` was set (finite ≥ 0, or +∞); answered with
    /// `done = (u32::MAX, seq)`.
    SetDuration {
        /// Seconds.
        duration: f64,
        /// The operation's number.
        seq: u64,
    },
    /// `endOfStream()`, with its error if any.
    EndOfStream(Option<EndOfStreamError>),
    /// `setLiveSeekableRange()` (`None`: `clearLiveSeekableRange()`).
    LiveSeekable(Option<(f64, f64)>),
}

fn mse_time_ok(t: f64) -> bool {
    !t.is_nan() && t >= 0.0
}

impl Validate for MseCommand {
    fn validate(&self) -> Result<(), ValidationError> {
        match self {
            MseCommand::AddSourceBuffer { mime, .. } | MseCommand::ChangeType { mime, .. } => {
                check(mime.len() <= MAX_MIME, "MIME type too long")
            }
            MseCommand::Append { data, .. } => {
                check(data.len() <= MAX_APPEND_CHUNK, "append chunk too large")
            }
            MseCommand::Remove { start, end, .. } => check(
                start.is_finite() && mse_time_ok(*start) && mse_time_ok(*end) && start <= end,
                "bad remove range",
            ),
            MseCommand::SetTimestampOffset { offset, .. } => {
                check(offset.is_finite(), "bad timestamp offset")
            }
            MseCommand::SetAppendWindow { start, end, .. } => check(
                start.is_finite() && mse_time_ok(*start) && mse_time_ok(*end) && start < end,
                "bad append window",
            ),
            MseCommand::SetDuration { duration, .. } => {
                check(mse_time_ok(*duration), "bad duration")
            }
            MseCommand::LiveSeekable(Some((a, b))) => check(
                a.is_finite() && b.is_finite() && *a >= 0.0 && a <= b,
                "bad live seekable range",
            ),
            MseCommand::RemoveSourceBuffer { .. }
            | MseCommand::Abort { .. }
            | MseCommand::SetMode { .. }
            | MseCommand::EndOfStream(_)
            | MseCommand::LiveSeekable(None) => Ok(()),
        }
    }
}

/// One source buffer's state in an [`MseReport`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SourceBufferReport {
    /// The buffer's number.
    pub id: u32,
    /// `buffered` (seconds, sorted, disjoint).
    pub ranges: Vec<(f64, f64)>,
    /// `timestampOffset` (sequence mode moves it).
    pub timestamp_offset: f64,
    /// Bytes of media buffered.
    pub bytes: u64,
    /// Of those, bytes the eviction may remove at the current position.
    pub evictable: u64,
    /// The quota (bytes).
    pub quota: u64,
    /// The first initialization segment arrived.
    pub initialized: bool,
    /// The highest presentation end time buffered (seconds, 0 if none).
    pub highest_end: f64,
}

/// A media source's state, sent after each MSE command
/// ([`PlayerEvent::Mse`]).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MseReport {
    /// The append or remove this answers: (buffer, seq).
    pub done: Option<(u32, u64)>,
    /// The append failed (a parse error or unsupported content): the
    /// append error algorithm runs.
    pub error: Option<String>,
    /// `MediaSource.duration` (NaN before the first initialization
    /// segment).
    pub duration: f64,
    /// Every source buffer.
    pub buffers: Vec<SourceBufferReport>,
}

impl Validate for MseReport {
    fn validate(&self) -> Result<(), ValidationError> {
        check(self.buffers.len() <= MAX_SOURCE_BUFFERS, "too many buffers")?;
        check(
            self.error.as_ref().is_none_or(|e| e.len() <= MAX_MESSAGE),
            "error too long",
        )?;
        check(
            self.duration.is_nan() || mse_time_ok(self.duration),
            "bad duration",
        )?;
        for b in &self.buffers {
            check(b.ranges.len() <= MAX_RANGES, "too many ranges")?;
            let mut last = 0.0;
            for &(a, e) in &b.ranges {
                check(
                    time_ok(a) && time_ok(e) && a <= e && a >= last,
                    "bad ranges",
                )?;
                last = e;
            }
            check(
                b.timestamp_offset.is_finite() && time_ok(b.highest_end),
                "bad buffer state",
            )?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn renderer_commands_are_validated() {
        let key = PlayerKey(1);
        let load = |url: &str| RendererToMedia::Load {
            key,
            load: 1,
            url: url.into(),
            cors: CorsMode::NoCors,
            origin: "https://example.com".into(),
            referrer: None,
            preload: Preload::Auto,
            video: false,
            play: false,
            mse: false,
            csp: None,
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

    #[test]
    fn player_events_are_validated() {
        let ev = |event| MediaToRenderer {
            key: PlayerKey(1),
            load: 1,
            event,
        };
        assert!(
            ev(PlayerEvent::Time {
                seconds: 1.0,
                advancing: true
            })
            .validate()
            .is_ok()
        );
        assert!(
            ev(PlayerEvent::Time {
                seconds: f64::NAN,
                advancing: true
            })
            .validate()
            .is_err()
        );
        assert!(ev(PlayerEvent::Duration(f64::INFINITY)).validate().is_ok());
        assert!(ev(PlayerEvent::Duration(-1.0)).validate().is_err());
        assert!(
            ev(PlayerEvent::Buffered(vec![(0.0, 1.0), (2.0, 3.0)]))
                .validate()
                .is_ok()
        );
        assert!(
            ev(PlayerEvent::Buffered(vec![(2.0, 3.0), (0.0, 1.0)]))
                .validate()
                .is_err()
        );
        assert!(
            ev(PlayerEvent::Buffered(vec![(0.0, 1.0); MAX_RANGES + 1]))
                .validate()
                .is_err()
        );
        assert!(
            ev(PlayerEvent::Metadata {
                duration: 2.0,
                seekable: true,
                video: Some((0, 4))
            })
            .validate()
            .is_err()
        );
        assert_eq!(Preload::parse(None), Preload::Metadata);
        assert_eq!(Preload::parse(Some("")), Preload::Auto);
        assert_eq!(Preload::parse(Some("NONE")), Preload::None);
        assert_eq!(Preload::parse(Some("bogus")), Preload::Metadata);
        assert_eq!(ReadyState::EnoughData.dom_value(), 4);
    }
}
