//! Media jobs: work a renderer asks its media process to do beside the
//! players (`RendererToMedia::Job`, answered with `PlayerEvent::Job`).
//! Decoding and encoding stay out of the renderer (docs/design-media.md
//! §5.2): a `MediaRecorder` records its stream's tracks here, from this
//! process's capture hub, with the same encoders as the WebRTC senders;
//! a WebCodecs decoder or encoder runs here too ([`codec`]).
//!
//! Each job runs on a thread of its own; the renderer names jobs with ids
//! of its choice (at most [`MAX_JOBS`] at once).

use std::collections::HashMap;
use std::sync::{Arc, mpsc};

use rustomium_ipc::ValidationError;
use serde::{Deserialize, Serialize};

use crate::capture::hub::Hub;

mod codec;
mod record;
pub mod webm;

pub use codec::{CodecCaps, caps as codec_caps};

/// Whether this build has the encoders (libvpx, libopus).
pub const ENCODERS: bool = cfg!(feature = "native");

/// Most jobs of one renderer at once.
pub const MAX_JOBS: usize = 256;
/// Most bytes of one [`JobEvent::Data`].
pub const MAX_JOB_DATA: usize = 4 << 20;
/// Longest error message of a job.
pub const MAX_JOB_MESSAGE: usize = 1024;
/// Most bytes of a picture, a chunk or samples to code (or coded).
pub const MAX_CODEC_DATA: usize = 48 << 20;

/// A recorder's video codec.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum RecordVideoCodec {
    /// VP8 (libvpx).
    Vp8,
    /// VP9 profile 0 (libvpx).
    Vp9,
}

/// A recorder's audio codec.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum RecordAudioCodec {
    /// Opus (libopus), mono 48 kHz.
    Opus,
    /// 32-bit float PCM, mono 48 kHz.
    Pcm,
}

/// The video track a recorder records.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RecordVideo {
    /// The hub source of the track.
    pub source: u64,
    /// The codec.
    pub codec: RecordVideoCodec,
    /// Target bit/s.
    pub bitrate: u32,
    /// The picture size to encode at (0: the first picture's).
    pub width: u32,
    /// See `width`.
    pub height: u32,
    /// A key frame at least this often (ms; 0: the default).
    pub key_interval_ms: u32,
    /// A key frame at least every this many frames (0: the default).
    pub key_interval_frames: u32,
}

/// The audio track a recorder records.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RecordAudio {
    /// The hub source of the track.
    pub source: u64,
    /// The codec.
    pub codec: RecordAudioCodec,
    /// Target bit/s.
    pub bitrate: u32,
}

/// A `MediaRecorder` recording.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RecordConfig {
    /// The Matroska doc type (else WebM).
    pub matroska: bool,
    /// The first video track, if any.
    pub video: Option<RecordVideo>,
    /// The first audio track, if any.
    pub audio: Option<RecordAudio>,
    /// `start(timeslice)`: the data comes in chunks of about this many
    /// milliseconds (`None`: one chunk at the end or on request).
    pub timeslice_ms: Option<u32>,
}

/// What a WebCodecs codec job is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum CodecKind {
    /// `VideoDecoder`.
    VideoDecoder,
    /// `AudioDecoder`.
    AudioDecoder,
    /// `VideoEncoder`.
    VideoEncoder,
    /// `AudioEncoder`.
    AudioEncoder,
}

/// A WebCodecs codec's configuration.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CodecConfig {
    /// Decoder or encoder, video or audio.
    pub kind: CodecKind,
    /// `vp8`, `vp9`, `av1`, `h264`, `hevc`, `opus`, `aac`, `mp3`,
    /// `vorbis`.
    pub codec: String,
    /// Decoders: the codec's setup data (`avcC`, `AudioSpecificConfig`,
    /// `OpusHead`, ...).
    pub description: Vec<u8>,
    /// Video: coded (decoders, a hint) or encoded size.
    pub width: u32,
    /// See `width`.
    pub height: u32,
    /// Audio: sample rate.
    pub rate: u32,
    /// Audio: channels.
    pub channels: u32,
    /// Encoders: target bit/s (0: the codec's default).
    pub bitrate: u32,
    /// Video encoders: frames per second.
    pub framerate: f64,
    /// H.264 encoders: Annex B output (else `avc`: length-prefixed with a
    /// description).
    pub annexb: bool,
    /// Audio encoders: µs per packet (0: 20 ms).
    pub frame_us: u32,
    /// Opus encoders: in-band forward error correction.
    pub fec: bool,
    /// Opus encoders: discontinuous transmission.
    pub dtx: bool,
    /// Encoders: a constant bitrate (else variable).
    pub constant: bool,
}

