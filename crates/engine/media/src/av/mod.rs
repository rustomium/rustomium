//! The WebM/MP4 audio + video pipeline of a `<video>` element
//! (docs/design-media.md §5.2–§5.4, milestone M2: software decoding).
//!
//! The player ([`crate::player`]) picks it when the element is a `<video>`,
//! the resource sniffs as WebM or MP4 and our demuxer ([`crate::demux`])
//! finds a video track this build decodes (VP8, VP9, AV1). Everything else
//! (audio files, `<audio>` elements, Ogg, MP3, ...) keeps the symphonia
//! path of M1.
//!
//! - **Tracks.** A video track in a codec we cannot decode (H.264 or HEVC
//!   in MP4) fails the load with `MEDIA_ERR_SRC_NOT_SUPPORTED`, so
//!   `<source>` fallback works and `canPlayType` stays honest. A decodable
//!   video with an undecodable audio track (AAC) plays the video alone
//!   (logged): a silent picture is more useful than an error. Opus (libopus,
//!   `OpusHead`, pre-skip as WebM `CodecDelay`, `DiscardPadding`) and Vorbis
//!   (symphonia's decoder) are decoded.
//! - **Demux thread** ([`run`]): reads packets in file order, decodes audio
//!   packets inline into the player's audio queue (so the PCM ring, the
//!   audio clock, rate, loop and volume work exactly as for audio files),
//!   and queues video packets for the video thread. It reads while either
//!   stream wants data (audio: [`crate::player::DECODE_AHEAD`] seconds;
//!   video: [`VIDEO_AHEAD`] seconds ahead of the clock), so poorly
//!   interleaved files cannot starve one stream behind the other. Hard caps
//!   bound memory; if video fills its cap while the audio (and with it the
//!   clock) waits for data further on, video is dropped up to the next
//!   keyframe instead of deadlocking.
//! - **Video thread** ([`video`]): decodes a few frames ahead, converts
//!   them to the ring's 4:2:0 layouts, and writes each frame into the frame
//!   ring when it is due on the [`MediaClock`], so the compositor just shows
//!   the newest frame in the ring. Late frames are dropped and counted; a
//!   decoder more than [`SKIP_BEHIND`] behind skips to the next keyframe.
//! - **Clock.** With an audio track, the audio clock (the audio service's
//!   position in the PCM ring), followed smoothly; without one, a wall
//!   clock scaled by `playbackRate` and stopped while paused or waiting.
//! - **Seeks** position the demuxer at the keyframe before the target and
//!   decode from there, discarding audio and video before the target; the
//!   first frame at the target is written at once (paused or not), and the
//!   seek completes only then, so `seeked` handlers that draw the video
//!   see the new frame.
//! - **Hidden** (`SetVisible`): video packets are no longer decoded (audio
//!   and the clock go on). The video thread always keeps the packets since
//!   the last keyframe, so on show it decodes from that keyframe up to the
//!   clock without touching the demuxer or the audio: no audible glitch.
//!   Only when that group of pictures is too large to keep (more than
//!   [`GOP_MAX_BYTES`]) does the player fall back to a quiet internal seek
//!   (audio restarts at the same position after a short gap).

// Without the native codecs nothing builds the pipeline; the shared state
// types stay so the player compiles the same way.
#![cfg_attr(not(feature = "native"), allow(dead_code))]

pub(crate) mod clock;
#[cfg(feature = "native")]
pub(crate) mod picture;
#[cfg(feature = "native")]
pub(crate) mod video;

use std::collections::VecDeque;
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};

pub(crate) use clock::{MediaClock, Now};

use crate::decode::DecodeError;
use crate::demux::Packet;
use crate::ring::video::{ColorInfo, FrameInfo, PixelFormat, VideoFrame, VideoRingWriter};

/// Seconds of video packets demuxed ahead of the clock.
pub(crate) const VIDEO_AHEAD: f64 = 2.0;
/// Hard caps of the video packet queue (bytes, packets).
pub(crate) const VIDEO_MAX_BYTES: usize = 48 << 20;
pub(crate) const VIDEO_MAX_PACKETS: usize = 4096;
/// Most bytes of packets kept since the last keyframe for resuming after
/// hidden.
pub(crate) const GOP_MAX_BYTES: usize = 32 << 20;
/// The decoder is this far behind the clock: skip to the next keyframe.
pub(crate) const SKIP_BEHIND: f64 = 0.2;
/// Decoded frames kept ready ahead of the clock.
pub(crate) const DECODED_AHEAD: usize = 4;

