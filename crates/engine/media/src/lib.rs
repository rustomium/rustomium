//! Audio/video pipeline and media elements (docs/design-media.md, D-24).
//!
//! Milestone M0 is the plumbing, nothing a page can see yet:
//!
//! - [`protocol`]: messages between renderers, media processes and the
//!   browser; [`PlayerKey`]s are capabilities the browser allocates.
//! - [`process`]: the media process (`--process-type=media`, one per
//!   renderer, the renderer's site lock and sandbox).
//! - [`host`]: the browser's side of one renderer's media (launch,
//!   player keys, link brokering, rings).
//! - [`client`]: the renderer's side.
//! - [`ring`]: shared-memory PCM and video frame rings, validated on read.
//! - [`audio`]: the browser's audio service (mixer, device or null sink,
//!   per-tab gain and mute).
//!
//! Milestones M1 and M2 play media: [`player`] (audio through symphonia
//! and libopus; WebM/MP4 video with VP8, VP9 and AV1 through our
//! [`demux`]ers and the bundled decoders, feature `native`), [`element`]
//! (the `HTMLMediaElement` state machine).
//!
//! WebRTC v3 adds [`capture`]: the capture process (cameras,
//! microphones, fake devices), its broker in the browser and the media
//! process's hub that previews and encodes granted sources.
//!
//! All FFI (codecs, OS media frameworks, audio devices aside) lives in
//! `rustomium-media-native`; this crate forbids `unsafe`.

#![forbid(unsafe_code)]

pub mod audio;
mod av;
pub mod caps;
pub mod capture;
pub mod client;
pub mod decode;
pub mod demux;
pub mod element;
pub mod host;
pub mod jobs;
mod live;
pub mod mse;
pub mod player;
pub mod process;
pub mod protocol;
pub mod ring;
pub mod source;
pub mod webvtt;

pub use audio::{AUDIO_SINK_ENV, AudioConfig, AudioService, AudioStats, SinkChoice, StreamId};
pub use client::MediaClient;
pub use host::{AudioProvider, HostConfig, LaunchMedia, MediaHost, RendererPort};
pub use process::media_process_main;
pub use protocol::{
    FromMedia, MediaErrorCode, MediaReply, MediaRequest, MediaToRenderer, PlayerKey,
    RendererToMedia, ToMedia,
};