/// A command for a job.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum JobCommand {
    /// Starts a `MediaRecorder` recording (the first command of the job).
    Record(RecordConfig),
    /// Starts a WebCodecs codec (the first command of the job).
    Codec(CodecConfig),
    /// Decodes a chunk (answered with [`JobEvent::Done`] after its
    /// outputs).
    Decode {
        /// The chunk.
        data: Vec<u8>,
        /// A key chunk.
        key: bool,
        /// Its timestamp (µs).
        timestamp: i64,
        /// Its duration (µs; negative: none).
        duration: i64,
    },
    /// Encodes a packed I420 picture (answered with [`JobEvent::Done`]).
    EncodeVideo {
        /// The picture.
        data: Vec<u8>,
        /// Its width (the encoder's).
        width: u32,
        /// Its height.
        height: u32,
        /// Its timestamp (µs).
        timestamp: i64,
        /// Its duration (µs; negative: none).
        duration: i64,
        /// Make it a key frame.
        key: bool,
    },
    /// Encodes interleaved samples (answered with [`JobEvent::Done`]).
    EncodeAudio {
        /// The samples.
        samples: Vec<f32>,
        /// The time of the first (µs).
        timestamp: i64,
    },
    /// Outputs what the codec holds, then [`JobEvent::Flushed`].
    Flush {
        /// Echoed in the answer.
        id: u64,
    },
    /// `pause()`: what comes until [`JobCommand::Resume`] is not recorded.
    Pause,
    /// `resume()`.
    Resume,
    /// `requestData()`: the data so far comes as a chunk now.
    RequestData,
    /// The tracks were enabled or disabled (disabled: black pictures,
    /// silence).
    Enabled {
        /// The video track is enabled.
        video: bool,
        /// The audio track is enabled.
        audio: bool,
    },
    /// `stop()`: the rest of the data comes, the last chunk marked.
    Stop,
    /// The job ends now (no more events).
    Close,
}

impl JobCommand {
    /// Whether the command is well formed.
    pub fn validate(&self) -> Result<(), ValidationError> {
        let ok = match self {
            JobCommand::Record(c) => {
                c.video.as_ref().is_none_or(|v| {
                    v.width <= crate::protocol::MAX_PUSHED_SIDE
                        && v.height <= crate::protocol::MAX_PUSHED_SIDE
                }) && c.timeslice_ms.is_none_or(|t| t <= 86_400_000)
            }
            JobCommand::Codec(c) => {
                c.codec.len() <= 32
                    && c.description.len() <= 1 << 20
                    && c.width <= 16384
                    && c.height <= 16384
                    && c.channels <= 256
                    && c.framerate.is_finite()
                    && c.frame_us <= 120_000
            }
            JobCommand::Decode { data, .. } => data.len() <= MAX_CODEC_DATA,
            JobCommand::EncodeVideo {
                data,
                width,
                height,
                ..
            } => data.len() <= MAX_CODEC_DATA && *width <= 16384 && *height <= 16384,
            JobCommand::EncodeAudio { samples, .. } => samples.len() * 4 <= MAX_CODEC_DATA,
            _ => true,
        };
        if ok {
            Ok(())
        } else {
            Err(ValidationError::new("bad job command"))
        }
    }
}

/// An event of a job.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum JobEvent {
    /// The recording started (the encoders exist).
    RecordStarted,
    /// Recorded bytes (`timecode_ms`: the recording time of the first
    /// media data in them; `last`: the recording ended).
    Data {
        /// The bytes (at most [`MAX_JOB_DATA`]).
        bytes: Vec<u8>,
        /// See the variant.
        timecode_ms: f64,
        /// See the variant.
        last: bool,
    },
    /// A decoded picture: tightly packed planes of `format` (`I420`,
    /// `I422`, `I444`, with `P10`/`P12` for deeper samples).
    Picture {
        /// Width.
        width: u32,
        /// Height.
        height: u32,
        /// The WebCodecs pixel format.
        format: String,
        /// The planes.
        data: Vec<u8>,
        /// The chunk's timestamp (µs).
        timestamp: i64,
        /// CICP primaries, transfer, matrix and full range (0/1).
        cicp: [u8; 4],
    },
    /// Decoded samples (interleaved).
    Audio {
        /// The samples.
        samples: Vec<f32>,
        /// Their rate.
        rate: u32,
        /// Their channels.
        channels: u32,
        /// The chunk's timestamp (µs).
        timestamp: i64,
    },
    /// An encoded chunk.
    Chunk {
        /// Its bytes.
        data: Vec<u8>,
        /// A key chunk.
        key: bool,
        /// Its timestamp (µs).
        timestamp: i64,
        /// Its duration (µs; negative: none).
        duration: i64,
        /// The decoder setup data that comes with it (H.264 `avcC`), if
        /// any.
        description: Option<Vec<u8>>,
    },
    /// An input was processed (after its outputs).
    Done,
    /// A flush ended (after the outputs it made).
    Flushed {
        /// The flush's id.
        id: u64,
    },
    /// The job failed (`name`: the `DOMException` name to report).
    Error {
        /// `NotSupportedError`, `EncodingError`, `UnknownError`, ...
        name: String,
        /// The message.
        message: String,
    },
}