/// An entry of the video packet queue.
#[derive(Debug)]
pub(crate) enum VItem {
    /// A packet demuxed in `epoch`.
    Packet {
        /// The packet.
        packet: Packet,
        /// The clock epoch it belongs to.
        epoch: u64,
    },
    /// The end of `epoch`'s packets (the end of the file or a loop).
    End {
        /// The epoch that ended.
        epoch: u64,
    },
}

impl VItem {
    pub(crate) fn bytes(&self) -> usize {
        match self {
            VItem::Packet { packet, .. } => packet.data.len(),
            VItem::End { .. } => 0,
        }
    }
}

/// A seek for the video thread: decode from the queued keyframe and show
/// the first frame at `target`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct Flush {
    /// The player's seek sequence number.
    pub seq: u64,
    /// Seconds.
    pub target: f64,
    /// The clock epoch the seek started.
    pub epoch: u64,
}

/// The state shared by the demux thread, the video thread and the control
/// thread.
#[derive(Debug, Default)]
pub(crate) struct VideoState {
    /// Demuxed packets waiting for the decoder.
    pub items: VecDeque<VItem>,
    /// Bytes in `items`.
    pub bytes: usize,
    /// Time of the last video packet demuxed, seconds.
    pub read_time: f64,
    /// The clock epoch of that packet.
    pub read_epoch: u64,
    /// The demuxer reached the end (and does not loop).
    pub eos: bool,
    /// A seek for the video thread.
    pub flush: Option<Flush>,
    /// The page is hidden: no decoding.
    pub hidden: bool,
    /// End the video thread.
    pub stop: bool,
    /// Frames presented or dropped (`getVideoPlaybackQuality`).
    pub total: u64,
    /// Frames dropped: late, overtaken, skipped or undecodable.
    pub dropped: u64,
    /// A frame for the current position was presented since the last seek.
    pub presented: bool,
    /// The newest seek whose first frame was presented.
    pub prerolled: Option<u64>,
    /// When each finished epoch's last frame ends, seconds.
    pub ends: VecDeque<(u64, f64)>,
    /// How often the video thread gave up its decoder while paused.
    pub rests: u32,
    /// Display size of the latest presented frame.
    pub size: Option<(u32, u32)>,
    /// Decoding failed for good.
    pub error: Option<DecodeError>,
    /// Coming back from hidden needs a real seek (the packets since the
    /// last keyframe were too many to keep).
    pub resync: bool,
}

impl VideoState {
    /// Seconds of video demuxed ahead of `now` (`epoch_len`: the length of
    /// a loop iteration, for packets of the next one).
    pub(crate) fn ahead(&self, now: &Now, epoch_len: f64) -> f64 {
        let epochs = self.read_epoch.saturating_sub(now.epoch) as f64;
        self.read_time - now.time + epochs * epoch_len
    }
}

/// [`VideoState`] and its condition variable (the video thread waits on it).
#[derive(Debug, Default)]
pub(crate) struct VideoShared {
    state: Mutex<VideoState>,
    pub cv: Condvar,
}

impl VideoShared {
    /// A state for a video starting hidden or not.
    pub(crate) fn new(hidden: bool) -> VideoShared {
        VideoShared {
            state: Mutex::new(VideoState {
                hidden,
                ..VideoState::default()
            }),
            cv: Condvar::new(),
        }
    }

    pub(crate) fn lock(&self) -> MutexGuard<'_, VideoState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Changes something the video thread waits for.
    pub(crate) fn update(&self, f: impl FnOnce(&mut VideoState)) {
        f(&mut self.lock());
        self.cv.notify_all();
    }
}

/// A decoded frame in the ring's layout, not yet presented.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Frame {
    /// The clock epoch it belongs to.
    pub epoch: u64,
    /// Presentation time, seconds.
    pub pts: f64,
    /// Duration, seconds.
    pub duration: f64,
    /// Pixel size.
    pub size: (u32, u32),
    /// Display size (container aspect applied).
    pub display: (u32, u32),
    /// Layout of `data`.
    pub format: PixelFormat,
    /// Colour description.
    pub color: ColorInfo,
    /// Tightly packed planes.
    pub data: Vec<u8>,
}

impl Frame {
    pub(crate) fn end(&self) -> f64 {
        self.pts + self.duration
    }
}

/// Asks the browser for a frame ring for frames of this size and format.
pub type VideoRingRequest = Arc<dyn Fn(u32, u32, PixelFormat) + Send + Sync>;

/// A player's frame output (kept across loads: frame numbers must keep
/// increasing for the compositor's reader).
pub(crate) struct VideoOut {
    ring: Option<VideoRingWriter>,
    /// The frame size and format of the last ring request.
    requested: Option<(u32, u32, PixelFormat)>,
    need: VideoRingRequest,
    frame_no: u64,
    /// The last presented frame (`GrabFrame`).
    last: Option<VideoFrame>,
    /// `last` is not in the ring yet (no ring, or one too small).
    pending: bool,
    /// Reports each presented frame for this load
    /// (`requestVideoFrameCallback`, [`crate::protocol::PlayerEvent::Frame`]).
    watch: Option<(crate::player::EventSink, u64)>,
}

impl std::fmt::Debug for VideoOut {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("VideoOut")
            .field("requested", &self.requested)
            .field("frame_no", &self.frame_no)
            .field("pending", &self.pending)
            .finish_non_exhaustive()
    }
}

impl VideoOut {
    pub(crate) fn new(need: VideoRingRequest) -> VideoOut {
        VideoOut {
            ring: None,
            requested: None,
            need,
            frame_no: 0,
            last: None,
            pending: false,
            watch: None,
        }
    }

    /// Starts (`Some((events, load))`) or stops reporting presented frames.
    pub(crate) fn set_watch(&mut self, watch: Option<(crate::player::EventSink, u64)>) {
        self.watch = watch;
    }

    /// The load frames are reported for, if watched.
    pub(crate) fn watched_load(&self) -> Option<u64> {
        self.watch.as_ref().map(|(_, load)| *load)
    }

    /// Writes `frame` into the ring now. Asks for a new ring when its size
    /// or format changes (writing on into the old one while it fits); with
    /// no ring that fits, the frame waits for one.
    pub(crate) fn present(&mut self, frame: Frame) {
        let pts_us = (frame.pts * 1e6).round() as i64;
        let duration_us = (frame.duration * 1e6)
            .round()
            .clamp(0.0, f64::from(u32::MAX)) as u32;
        self.frame_no += 1;
        let Ok(info) = FrameInfo::packed(
            self.frame_no,
            pts_us,
            duration_us,
            frame.size,
            frame.format,
            frame.color,
        ) else {
            return;
        };
        let dims = (frame.size.0, frame.size.1, frame.format);
        if self.requested != Some(dims) {
            self.requested = Some(dims);
            (self.need)(dims.0, dims.1, dims.2);
        }
        let last = VideoFrame {
            info,
            data: frame.data,
        };
        self.pending = !self.write(&last);
        self.last = Some(last);
        if let Some((events, load)) = &self.watch {
            events(
                *load,
                crate::protocol::PlayerEvent::Frame {
                    presented: self.frame_no,
                    pts_us,
                    width: frame.size.0,
                    height: frame.size.1,
                },
            );
        }
    }

    fn write(&mut self, frame: &VideoFrame) -> bool {
        match &mut self.ring {
            Some(ring) if u64::from(frame.info.data_len) <= ring.layout().slot_size => {
                ring.push(&frame.info, &frame.data).is_ok()
            }
            _ => false,
        }
    }

    /// The browser's ring arrived: the frame waiting for it goes in.
    pub(crate) fn set_ring(&mut self, ring: VideoRingWriter) {
        self.ring = Some(ring);
        if self.pending
            && let Some(last) = self.last.take()
        {
            self.pending = !self.write(&last);
            self.last = Some(last);
        }
    }

    /// The last presented frame.
    pub(crate) fn last(&self) -> Option<&VideoFrame> {
        self.last.as_ref()
    }

    /// A new load: the previous resource's frame is not current anymore.
    pub(crate) fn forget(&mut self) {
        self.last = None;
        self.pending = false;
    }
}

/// The video side of an opened A/V resource, for the control thread.
#[derive(Debug, Clone)]
pub(crate) struct OpenedVideo {
    /// The video thread's state.
    pub shared: Arc<VideoShared>,
    /// Display size from the container.
    pub size: (u32, u32),
}

#[cfg(feature = "native")]
pub(crate) use native::{AvOpen, RunContext, open, open_demuxer, run};

#[cfg(feature = "native")]
mod native {
    use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
    use std::time::Duration;

    use symphonia::core::packet::Packet as SymphoniaPacket;
    use symphonia::core::units::{Duration as Ticks, Timestamp};

    use super::video::{PlayerDecoder, VideoTrack};
    use super::{
        MediaClock, OpenedVideo, VIDEO_AHEAD, VIDEO_MAX_BYTES, VIDEO_MAX_PACKETS, VItem, VideoOut,
        VideoShared,
    };
    use crate::decode::{DecodeError, Decoded, MAX_BAD_PACKETS, PacketDecoder};
    use crate::demux::{
        self, Container, DemuxError, Demuxer, Packet, ReadSeek, TrackCodec, TrackInfo, TrackKind,
    };
    use crate::player::Feed;
    use crate::player::{DECODE_AHEAD, DecodeShared, DecoderNote, Note, Opened, Queue};
    use crate::ring::video::MAX_SIDE;