impl JobEvent {
    /// Whether the event is well formed.
    pub fn validate(&self) -> Result<(), ValidationError> {
        let ok = match self {
            JobEvent::RecordStarted => true,
            JobEvent::Data {
                bytes, timecode_ms, ..
            } => bytes.len() <= MAX_JOB_DATA && timecode_ms.is_finite(),
            JobEvent::Error { name, message } => {
                name.len() <= 64 && message.len() <= MAX_JOB_MESSAGE
            }
            JobEvent::Picture {
                width,
                height,
                format,
                data,
                ..
            } => {
                *width <= 16384
                    && *height <= 16384
                    && format.len() <= 16
                    && data.len() <= MAX_CODEC_DATA
            }
            JobEvent::Audio {
                samples, channels, ..
            } => samples.len() * 4 <= MAX_CODEC_DATA && *channels <= 256,
            JobEvent::Chunk {
                data, description, ..
            } => {
                data.len() <= MAX_CODEC_DATA
                    && description.as_ref().is_none_or(|d| d.len() <= 1 << 20)
            }
            JobEvent::Done | JobEvent::Flushed { .. } => true,
        };
        if ok {
            Ok(())
        } else {
            Err(ValidationError::new("bad job event"))
        }
    }

    /// Whether the event answers a command (a WebCodecs input or flush, a
    /// recorder's data request) rather than being an output.
    pub fn is_answer(&self) -> bool {
        !matches!(
            self,
            JobEvent::Picture { .. } | JobEvent::Audio { .. } | JobEvent::Chunk { .. }
        )
    }

    fn error(name: &str, message: impl Into<String>) -> JobEvent {
        let mut message: String = message.into();
        if message.len() > MAX_JOB_MESSAGE {
            let mut end = MAX_JOB_MESSAGE;
            while !message.is_char_boundary(end) {
                end -= 1;
            }
            message.truncate(end);
        }
        JobEvent::Error {
            name: name.into(),
            message,
        }
    }
}

/// Where a job's events go (from the job's thread).
pub type JobEvents = Arc<dyn Fn(u64, JobEvent) + Send + Sync>;

/// The running jobs of one renderer.
#[derive(Default)]
pub struct Jobs {
    map: HashMap<u64, mpsc::Sender<JobCommand>>,
}

impl std::fmt::Debug for Jobs {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Jobs")
            .field("jobs", &self.map.len())
            .finish()
    }
}

impl Jobs {
    /// Handles `cmd` for job `job`; `events` takes the job's events.
    pub fn command(&mut self, job: u64, cmd: JobCommand, hub: &Arc<Hub>, events: &JobEvents) {
        match cmd {
            JobCommand::Record(config) => {
                if self.map.contains_key(&job) || self.map.len() >= MAX_JOBS {
                    return;
                }
                let tx = record::start(job, config, hub.clone(), events.clone());
                self.map.insert(job, tx);
            }
            JobCommand::Codec(config) => {
                // A running codec job is reconfigured (in order with its
                // inputs).
                if let Some(tx) = self.map.get(&job) {
                    if tx.send(JobCommand::Codec(config)).is_err() {
                        self.map.remove(&job);
                    }
                    return;
                }
                if self.map.len() >= MAX_JOBS {
                    return;
                }
                let tx = codec::start(job, config, events.clone());
                self.map.insert(job, tx);
            }
            JobCommand::Close => {
                if let Some(tx) = self.map.remove(&job) {
                    let _ = tx.send(JobCommand::Close);
                }
            }
            other => {
                let gone = self.map.get(&job).is_some_and(|tx| tx.send(other).is_err());
                if gone {
                    self.map.remove(&job);
                }
            }
        }
    }

    /// Whether no job runs.
    pub fn is_empty(&self) -> bool {
        self.map.is_empty()
    }

    /// Ends every job.
    pub fn clear(&mut self) {
        for (_, tx) in self.map.drain() {
            let _ = tx.send(JobCommand::Close);
        }
    }
}