    /// How long the demux thread sleeps between checks of the clock while
    /// it waits for playback to consume what it read.
    const CLOCK_POLL: Duration = Duration::from_millis(50);

    /// The outcome of [`open`].
    pub(crate) enum AvOpen {
        /// Play it with the A/V pipeline.
        Av(Box<Setup>),
        /// Not for this pipeline (not WebM/MP4, no video track): use the
        /// audio path.
        NotAv,
        /// The resource cannot be played.
        Failed(DecodeError),
    }

    /// An opened A/V resource.
    pub(crate) struct Setup {
        demuxer: Box<dyn Demuxer>,
        /// The video track and its decoder (a media source may have none).
        video: Option<(VideoTrack, PlayerDecoder)>,
        audio: Option<AudioTrack>,
    }

    /// The audio track of an A/V resource.
    struct AudioTrack {
        id: u64,
        decoder: PacketDecoder,
        /// The configuration the decoder was made for (a media source may
        /// change it).
        codec: TrackCodec,
        private: Vec<u8>,
        /// Codec delay: decoded samples start this much before the packet's
        /// time (WebM `CodecDelay`, the Opus pre-skip).
        delay_us: i64,
        /// After a seek: output before this time is dropped.
        skip_until: Option<f64>,
        bad: u32,
    }

    impl AudioTrack {
        fn rate(&self) -> f64 {
            f64::from(self.decoder.format().sample_rate)
        }

        fn channels(&self) -> usize {
            self.decoder.format().channels.max(1) as usize
        }

        /// A media source changed the track's configuration: a new decoder
        /// if the codec or its setup differ and it decodes to the same
        /// format (the PCM ring's format is fixed for the load).
        fn reconfigure(&mut self, info: &TrackInfo) {
            if info.codec == self.codec && info.codec_private == self.private {
                return;
            }
            match PacketDecoder::for_track(info) {
                Ok(d) if d.format() == self.decoder.format() => {
                    self.decoder = d;
                    self.codec = info.codec.clone();
                    self.private = info.codec_private.clone();
                }
                Ok(_) => eprintln!(
                    "rustomium: media: an audio configuration change to another sample format is not supported"
                ),
                Err(e) => eprintln!("rustomium: media: cannot switch the audio decoder: {e}"),
            }
        }

        /// Decodes one packet: `Ok(None)` if nothing is left to play (all
        /// before time 0 or the seek target, or a bad packet).
        fn decode(&mut self, packet: Packet) -> Result<Option<Decoded>, DecodeError> {
            let rate = self.rate();
            let channels = self.channels();
            let mut p = SymphoniaPacket::new(0, Timestamp::new(0), Ticks::new(0), packet.data);
            if packet.discard_padding_us > 0 {
                p.trim_end = Ticks::new((packet.discard_padding_us as f64 * rate / 1e6) as u64);
            }
            let mut samples = Vec::new();
            if self.decoder.decode(&p, &mut samples).is_err() {
                self.bad += 1;
                if self.bad > MAX_BAD_PACKETS {
                    return Err(DecodeError::Corrupt("too many bad audio packets".into()));
                }
                return Ok(None);
            }
            self.bad = 0;
            let mut start = packet.pts_us.saturating_sub(self.delay_us) as f64 / 1e6;
            let frames = samples.len() / channels;
            // Before time 0 (codec delay) or the seek target: dropped.
            let from = self.skip_until.unwrap_or(0.0).max(0.0);
            if start < from {
                let drop = (((from - start) * rate).round() as usize).min(frames);
                samples.drain(..drop * channels);
                start += drop as f64 / rate;
            }
            if samples.is_empty() {
                return Ok(None);
            }
            self.skip_until = None;
            Ok(Some(Decoded { start, samples }))
        }
    }

    /// The preferred supported track of `kind`: the default one, else the
    /// first.
    fn pick(tracks: &[TrackInfo], kind: TrackKind) -> Option<&TrackInfo> {
        let mut supported = tracks
            .iter()
            .filter(|t| t.kind == kind && t.codec.supported());
        let first = supported.clone().next();
        supported.find(|t| t.default).or(first)
    }

    /// Opens `source` with our demuxer and decides whether the A/V
    /// pipeline plays it; without `want_video` (an `<audio>` element) only
    /// its audio, and only when the audio path cannot (MP4).
    pub(crate) fn open(source: Box<dyn ReadSeek>, want_video: bool) -> AvOpen {
        let mut head = [0u8; 16];
        let mut source = source;
        // Sniff first: only WebM and MP4 go to our demuxer.
        let n = match read_head(&mut *source, &mut head) {
            Ok(n) => n,
            Err(e) => return AvOpen::Failed(e),
        };
        let container = demux::sniff(&head[..n]);
        if container.is_none() {
            return AvOpen::NotAv;
        }
        let demuxer = match demux::open(source) {
            Ok(d) => d,
            Err(e @ (DemuxError::Interrupted | DemuxError::Network(_))) => {
                return AvOpen::Failed(e.into());
            }
            // Corrupt or unusual: let the audio path have a try.
            Err(_) => return AvOpen::NotAv,
        };
        let tracks = demuxer.tracks();
        if !want_video || !tracks.iter().any(|t| t.kind == TrackKind::Video) {
            // Audio only: symphonia's path, except MP4 (`.m4a`,
            // `audio/mp4`), whose AAC (OS decoder) and Opus only this
            // pipeline decodes.
            let ours = container == Some(Container::Mp4)
                && pick(tracks, TrackKind::Audio)
                    .is_some_and(|t| matches!(t.codec, TrackCodec::Aac | TrackCodec::Opus));
            if !ours {
                return AvOpen::NotAv;
            }
            let Some(audio) = audio_track(tracks, |_| container) else {
                return AvOpen::Failed(DecodeError::Unsupported(
                    "AAC needs an OS decoder, and this system has none".into(),
                ));
            };
            return AvOpen::Av(Box::new(Setup {
                demuxer,
                video: None,
                audio: Some(audio),
            }));
        }
        let Some(vtrack) = pick(tracks, TrackKind::Video) else {
            let names: Vec<String> = tracks
                .iter()
                .filter(|t| t.kind == TrackKind::Video)
                .map(|t| match &t.codec {
                    TrackCodec::Unsupported(name) if !name.is_empty() => name.clone(),
                    other => format!("{other:?}"),
                })
                .collect();
            return AvOpen::Failed(DecodeError::Unsupported(format!(
                "video codec not supported: {}",
                names.join(", ")
            )));
        };
        let TrackCodec::Video(codec) = vtrack.codec else {
            return AvOpen::NotAv;
        };
        let decoder = match PlayerDecoder::new(codec, vtrack) {
            Ok(d) => d,
            Err(e) => return AvOpen::Failed(DecodeError::Unsupported(e.to_string())),
        };
        let video = VideoTrack::from_info(vtrack);
        let audio = audio_track(tracks, |_| container);
        AvOpen::Av(Box::new(Setup {
            demuxer,
            video: Some((video, decoder)),
            audio,
        }))
    }

    /// The audio track to play among `tracks` (`container_of` names the
    /// container a track came in), with its decoder.
    fn audio_track(
        tracks: &[TrackInfo],
        container_of: impl Fn(u64) -> Option<Container>,
    ) -> Option<AudioTrack> {
        match pick(tracks, TrackKind::Audio) {
            Some(t) => match PacketDecoder::for_track(t) {
                Ok(decoder) => {
                    let pre_skip = crate::decode::opus_layout(&t.codec_private)
                        .map_or(0, |l| i64::from(l.4) * 1_000_000 / 48_000);
                    // WebM shifts by CodecDelay (the pre-skip, if a muxer
                    // left it out); MP4's edit list already did.
                    let delay_us = match (container_of(t.id), &t.codec) {
                        (Some(Container::WebM), TrackCodec::Opus) if t.codec_delay_us <= 0 => {
                            pre_skip
                        }
                        _ => t.codec_delay_us.max(0),
                    };
                    Some(AudioTrack {
                        id: t.id,
                        decoder,
                        codec: t.codec.clone(),
                        private: t.codec_private.clone(),
                        delay_us,
                        skip_until: None,
                        bad: 0,
                    })
                }
                Err(e) => {
                    eprintln!("rustomium: media: playing the video without its audio: {e}");
                    None
                }
            },
            None => {
                if let Some(t) = tracks.iter().find(|t| t.kind == TrackKind::Audio) {
                    eprintln!(
                        "rustomium: media: playing the video without its audio (codec {:?} is not supported)",
                        t.codec
                    );
                }
                None
            }
        }
    }

    /// Opens a media source's demuxer: its video track (if `want_video`
    /// and it has one) and audio track. `containers` names the container
    /// of each track.
    pub(crate) fn open_demuxer(
        mut demuxer: Box<dyn Demuxer>,
        containers: &[(u64, Container)],
        want_video: bool,
    ) -> AvOpen {
        let tracks = demuxer.tracks().to_vec();
        let video = match want_video
            .then(|| pick(&tracks, TrackKind::Video))
            .flatten()
        {
            Some(t) => {
                let TrackCodec::Video(codec) = t.codec else {
                    return AvOpen::NotAv;
                };
                match PlayerDecoder::new(codec, t) {
                    Ok(d) => Some((VideoTrack::from_info(t), d)),
                    Err(e) => return AvOpen::Failed(DecodeError::Unsupported(e.to_string())),
                }
            }
            None => None,
        };
        let audio = audio_track(&tracks, |id| {
            containers.iter().find(|(t, _)| *t == id).map(|(_, c)| *c)
        });
        if video.is_none() && audio.is_none() {
            return AvOpen::Failed(DecodeError::Unsupported("no playable track".into()));
        }
        let selected: Vec<u64> = video
            .as_ref()
            .map(|(v, _)| v.id)
            .into_iter()
            .chain(audio.as_ref().map(|a| a.id))
            .collect();
        demuxer.select(&selected);
        AvOpen::Av(Box::new(Setup {
            demuxer,
            video,
            audio,
        }))
    }

    /// Reads the first bytes for sniffing and rewinds.
    fn read_head(source: &mut dyn ReadSeek, head: &mut [u8]) -> Result<usize, DecodeError> {
        let io = |e: std::io::Error| match e.kind() {
            std::io::ErrorKind::Interrupted => DecodeError::Interrupted,
            _ => DecodeError::Network(e.to_string()),
        };
        let mut n = 0;
        while n < head.len() {
            match source.read(&mut head[n..]) {
                Ok(0) => break,
                Ok(k) => n += k,
                Err(e) => return Err(io(e)),
            }
        }
        source.seek(std::io::SeekFrom::Start(0)).map_err(io)?;
        Ok(n)
    }

    /// What the demux thread works with.
    pub(crate) struct RunContext {
        /// The player's audio queue (and seek/stop requests).
        pub shared: Arc<DecodeShared>,
        /// The download or media source (to resume after interrupts).
        pub handle: Feed,
        /// This load's clock.
        pub clock: Arc<MediaClock>,
        /// The player's frame output.
        pub out: Arc<Mutex<VideoOut>>,
        /// The page is hidden.
        pub hidden: bool,
        /// Tells the control thread.
        pub note: Note,
    }

    /// Runs the A/V pipeline of an opened resource until the player stops
    /// it: starts the video thread and demuxes on this thread.
    pub(crate) fn run(setup: Setup, cx: RunContext) {
        let Setup {
            demuxer,
            video,
            audio,
        } = setup;
        let vshared = Arc::new(VideoShared::new(cx.hidden));
        let duration = demuxer
            .duration_us()
            .filter(|&d| d > 0)
            .map(|d| d as f64 / 1e6);
        let video_info = video.as_ref().map(|(v, _)| (v.id, v.display));
        let thread = match video {
            Some((video, decoder)) => {
                let (v, clock, out, note) = (
                    vshared.clone(),
                    cx.clock.clone(),
                    cx.out.clone(),
                    cx.note.clone(),
                );
                let t = std::thread::Builder::new()
                    .name("rustomium-media-video".into())
                    .spawn(move || super::video::run(&v, decoder, video, &clock, &out, &note));
                let Ok(t) = t else {
                    (cx.note)(DecoderNote::Failed(DecodeError::Corrupt(
                        "cannot start the video thread".into(),
                    )));
                    return;
                };
                Some(t)
            }
            None => None,
        };
        cx.shared.lock().max_frames = audio
            .as_ref()
            .map_or(0, |a| (a.rate() * DECODE_AHEAD) as usize);
        (cx.note)(DecoderNote::Opened(Opened {
            audio: audio.as_ref().map(|a| a.decoder.format()),
            duration,
            has_video: video_info.is_some(),
            video: video_info.map(|(_, size)| OpenedVideo {
                shared: vshared.clone(),
                size: (size.0.clamp(1, MAX_SIDE), size.1.clamp(1, MAX_SIDE)),
            }),
        }));
        let mut demux = Demux {
            demuxer,
            audio,
            video_id: video_info.map(|(id, _)| id),
            duration,
            cx: &cx,
            v: &vshared,
            epoch: cx.clock.epoch(),
        };
        demux.run();
        vshared.update(|v| v.stop = true);
        if let Some(thread) = thread {
            let _ = thread.join();
        }
    }

    struct Demux<'a> {
        demuxer: Box<dyn Demuxer>,
        audio: Option<AudioTrack>,
        /// The video track (`None`: audio only).
        video_id: Option<u64>,
        duration: Option<f64>,
        cx: &'a RunContext,
        v: &'a VideoShared,
        /// The clock epoch of the packets being read.
        epoch: u64,
    }

    /// One demuxed packet, sorted.
    enum Read {
        Audio(Result<Option<Decoded>, DecodeError>),
        Video(Packet),
        Other,
        End,
        Failed(DemuxError),
    }

    impl Demux<'_> {
        fn note(&self) {
            (self.cx.note)(DecoderNote::Data);
        }

        /// Whether a stream wants more packets.
        fn wants_data(&self, q: &Queue) -> bool {
            let audio = self.audio.is_some();
            // A hard cap on decoded audio (it always drains while playing).
            if audio && q.frames >= q.max_frames.saturating_mul(4) {
                return false;
            }
            let audio_wants = audio && q.frames < q.max_frames;
            if self.video_id.is_none() {
                return audio_wants;
            }
            let v = self.v.lock();
            let now = self.cx.clock.now();
            // Until the first picture is out, read further: a decoder may
            // hold many frames before its first output (reordering, frame
            // threads), and nothing plays without that picture.
            let limit = if v.presented {
                VIDEO_AHEAD
            } else {
                4.0 * VIDEO_AHEAD
            };
            let video_wants = v.bytes < VIDEO_MAX_BYTES
                && v.items.len() < VIDEO_MAX_PACKETS
                && v.ahead(&now, self.duration.unwrap_or(VIDEO_AHEAD)) < limit;
            audio_wants || video_wants
        }

        fn run(&mut self) {
            let shared = self.cx.shared.clone();
            let mut q = shared.lock();
            loop {
                if q.stop {
                    return;
                }
                if let Some((seq, t)) = q.seek.take() {
                    drop(q);
                    self.cx.handle.resume();
                    let result = self.demuxer.seek((t * 1e6) as i64);
                    q = shared.lock();
                    match result {
                        Ok(key_us) => {
                            if let Some(a) = &mut self.audio {
                                a.decoder.reset();
                                a.skip_until = Some(t);
                            }
                            q.chunks.clear();
                            q.frames = 0;
                            q.eof = false;
                            q.error = None;
                            // The control thread started this epoch before
                            // asking for the seek.
                            self.epoch = self.cx.clock.epoch();
                            let epoch = self.epoch;
                            self.v.update(|v| {
                                v.items.clear();
                                v.bytes = 0;
                                v.eos = false;
                                v.read_time = key_us as f64 / 1e6;
                                v.read_epoch = epoch;
                                v.flush = Some(super::Flush {
                                    seq,
                                    target: t,
                                    epoch,
                                });
                            });
                            if q.seek.is_none() {
                                q.seeked = Some((seq, t));
                                drop(q);
                                self.note();
                                q = shared.lock();
                            }
                        }
                        Err(DemuxError::Interrupted) => {
                            // A newer seek or the end interrupted this one.
                            if q.seek.is_none() && !q.stop {
                                q.seek = Some((seq, t));
                            }
                        }
                        Err(e) => {
                            q.error = Some(e.into());
                            drop(q);
                            self.note();
                            q = shared.lock();
                        }
                    }
                    continue;
                }
                if q.eof && q.looping {
                    // Gapless loop: the next epoch starts right after the
                    // end.
                    drop(q);
                    self.cx.handle.resume();
                    let result = self.demuxer.seek(0);
                    q = shared.lock();
                    match result {
                        Ok(_) => {
                            q.eof = false;
                            if let Some(a) = &mut self.audio {
                                a.decoder.reset();
                            }
                            self.epoch += 1;
                            let epoch = self.epoch;
                            self.v.update(|v| {
                                v.eos = false;
                                v.read_time = 0.0;
                                v.read_epoch = epoch;
                            });
                        }
                        Err(DemuxError::Interrupted) => {}
                        Err(e) => q.error = Some(e.into()),
                    }
                    continue;
                }
                if q.eof || q.error.is_some() || !self.wants_data(&q) {
                    // The video condition depends on the clock, which moves
                    // without notifying anyone: poll it while it runs.
                    q = if self.cx.clock.now().running {
                        shared
                            .cv
                            .wait_timeout(q, CLOCK_POLL)
                            .unwrap_or_else(PoisonError::into_inner)
                            .0
                    } else {
                        shared.cv.wait(q).unwrap_or_else(PoisonError::into_inner)
                    };
                    continue;
                }
                drop(q);
                let read = self.read();
                q = shared.lock();
                if q.stop || q.seek.is_some() {
                    // Stale: the seek repositions the demuxer.
                    continue;
                }
                match read {
                    Read::Audio(Ok(Some(chunk))) => {
                        let channels = self.audio.as_ref().map_or(1, AudioTrack::channels);
                        q.frames += chunk.samples.len() / channels;
                        q.chunks.push_back(chunk);
                        drop(q);
                        self.note();
                        q = shared.lock();
                    }
                    Read::Audio(Ok(None)) | Read::Other => {}
                    Read::Audio(Err(e)) => {
                        q.error = Some(e);
                        drop(q);
                        self.note();
                        q = shared.lock();
                    }
                    Read::Video(packet) => q = self.push_video(q, packet),
                    Read::End => {
                        q.eof = true;
                        let epoch = self.epoch;
                        self.v.update(|v| {
                            v.items.push_back(VItem::End { epoch });
                            v.eos = true;
                        });
                        drop(q);
                        self.note();
                        q = shared.lock();
                    }
                    Read::Failed(DemuxError::Interrupted) => {
                        // Interrupted without a seek (a stale interrupt).
                        self.cx.handle.resume();
                    }
                    Read::Failed(e) => {
                        q.error = Some(e.into());
                        drop(q);
                        self.note();
                        q = shared.lock();
                    }
                }
            }
        }

        /// Reads the next packet and decodes it if it is audio.
        fn read(&mut self) -> Read {
            match self.demuxer.next_packet() {
                Ok(Some(p)) if Some(p.track) == self.video_id => Read::Video(p),
                Ok(Some(p)) => match &mut self.audio {
                    Some(a) if a.id == p.track => {
                        if let Some(info) = &p.config {
                            a.reconfigure(info);
                        }
                        Read::Audio(a.decode(p))
                    }
                    _ => Read::Other,
                },
                Ok(None) => Read::End,
                Err(e) => Read::Failed(e),
            }
        }

        /// Queues a video packet, waiting while the queue is at its hard cap
        /// (or dropping video to the next keyframe if the audio, and with it
        /// the clock, waits for data behind this packet).
        fn push_video<'q>(
            &self,
            mut q: MutexGuard<'q, Queue>,
            packet: Packet,
        ) -> MutexGuard<'q, Queue> {
            let epoch = self.epoch;
            loop {
                let starving = self.audio.is_some() && q.frames < q.max_frames / 4;
                {
                    let mut v = self.v.lock();
                    let full = v.bytes >= VIDEO_MAX_BYTES || v.items.len() >= VIDEO_MAX_PACKETS;
                    if !full || starving {
                        if full {
                            let n = drop_to_keyframe(&mut v);
                            v.total += n;
                            v.dropped += n;
                        }
                        v.read_time = v.read_time.max(packet.pts_us as f64 / 1e6);
                        v.read_epoch = epoch;
                        v.bytes += packet.data.len();
                        v.items.push_back(VItem::Packet { packet, epoch });
                        drop(v);
                        self.v.cv.notify_all();
                        return q;
                    }
                }
                q = self
                    .cx
                    .shared
                    .cv
                    .wait_timeout(q, CLOCK_POLL)
                    .unwrap_or_else(PoisonError::into_inner)
                    .0;
                if q.stop || q.seek.is_some() {
                    return q;
                }
            }
        }
    }

    /// Drops queued video packets up to the next keyframe (at least one);
    /// returns how many.
    fn drop_to_keyframe(v: &mut super::VideoState) -> u64 {
        let mut dropped = 0;
        let mut bytes = 0;
        let mut dropping = true;
        v.items.retain(|item| match item {
            VItem::Packet { packet, .. } if dropping => {
                if packet.keyframe && dropped > 0 {
                    dropping = false;
                    true
                } else {
                    dropped += 1;
                    bytes += packet.data.len();
                    false
                }
            }
            _ => true,
        });
        v.bytes -= bytes;
        dropped
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        fn packet(pts: i64, key: bool) -> VItem {
            VItem::Packet {
                packet: Packet {
                    track: 1,
                    pts_us: pts,
                    keyframe: key,
                    data: vec![0; 10],
                    ..Packet::default()
                },
                epoch: 0,
            }
        }

        #[test]
        fn dropping_stops_at_the_next_keyframe() {
            let mut v = super::super::VideoState::default();
            for (i, key) in [true, false, false, true, false].into_iter().enumerate() {
                v.items.push_back(packet(i as i64, key));
                v.bytes += 10;
            }
            assert_eq!(drop_to_keyframe(&mut v), 3);
            assert_eq!((v.items.len(), v.bytes), (2, 20));
            assert!(matches!(v.items[0], VItem::Packet { ref packet, .. } if packet.keyframe));
        }
    }
}
