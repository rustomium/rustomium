//! The `HTMLMediaElement` state machine
//! (<https://html.spec.whatwg.org/multipage/media.html>), for `<audio>`,
//! `new Audio()` and `<video>` (its natural size, `resize`, the poster
//! frame and the playback quality counters).
//!
//! [`MediaElement`] holds an element's state and runs the spec's
//! algorithms (load, resource selection, play/pause and their promises,
//! seeking, ready-state transitions, the end, errors, autoplay). It is pure:
//! every input returns the [`Action`]s to take, in order: events and
//! promise settlements for the element's task queue, commands for the
//! player in the media process, an `error` event at a `<source>` child.
//! The bindings run the actions; the renderer moves commands and player
//! events between the page and the media process.
//!
//! Times are on the page's event-loop clock (milliseconds, the same value
//! for a whole task), so `currentTime`, extrapolated between the player's
//! updates, is stable within a task.

use crate::decode::{AudioCodec, decodes};
use crate::protocol::{MediaErrorCode, NetworkActivity, PlayerEvent, Preload, ReadyState};

/// `HTMLMediaElement.networkState`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum NetworkState {
    /// `NETWORK_EMPTY`.
    Empty,
    /// `NETWORK_IDLE`.
    Idle,
    /// `NETWORK_LOADING`.
    Loading,
    /// `NETWORK_NO_SOURCE`.
    NoSource,
}

impl NetworkState {
    /// The DOM value.
    pub fn dom_value(self) -> u16 {
        match self {
            NetworkState::Empty => 0,
            NetworkState::Idle => 1,
            NetworkState::Loading => 2,
            NetworkState::NoSource => 3,
        }
    }
}

/// A command for the element's player (the bindings add the player key).
#[derive(Debug, Clone, PartialEq)]
pub enum Command {
    /// Load `url` as load `load`.
    Load {
        /// The load id (echoed in the player's events).
        load: u64,
        /// The absolute URL.
        url: String,
        /// `preload`.
        preload: Preload,
        /// Start playing when ready.
        play: bool,
    },
    /// Forget the resource.
    Reset,
    /// Play.
    Play,
    /// Pause.
    Pause,
    /// Seek.
    Seek(f64),
    /// Volume and muted.
    Volume(f32, bool),
    /// Rate and preservesPitch.
    Rate(f64, bool),
    /// `preload` changed.
    Preload(Preload),
    /// `loop` changed.
    Loop(bool),
    /// Copy the current video frame (`drawImage(video)`); the answer is a
    /// [`PlayerEvent::FrameGrab`] echoing this request id, which the
    /// bindings handle themselves.
    GrabFrame(u64),
    /// Report each presented frame ([`PlayerEvent::Frame`],
    /// `requestVideoFrameCallback`), or stop; from the bindings.
    WatchFrames(bool),
    /// A `MediaSource` command for load `load` (from the `MediaSource`
    /// and `SourceBuffer` objects, not the state machine).
    Mse {
        /// The load the media source is attached to.
        load: u64,
        /// The command.
        cmd: crate::protocol::MseCommand,
    },
    /// The `MediaStream` of load `load` changed its tracks (from the
    /// bindings, not the state machine).
    StreamTracks {
        /// The load playing the stream.
        load: u64,
        /// All its tracks now.
        tracks: Vec<crate::protocol::StreamTrack>,
    },
    /// Part of a file for `decodeAudioData` (sent through the renderer's
    /// decoder player, [`crate::client::DECODER`]; not from the state
    /// machine).
    DecodeAudio {
        /// The request.
        request: u64,
        /// The next bytes.
        bytes: Vec<u8>,
        /// The end of the file.
        last: bool,
    },
    /// A media job's command (sent through the renderer's decoder player,
    /// [`crate::client::DECODER`]; not from the state machine).
    Job {
        /// The job.
        job: u64,
        /// The command.
        cmd: crate::jobs::JobCommand,
    },
}

/// What the bindings must do after an input, in order.
#[derive(Debug, Clone, PartialEq)]
pub enum Action {
    /// Queue a task firing a simple event at the element.
    Fire(&'static str),
    /// Queue a task resolving these play promises.
    Resolve(Vec<u64>),
    /// Queue a task rejecting these play promises with a `DOMException`
    /// of this name.
    Reject(Vec<u64>, &'static str),
    /// Queue a task firing `error` at the element's `index`-th candidate
    /// `<source>` child (resource selection in children mode).
    SourceError(usize),
    /// Settle the play promises of queued tasks now and drop the element's
    /// queued tasks (the load algorithm, steps 3–5).
    FlushTasks,
    /// Send a command to the player (now, not as a task).
    Send(Command),
    /// Run the resource selection algorithm: call
    /// [`MediaElement::select`] with the element's candidates (after the
    /// current task: "await a stable state").
    Select,
    /// A `<source>` candidate failed: call [`MediaElement::next_source`]
    /// with the element's candidates.
    NextSource,
}

/// One resource candidate of the resource selection algorithm.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Candidate {
    /// The resolved URL (`None`: missing, empty or unparsable).
    pub url: Option<String>,
    /// The `type` attribute of a `<source>`.
    pub mime: Option<String>,
}

/// Where the candidates come from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Candidates {
    /// The `src` attribute (its resolved URL).
    Attribute(Option<String>),
    /// The `<source>` children, in tree order.
    Children(Vec<Candidate>),
    /// Neither: the element stays empty.
    None,
}

#[derive(Debug, Clone, PartialEq)]
enum Mode {
    Attribute,
    /// Trying candidate `index`; `waiting`: all failed, waiting for more.
    Children {
        index: usize,
        waiting: bool,
    },
}

/// The playback clock as last reported by the player.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Clock {
    position: f64,
    at: f64,
    advancing: bool,
}

/// The element's attributes that the state machine reads.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Attributes {
    /// `autoplay`.
    pub autoplay: bool,
    /// `loop`.
    pub looping: bool,
    /// `preload` (parsed).
    pub preload: Preload,
}

impl Default for Attributes {
    fn default() -> Self {
        Attributes {
            autoplay: false,
            looping: false,
            preload: Preload::Metadata,
        }
    }
}

/// One media element's state (see the module documentation).
#[derive(Debug, Clone)]
pub struct MediaElement {
    network: NetworkState,
    ready: ReadyState,
    paused: bool,
    seeking: bool,
    seek_target: f64,
    error: Option<(MediaErrorCode, String)>,
    current_src: String,
    duration: f64,
    volume: f64,
    muted: bool,
    rate: f64,
    default_rate: f64,
    preserves_pitch: bool,
    buffered: Vec<(f64, f64)>,
    seekable_all: bool,
    played: Vec<(f64, f64)>,
    play_start: Option<f64>,
    position: f64,
    clock: Option<Clock>,
    default_start: f64,
    at_end: bool,
    can_autoplay: bool,
    /// The element is on screen, or nobody tells (see
    /// [`MediaElement::set_visible`]).
    visible: bool,
    /// It plays because of `autoplay` alone, and may only as long as it is
    /// muted and on screen.
    plays_while_visible: bool,
    pending_play: Vec<u64>,
    load: u64,
    mode: Option<Mode>,
    loaded_data_fired: bool,
    attrs: Attributes,
    /// The player was told to start (play() or autoplay) for this load.
    playing_sent: bool,
    /// The video's display size (`videoWidth`/`videoHeight`; (0, 0): no
    /// video track or not known yet).
    video_size: (u32, u32),
    /// HTML's "show poster flag": set by the load algorithm, cleared when
    /// playback starts or a seek happens.
    show_poster: bool,
    /// Video frames presented or dropped, and dropped, since the load
    /// (`getVideoPlaybackQuality()`).
    frames: (u64, u64),
    /// The URL of a `preload="none"` load that waits for `play()` or a
    /// `preload` change before its player is created (HTML's optional
    /// suspension in the resource fetch algorithm): a page full of such
    /// videos starts no media process.
    deferred: Option<String>,
}

impl Default for MediaElement {
    fn default() -> Self {
        MediaElement::new(false)
    }
}

/// Whether this build decodes video (VP8, VP9, AV1: the `native` feature
/// builds libvpx and rav1d).
pub fn decodes_video() -> bool {
    cfg!(feature = "native")
}

/// A codec named in a `codecs` parameter.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Named {
    Audio(AudioCodec),
    /// VP8, VP9 or AV1.
    Video,
    /// H.264 (a profile the OS decoders take).
    H264,
    /// HEVC (Main or Main 10).
    Hevc,
}

impl Named {
    fn decodes(self) -> bool {
        match self {
            Named::Audio(c) => decodes(c),
            Named::Video => decodes_video(),
            Named::H264 => decodes_video() && crate::caps::os_codecs().h264,
            Named::Hevc => decodes_video() && crate::caps::os_codecs().hevc,
        }
    }
}

/// An MP4 codec string's codec: H.264, HEVC, AAC, MP3, Opus, VP9, AV1.
fn mp4_codec(codec: &str) -> Option<Named> {
    use crate::mse::support::{avc_supported, hevc_supported};
    let audio = |c| Some(Named::Audio(c));
    match codec {
        "opus" => audio(AudioCodec::Opus),
        "mp3" => audio(AudioCodec::Mp3),
        "flac" => audio(AudioCodec::Flac),
        c if c.starts_with("vp09.") || c.starts_with("av01.") => Some(Named::Video),
        c if c.starts_with("avc1.") || c.starts_with("avc3.") => {
            avc_supported(c).then_some(Named::H264)
        }
        c if c.starts_with("hvc1.") || c.starts_with("hev1.") => {
            hevc_supported(c).then_some(Named::Hevc)
        }
        c if crate::demux::aac::mp4a_is_aac(c) => audio(AudioCodec::Aac),
        "mp4a.69" | "mp4a.6b" | "mp4a.40.34" => audio(AudioCodec::Mp3),
        _ => None,
    }
}

/// The codec a `codecs` entry names for a container (`None`: one we do not
/// decode there, such as `theora` or `avc1.*` in WebM).
fn codec_in(container: &str, codec: &str) -> Option<Named> {
    let audio = |c| Some(Named::Audio(c));
    match container {
        "audio/mpeg" => (codec == "mp3").then_some(Named::Audio(AudioCodec::Mp3)),
        "audio/flac" => (codec == "flac").then_some(Named::Audio(AudioCodec::Flac)),
        "audio/wav" => (codec == "1").then_some(Named::Audio(AudioCodec::Pcm)),
        "audio/opus" => (codec == "opus").then_some(Named::Audio(AudioCodec::Opus)),
        "audio/ogg" => match codec {
            "vorbis" => audio(AudioCodec::Vorbis),
            "opus" => audio(AudioCodec::Opus),
            "flac" => audio(AudioCodec::Flac),
            _ => None,
        },
        "audio/webm" => match codec {
            "vorbis" => audio(AudioCodec::Vorbis),
            "opus" => audio(AudioCodec::Opus),
            _ => None,
        },
        "video/webm" => match codec {
            "vorbis" => audio(AudioCodec::Vorbis),
            "opus" => audio(AudioCodec::Opus),
            "vp8" | "vp8.0" | "vp9" | "vp9.0" => Some(Named::Video),
            c if c.starts_with("vp08.") || c.starts_with("vp09.") || c.starts_with("av01.") => {
                Some(Named::Video)
            }
            _ => None,
        },
        "video/mp4" => mp4_codec(codec),
        "audio/mp4" => mp4_codec(codec).filter(|c| matches!(c, Named::Audio(_))),
        _ => None,
    }
}

/// `canPlayType()` (<https://html.spec.whatwg.org/#dom-navigator-canplaytype>):
/// `"probably"`, `"maybe"` or `""`, honestly, for what this build decodes.
pub fn can_play_type(mime: &str) -> &'static str {
    let mut parts = mime.split(';');
    let essence = parts.next().unwrap_or("").trim().to_ascii_lowercase();
    let mut codecs: Option<Vec<String>> = None;
    for p in parts {
        let Some((k, v)) = p.split_once('=') else {
            continue;
        };
        if k.trim().eq_ignore_ascii_case("codecs") {
            let v = v.trim().trim_matches('"');
            codecs = Some(
                v.split(',')
                    .map(|c| c.trim().to_ascii_lowercase())
                    .filter(|c| !c.is_empty())
                    .collect(),
            );
        }
    }
    // The container (aliases folded) and the codec the type alone
    // determines (`None`: it may hold several; "maybe" without `codecs`).
    let (container, implied): (&str, Option<Named>) = match essence.as_str() {
        "audio/mpeg" | "audio/mp3" | "audio/x-mp3" | "audio/mpeg3" => {
            ("audio/mpeg", Some(Named::Audio(AudioCodec::Mp3)))
        }
        "audio/flac" | "audio/x-flac" => ("audio/flac", Some(Named::Audio(AudioCodec::Flac))),
        "audio/wav" | "audio/wave" | "audio/x-wav" | "audio/vnd.wave" => {
            ("audio/wav", Some(Named::Audio(AudioCodec::Pcm)))
        }
        "audio/opus" => ("audio/opus", Some(Named::Audio(AudioCodec::Opus))),
        "audio/ogg" | "application/ogg" => ("audio/ogg", None),
        "audio/webm" => ("audio/webm", None),
        "video/webm" if decodes_video() => ("video/webm", None),
        "video/mp4" if decodes_video() => ("video/mp4", None),
        // MP4 audio: AAC (OS decoders), Opus, MP3.
        "audio/mp4" | "audio/x-m4a" | "audio/m4a"
            if decodes(AudioCodec::Aac) || decodes(AudioCodec::Opus) =>
        {
            ("audio/mp4", None)
        }
        // ADTS (`audio/aac`), native HLS (hls.js uses MSE instead) and the
        // rest.
        _ => return "",
    };
    match codecs {
        Some(list) if !list.is_empty() => {
            let all = list
                .iter()
                .all(|c| codec_in(container, c).is_some_and(Named::decodes));
            if all { "probably" } else { "" }
        }
        _ => match implied {
            Some(codec) if codec.decodes() => "probably",
            Some(_) => "",
            None => "maybe",
        },
    }
}

impl MediaElement {
    /// A new element; `muted` is its `muted` content attribute (the
    /// default muted state).
    pub fn new(muted: bool) -> MediaElement {
        MediaElement {
            network: NetworkState::Empty,
            ready: ReadyState::Nothing,
            paused: true,
            seeking: false,
            seek_target: 0.0,
            error: None,
            current_src: String::new(),
            duration: f64::NAN,
            volume: 1.0,
            muted,
            rate: 1.0,
            default_rate: 1.0,
            preserves_pitch: true,
            buffered: Vec::new(),
            seekable_all: false,
            played: Vec::new(),
            play_start: None,
            position: 0.0,
            clock: None,
            default_start: 0.0,
            at_end: false,
            can_autoplay: true,
            visible: true,
            plays_while_visible: false,
            pending_play: Vec::new(),
            load: 0,
            mode: None,
            loaded_data_fired: false,
            attrs: Attributes::default(),
            playing_sent: false,
            video_size: (0, 0),
            show_poster: true,
            frames: (0, 0),
            deferred: None,
        }
    }

    // ------------------------------------------------------------ getters

    /// `networkState`.
    pub fn network_state(&self) -> NetworkState {
        self.network
    }

    /// `readyState`.
    pub fn ready_state(&self) -> ReadyState {
        self.ready
    }

    /// `paused`.
    pub fn paused(&self) -> bool {
        self.paused
    }

    /// `seeking`.
    pub fn seeking(&self) -> bool {
        self.seeking
    }

    /// `error` (code and message).
    pub fn error(&self) -> Option<&(MediaErrorCode, String)> {
        self.error.as_ref()
    }

    /// `currentSrc`.
    pub fn current_src(&self) -> &str {
        &self.current_src
    }

    /// `duration` (NaN before metadata, Infinity when unknown).
    pub fn duration(&self) -> f64 {
        self.duration
    }

    /// `volume`.
    pub fn volume(&self) -> f64 {
        self.volume
    }

    /// `muted`.
    pub fn muted(&self) -> bool {
        self.muted
    }

    /// `playbackRate`.
    pub fn playback_rate(&self) -> f64 {
        self.rate
    }

    /// `defaultPlaybackRate`.
    pub fn default_playback_rate(&self) -> f64 {
        self.default_rate
    }

    /// `preservesPitch`.
    pub fn preserves_pitch(&self) -> bool {
        self.preserves_pitch
    }

    /// The current load id (0: none).
    pub fn load_id(&self) -> u64 {
        self.load
    }

    /// `videoWidth` and `videoHeight`: the video's display size, (0, 0)
    /// before metadata or without a video track.
    pub fn video_size(&self) -> (u32, u32) {
        if self.ready == ReadyState::Nothing {
            (0, 0)
        } else {
            self.video_size
        }
    }

    /// Whether a `<video>` represents its poster frame (HTML: the show
    /// poster flag is set, or no video frame is available yet).
    pub fn shows_poster(&self) -> bool {
        self.show_poster || self.ready < ReadyState::CurrentData || self.video_size() == (0, 0)
    }

    /// Video frames since the load: (total, dropped)
    /// (`getVideoPlaybackQuality()`).
    pub fn frame_counts(&self) -> (u64, u64) {
        self.frames
    }

    /// `ended`: the end was reached going forwards, without `loop`.
    pub fn ended(&self) -> bool {
        self.at_end && !self.attrs.looping && self.ready >= ReadyState::Metadata
    }

    /// `buffered`.
    pub fn buffered(&self) -> Vec<(f64, f64)> {
        self.buffered.clone()
    }

    /// `seekable`.
    pub fn seekable(&self) -> Vec<(f64, f64)> {
        if self.ready == ReadyState::Nothing {
            return Vec::new();
        }
        if self.seekable_all && self.duration.is_finite() {
            vec![(0.0, self.duration)]
        } else {
            self.buffered.clone()
        }
    }

    /// `played`.
    pub fn played(&self, now: f64) -> Vec<(f64, f64)> {
        let mut out = self.played.clone();
        if let Some(start) = self.play_start {
            add_range(&mut out, (start, self.current_time(now)));
        }
        out
    }

    /// Whether the element is "potentially playing" (not paused, not
    /// ended, ready to advance): it must not be garbage-collected, and the
    /// renderer keeps it alive.
    pub fn potentially_playing(&self) -> bool {
        !self.paused && !self.ended() && self.error.is_none() && self.network != NetworkState::Empty
    }

    /// Whether the element has events or promises pending, or might start
    /// playing on its own (autoplay): it must stay alive meanwhile.
    pub fn busy(&self) -> bool {
        self.potentially_playing()
            || !self.pending_play.is_empty()
            || (self.attrs.autoplay
                && self.can_autoplay
                && matches!(self.network, NetworkState::Loading | NetworkState::Idle))
    }

    /// `currentTime` at `now` (the event loop's clock, ms).
    pub fn current_time(&self, now: f64) -> f64 {
        if self.seeking {
            return self.seek_target;
        }
        if self.ready == ReadyState::Nothing {
            return self.default_start;
        }
        let mut t = self.position;
        if let Some(c) = self.clock
            && c.advancing
            && !self.paused
            && self.ready >= ReadyState::FutureData
        {
            // Extrapolate the player's last report, by at most a second
            // (a stalled player stops reporting).
            let elapsed = ((now - c.at) / 1000.0).clamp(0.0, 1.0);
            t = c.position + elapsed * self.rate;
        }
        if self.duration.is_finite() {
            t = t.min(self.duration);
        }
        t.max(0.0)
    }

    // ------------------------------------------------------------ algorithms

    fn fire(out: &mut Vec<Action>, e: &'static str) {
        out.push(Action::Fire(e));
    }

    fn take_promises(&mut self) -> Vec<u64> {
        std::mem::take(&mut self.pending_play)
    }

    fn reject_pending(&mut self, out: &mut Vec<Action>, name: &'static str) {
        let p = self.take_promises();
        if !p.is_empty() {
            out.push(Action::Reject(p, name));
        }
    }

    fn end_play_range(&mut self, now: f64) {
        if let Some(start) = self.play_start.take() {
            let end = self.current_time(now);
            add_range(&mut self.played, (start, end));
        }
    }

    /// The attributes changed (`autoplay`, `loop`, `preload`).
    pub fn set_attributes(&mut self, attrs: Attributes) -> Vec<Action> {
        let mut out = Vec::new();
        if attrs.looping != self.attrs.looping {
            out.push(Action::Send(Command::Loop(attrs.looping)));
        }
        if self.deferred.is_some() {
            self.attrs = attrs;
            // A deferred load goes ahead once `preload` (or `autoplay`)
            // asks for more than nothing.
            if self.effective_preload(attrs) != Preload::None
                && let Some(url) = self.deferred.take()
            {
                self.network = NetworkState::Loading;
                self.send_load(url, &mut out);
            }
            return out;
        }
        if attrs.preload != self.attrs.preload && self.network != NetworkState::Empty {
            out.push(Action::Send(Command::Preload(
                self.effective_preload(attrs),
            )));
        }
        self.attrs = attrs;
        out
    }

    fn effective_preload(&self, attrs: Attributes) -> Preload {
        // `autoplay` overrides `preload` (HTML: a hint that the media
        // will play).
        if attrs.autoplay {
            Preload::Auto
        } else {
            attrs.preload
        }
    }

    /// The media element load algorithm (`load()`, a `src` change, a new
    /// load from `play()`). `now`: the event-loop clock.
    pub fn load(&mut self, now: f64) -> Vec<Action> {
        let mut out = vec![Action::FlushTasks];
        if matches!(self.network, NetworkState::Loading | NetworkState::Idle) {
            Self::fire(&mut out, "abort");
        }
        if self.network != NetworkState::Empty {
            Self::fire(&mut out, "emptied");
            out.push(Action::Send(Command::Reset));
            self.ready = ReadyState::Nothing;
            if !self.paused {
                self.end_play_range(now);
                self.paused = true;
            }
            self.seeking = false;
            let changed = self.position != 0.0;
            self.position = 0.0;
            self.clock = None;
            if changed {
                Self::fire(&mut out, "timeupdate");
            }
            self.duration = f64::NAN;
            self.buffered.clear();
            self.seekable_all = false;
            self.at_end = false;
            self.loaded_data_fired = false;
            self.video_size = (0, 0);
            self.frames = (0, 0);
        }
        self.show_poster = true;
        // Pending play promises are rejected (the playing media is gone).
        self.reject_pending(&mut out, "AbortError");
        if self.rate != self.default_rate {
            self.rate = self.default_rate;
            Self::fire(&mut out, "ratechange");
        }
        self.error = None;
        self.can_autoplay = true;
        self.plays_while_visible = false;
        self.playing_sent = false;
        self.deferred = None;
        self.mode = None;
        self.network = NetworkState::NoSource;
        out.push(Action::Select);
        out
    }

    /// The resource selection algorithm, after its stable state: the
    /// element's candidates now.
    pub fn select(&mut self, candidates: Candidates) -> Vec<Action> {
        let mut out = Vec::new();
        match candidates {
            Candidates::None => {
                self.network = NetworkState::Empty;
                self.mode = None;
                return out;
            }
            Candidates::Attribute(url) => {
                self.network = NetworkState::Loading;
                Self::fire(&mut out, "loadstart");
                self.mode = Some(Mode::Attribute);
                match url {
                    Some(u) => {
                        self.current_src = u.clone();
                        self.fetch(u, &mut out);
                    }
                    None => self.fail_attribute(&mut out, "invalid or empty src"),
                }
            }
            Candidates::Children(list) => {
                self.network = NetworkState::Loading;
                Self::fire(&mut out, "loadstart");
                self.mode = Some(Mode::Children {
                    index: 0,
                    waiting: false,
                });
                self.try_children(&list, 0, &mut out);
            }
        }
        out
    }

    /// Tries `<source>` candidates from `index`.
    fn try_children(&mut self, list: &[Candidate], mut index: usize, out: &mut Vec<Action>) {
        while let Some(c) = list.get(index) {
            let playable = c
                .mime
                .as_deref()
                .is_none_or(|m| m.trim().is_empty() || !can_play_type(m).is_empty());
            match (&c.url, playable) {
                (Some(url), true) => {
                    self.mode = Some(Mode::Children {
                        index,
                        waiting: false,
                    });
                    self.current_src = url.clone();
                    self.fetch(url.clone(), out);
                    return;
                }
                _ => out.push(Action::SourceError(index)),
            }
            index += 1;
        }
        // None left: wait for more `<source>` children.
        self.mode = Some(Mode::Children {
            index,
            waiting: true,
        });
        self.network = NetworkState::NoSource;
    }

    /// A `<source>` child was inserted: an empty element starts selection,
    /// one waiting for candidates resumes with `list` (all candidates).
    pub fn source_inserted(&mut self, list: Option<Vec<Candidate>>) -> Vec<Action> {
        let mut out = Vec::new();
        match (&self.mode, self.network) {
            (_, NetworkState::Empty) => {
                out.push(Action::Select);
                self.network = NetworkState::NoSource;
            }
            (
                Some(Mode::Children {
                    index,
                    waiting: true,
                }),
                _,
            ) => {
                let index = *index;
                if let Some(list) = list
                    && list.len() > index
                {
                    self.network = NetworkState::Loading;
                    self.try_children(&list, index, &mut out);
                }
            }
            _ => {}
        }
        out
    }

    fn fetch(&mut self, url: String, out: &mut Vec<Action>) {
        self.load += 1;
        // `preload="none"` on a paused element: the network goes idle
        // ("suspend") and nothing is fetched, or created, until `play()`
        // or a `preload` change. Media sources and blobs (the resource
        // fetch algorithm's local mode) are not deferred.
        if self.paused
            && self.effective_preload(self.attrs) == Preload::None
            && !url.starts_with("blob:")
        {
            self.deferred = Some(url);
            self.network = NetworkState::Idle;
            Self::fire(out, "suspend");
            return;
        }
        self.send_load(url, out);
    }

    /// Sends load `self.load` of `url` to the player (created for it).
    fn send_load(&mut self, url: String, out: &mut Vec<Action>) {
        let play = !self.paused;
        if play {
            self.playing_sent = true;
        }
        out.push(Action::Send(Command::Load {
            load: self.load,
            url,
            preload: self.effective_preload(self.attrs),
            play,
        }));
        out.push(Action::Send(Command::Volume(
            self.volume as f32,
            self.muted,
        )));
        if self.rate != 1.0 {
            out.push(Action::Send(Command::Rate(self.rate, self.preserves_pitch)));
        }
        if self.attrs.looping {
            out.push(Action::Send(Command::Loop(true)));
        }
    }

    fn fail_attribute(&mut self, out: &mut Vec<Action>, message: &str) {
        self.error = Some((MediaErrorCode::SrcNotSupported, message.to_owned()));
        self.network = NetworkState::NoSource;
        Self::fire(out, "error");
        self.reject_pending(out, "NotSupportedError");
    }

    /// `play()`: `promise` names the returned promise, `allowed` is the
    /// autoplay policy's verdict. The promise may be settled by an action
    /// right away (a rejection) or later.
    pub fn play(&mut self, promise: u64, allowed: bool, now: f64) -> Vec<Action> {
        let mut out = Vec::new();
        if !allowed {
            out.push(Action::Reject(vec![promise], "NotAllowedError"));
            return out;
        }
        if self
            .error
            .as_ref()
            .is_some_and(|(c, _)| *c == MediaErrorCode::SrcNotSupported)
        {
            out.push(Action::Reject(vec![promise], "NotSupportedError"));
            return out;
        }
        self.pending_play.push(promise);
        self.internal_play(&mut out, now);
        out
    }

    fn internal_play(&mut self, out: &mut Vec<Action>, now: f64) {
        if self.network == NetworkState::Empty {
            // The load algorithm's resource selection, without the rest.
            self.network = NetworkState::NoSource;
            out.push(Action::Select);
        }
        if self.ended() {
            out.extend(self.seek(0.0, now));
        }
        if self.paused {
            self.paused = false;
            self.show_poster = false;
            self.play_start = Some(self.current_time(now));
            Self::fire(out, "play");
            if self.ready <= ReadyState::CurrentData {
                Self::fire(out, "waiting");
            } else {
                self.notify_playing(out);
            }
            if let Some(url) = self.deferred.take() {
                // The deferred load starts now, playing when ready.
                self.network = NetworkState::Loading;
                self.send_load(url, out);
            } else if self.load > 0 {
                self.playing_sent = true;
                out.push(Action::Send(Command::Play));
            }
        } else if self.ready >= ReadyState::FutureData {
            let p = self.take_promises();
            if !p.is_empty() {
                out.push(Action::Resolve(p));
            }
        }
        self.can_autoplay = false;
        self.plays_while_visible = false;
    }

    fn notify_playing(&mut self, out: &mut Vec<Action>) {
        Self::fire(out, "playing");
        let p = self.take_promises();
        if !p.is_empty() {
            out.push(Action::Resolve(p));
        }
    }

    /// `pause()`.
    pub fn pause(&mut self, now: f64) -> Vec<Action> {
        let mut out = Vec::new();
        if self.network == NetworkState::Empty {
            self.network = NetworkState::NoSource;
            out.push(Action::Select);
        }
        self.internal_pause(&mut out, now);
        out
    }

    fn internal_pause(&mut self, out: &mut Vec<Action>, now: f64) {
        self.can_autoplay = false;
        self.plays_while_visible = false;
        if !self.paused {
            self.position = self.current_time(now);
            self.end_play_range(now);
            self.paused = true;
            self.clock = None;
            Self::fire(out, "timeupdate");
            Self::fire(out, "pause");
            self.reject_pending(out, "AbortError");
            out.push(Action::Send(Command::Pause));
        }
    }

    /// The element was removed from its document: it pauses (the internal
    /// pause steps), unless it was moved within the document.
    pub fn removed_from_document(&mut self, now: f64) -> Vec<Action> {
        let mut out = Vec::new();
        self.internal_pause(&mut out, now);
        out
    }

    /// The `currentTime` setter, `fastSeek()`: the seek algorithm.
    pub fn seek(&mut self, to: f64, now: f64) -> Vec<Action> {
        let mut out = Vec::new();
        if !to.is_finite() {
            return out;
        }
        if self.ready == ReadyState::Nothing {
            self.default_start = to.max(0.0);
            return out;
        }
        let mut t = to.max(0.0);
        if self.duration.is_finite() {
            t = t.min(self.duration);
        }
        if !self.paused {
            self.end_play_range(now);
            self.play_start = Some(t);
        }
        self.seeking = true;
        self.seek_target = t;
        self.at_end = false;
        self.show_poster = false;
        Self::fire(&mut out, "seeking");
        out.push(Action::Send(Command::Seek(t)));
        out
    }

    /// The `volume` and `muted` setters (the bindings check the range).
    pub fn set_volume(&mut self, volume: f64, muted: bool) -> Vec<Action> {
        let mut out = Vec::new();
        if volume != self.volume || muted != self.muted {
            self.volume = volume;
            self.muted = muted;
            Self::fire(&mut out, "volumechange");
            out.push(Action::Send(Command::Volume(volume as f32, muted)));
        }
        out
    }

    /// The `playbackRate` setter (rates the bindings accept).
    pub fn set_rate(&mut self, rate: f64, now: f64) -> Vec<Action> {
        let mut out = Vec::new();
        if rate != self.rate {
            // The clock continues from here at the new rate.
            self.position = self.current_time(now);
            if let Some(c) = &mut self.clock {
                c.position = self.position;
                c.at = now;
            }
            self.rate = rate;
            Self::fire(&mut out, "ratechange");
            out.push(Action::Send(Command::Rate(rate, self.preserves_pitch)));
        }
        out
    }

    /// The `defaultPlaybackRate` setter.
    pub fn set_default_rate(&mut self, rate: f64) -> Vec<Action> {
        let mut out = Vec::new();
        if rate != self.default_rate {
            self.default_rate = rate;
            Self::fire(&mut out, "ratechange");
        }
        out
    }

    /// The `preservesPitch` setter.
    pub fn set_preserves_pitch(&mut self, keep: bool) -> Vec<Action> {
        self.preserves_pitch = keep;
        vec![Action::Send(Command::Rate(self.rate, keep))]
    }

    /// The player's event for load `load`. `autoplay_allowed` says whether
    /// the autoplay policy lets this element start on its own now.
    pub fn player_event(
        &mut self,
        load: u64,
        event: PlayerEvent,
        now: f64,
        autoplay_allowed: &dyn Fn(bool) -> bool,
    ) -> Vec<Action> {
        let mut out = Vec::new();
        if load != self.load || self.load == 0 {
            return out;
        }
        match event {
            PlayerEvent::Metadata {
                duration,
                seekable,
                video,
            } => {
                if self.ready != ReadyState::Nothing {
                    return out;
                }
                self.duration = duration;
                self.seekable_all = seekable;
                self.video_size = video.unwrap_or((0, 0));
                Self::fire(&mut out, "durationchange");
                self.ready = ReadyState::Metadata;
                Self::fire(&mut out, "loadedmetadata");
                // The natural size became known (HTML fires `resize` for
                // the first size too, after layout saw it).
                if self.video_size != (0, 0) {
                    Self::fire(&mut out, "resize");
                }
                if self.default_start > 0.0 {
                    let t = self.default_start;
                    self.default_start = 0.0;
                    out.extend(self.seek(t, now));
                }
            }
            PlayerEvent::Duration(d) => {
                if d != self.duration {
                    self.duration = d;
                    Self::fire(&mut out, "durationchange");
                }
            }
            PlayerEvent::ReadyState(state) => {
                if self.ready != ReadyState::Nothing {
                    self.ready_changed(state, &mut out, now, autoplay_allowed);
                }
            }
            PlayerEvent::Time { seconds, advancing } => {
                if self.seeking {
                    return out;
                }
                self.position = seconds;
                self.clock = Some(Clock {
                    position: seconds,
                    at: now,
                    advancing,
                });
                // A paused element already reported its position.
                if !self.paused {
                    Self::fire(&mut out, "timeupdate");
                }
            }
            PlayerEvent::Seeked { seconds } => {
                if self.seeking && (seconds - self.seek_target).abs() < 0.5 {
                    self.seeking = false;
                    self.position = seconds;
                    self.clock = Some(Clock {
                        position: seconds,
                        at: now,
                        advancing: false,
                    });
                    Self::fire(&mut out, "timeupdate");
                    Self::fire(&mut out, "seeked");
                }
            }
            PlayerEvent::VideoSize { width, height } => {
                if (width, height) != self.video_size {
                    self.video_size = (width, height);
                    if self.ready != ReadyState::Nothing {
                        Self::fire(&mut out, "resize");
                    }
                }
            }
            PlayerEvent::Quality { total, dropped } => {
                self.frames = (total, dropped.min(total));
            }
            // Frame grabs answer canvas reads (`drawImage(video)`), which
            // the bindings route themselves.
            PlayerEvent::FrameGrab { .. } => {}
            // Presented frames feed `requestVideoFrameCallback`, which the
            // bindings run.
            PlayerEvent::Frame { .. } => {}
            // Media source reports go to the `MediaSource` object.
            PlayerEvent::Mse(_) => {}
            // Decoded audio answers `decodeAudioData`, not the element.
            PlayerEvent::AudioDecoded { .. } | PlayerEvent::Job { .. } => {}
            PlayerEvent::Looped => {
                // HTML: at the end with `loop`, seek to the start.
                self.position = 0.0;
                self.clock = Some(Clock {
                    position: 0.0,
                    at: now,
                    advancing: true,
                });
                if self.play_start.is_some() {
                    self.end_play_range(now);
                    self.play_start = Some(0.0);
                }
                Self::fire(&mut out, "seeking");
                Self::fire(&mut out, "timeupdate");
                Self::fire(&mut out, "seeked");
            }
            PlayerEvent::Ended => {
                if self.attrs.looping {
                    return out;
                }
                if self.duration.is_finite() {
                    self.position = self.duration;
                }
                self.clock = None;
                self.at_end = true;
                Self::fire(&mut out, "timeupdate");
                if !self.paused {
                    self.end_play_range(now);
                    self.paused = true;
                    Self::fire(&mut out, "pause");
                    self.reject_pending(&mut out, "AbortError");
                }
                Self::fire(&mut out, "ended");
            }
            PlayerEvent::Network(activity) => match activity {
                NetworkActivity::Progress => {
                    if self.network == NetworkState::Idle {
                        self.network = NetworkState::Loading;
                    }
                    Self::fire(&mut out, "progress");
                }
                NetworkActivity::Suspended => {
                    if self.network == NetworkState::Loading {
                        self.network = NetworkState::Idle;
                        Self::fire(&mut out, "suspend");
                    }
                }
                NetworkActivity::Stalled => {
                    if self.network == NetworkState::Loading {
                        Self::fire(&mut out, "stalled");
                    }
                }
                NetworkActivity::Complete => {
                    if self.network == NetworkState::Loading {
                        Self::fire(&mut out, "progress");
                        self.network = NetworkState::Idle;
                        Self::fire(&mut out, "suspend");
                    }
                }
            },
            PlayerEvent::Buffered(ranges) => self.buffered = ranges,
            PlayerEvent::Error { code, message } => {
                self.player_failed(code, message, &mut out, now);
            }
        }
        out
    }

    /// The media process is gone (crashed): a decode error for a loaded
    /// resource.
    pub fn player_lost(&mut self, now: f64) -> Vec<Action> {
        self.player_gone(MediaErrorCode::Decode, "the media process ended", now)
    }

    /// The browser gave the element no player (no media service): its
    /// media cannot be played, like media of an unsupported type
    /// (`MEDIA_ERR_SRC_NOT_SUPPORTED`).
    pub fn player_refused(&mut self, now: f64) -> Vec<Action> {
        self.player_gone(MediaErrorCode::SrcNotSupported, "no media player", now)
    }

    fn player_gone(&mut self, code: MediaErrorCode, message: &str, now: f64) -> Vec<Action> {
        let mut out = Vec::new();
        if self.load > 0 && self.error.is_none() && self.network != NetworkState::Empty {
            let load = self.load;
            out.extend(self.player_event(
                load,
                PlayerEvent::Error {
                    code,
                    message: message.into(),
                },
                now,
                &|_| false,
            ));
        }
        out
    }

    fn player_failed(
        &mut self,
        code: MediaErrorCode,
        message: String,
        out: &mut Vec<Action>,
        now: f64,
    ) {
        if self.ready == ReadyState::Nothing && code == MediaErrorCode::SrcNotSupported {
            // The dedicated media source failure steps.
            match self.mode.clone() {
                Some(Mode::Children { index, .. }) => {
                    out.push(Action::SourceError(index));
                    self.mode = Some(Mode::Children {
                        index: index + 1,
                        waiting: true,
                    });
                    self.network = NetworkState::NoSource;
                    out.push(Action::NextSource);
                }
                _ => self.fail_attribute(out, &message),
            }
            return;
        }
        // A fatal network or decode error after metadata.
        self.error = Some((code, message));
        self.network = NetworkState::Idle;
        if !self.paused {
            self.position = self.current_time(now);
            self.clock = None;
        }
        Self::fire(out, "error");
        if self.ready == ReadyState::Nothing {
            self.network = NetworkState::Empty;
            Self::fire(out, "emptied");
        }
    }

    /// After a `<source>` candidate failed: continue with the next one
    /// (the bindings pass all candidates). Returns `None` when the element
    /// is not in children mode (then [`MediaElement::select`] applies).
    pub fn next_source(&mut self, list: &[Candidate]) -> Option<Vec<Action>> {
        let Some(Mode::Children {
            index,
            waiting: true,
        }) = self.mode.clone()
        else {
            return None;
        };
        if self.ready != ReadyState::Nothing || self.error.is_some() {
            return None;
        }
        let mut out = Vec::new();
        self.network = NetworkState::Loading;
        self.try_children(list, index, &mut out);
        Some(out)
    }

    fn ready_changed(
        &mut self,
        state: ReadyState,
        out: &mut Vec<Action>,
        now: f64,
        autoplay_allowed: &dyn Fn(bool) -> bool,
    ) {
        let old = self.ready;
        if state == old {
            return;
        }
        // Never back to HAVE_NOTHING from the player (only a new load).
        let state = state.max(ReadyState::Metadata);
        self.ready = state;
        if old >= ReadyState::FutureData && state <= ReadyState::CurrentData {
            if !self.paused && !self.ended() && !self.seeking {
                self.position = self.current_time(now);
                self.clock = None;
                Self::fire(out, "timeupdate");
                Self::fire(out, "waiting");
            }
            return;
        }
        if state >= ReadyState::CurrentData && !self.loaded_data_fired {
            self.loaded_data_fired = true;
            Self::fire(out, "loadeddata");
        }
        if old <= ReadyState::CurrentData && state >= ReadyState::FutureData {
            Self::fire(out, "canplay");
            if !self.paused {
                self.notify_playing(out);
            }
        }
        if state == ReadyState::EnoughData {
            self.autoplay(out, now, autoplay_allowed);
            Self::fire(out, "canplaythrough");
        }
    }

    /// Starts an element with `autoplay` whose data is there, if the policy
    /// allows it. What may play only because it is muted plays only while
    /// it is on screen, as in Chrome.
    fn autoplay(
        &mut self,
        out: &mut Vec<Action>,
        now: f64,
        autoplay_allowed: &dyn Fn(bool) -> bool,
    ) {
        if !(self.paused && self.can_autoplay && self.attrs.autoplay) {
            return;
        }
        let always = autoplay_allowed(false);
        if !always && !(self.visible && self.silent() && autoplay_allowed(true)) {
            return;
        }
        self.paused = false;
        self.show_poster = false;
        self.play_start = Some(self.current_time(now));
        Self::fire(out, "play");
        self.notify_playing(out);
        self.playing_sent = true;
        out.push(Action::Send(Command::Play));
        self.can_autoplay = false;
        self.plays_while_visible = !always;
    }

    fn silent(&self) -> bool {
        self.muted || self.volume == 0.0
    }

    /// Whether it matters if the element is on screen: it plays, or waits
    /// to play, because of `autoplay`.
    pub fn watches_visibility(&self) -> bool {
        self.attrs.autoplay
            && self.silent()
            && if self.paused {
                self.can_autoplay && self.ready == ReadyState::EnoughData
            } else {
                self.plays_while_visible
            }
    }

    /// The element came on screen or left it (videos start as not visible
    /// where that is told): one that plays because of `autoplay` alone
    /// pauses, and goes on when it is back.
    pub fn set_visible(
        &mut self,
        visible: bool,
        now: f64,
        autoplay_allowed: &dyn Fn(bool) -> bool,
    ) -> Vec<Action> {
        let mut out = Vec::new();
        self.visible = visible;
        if visible {
            if self.ready == ReadyState::EnoughData {
                self.autoplay(&mut out, now, autoplay_allowed);
            }
        } else if self.plays_while_visible && self.silent() && !self.paused {
            self.internal_pause(&mut out, now);
            self.can_autoplay = true;
        }
        out
    }
}

/// Adds `r` to a sorted list of disjoint ranges.
fn add_range(list: &mut Vec<(f64, f64)>, r: (f64, f64)) {
    let (a, b) = if r.0 <= r.1 { r } else { (r.1, r.0) };
    if !(a.is_finite() && b.is_finite()) || b - a <= 0.0 {
        return;
    }
    list.push((a, b));
    list.sort_by(|x, y| x.0.total_cmp(&y.0));
    let mut out: Vec<(f64, f64)> = Vec::new();
    for (a, b) in list.drain(..) {
        match out.last_mut() {
            Some(last) if a <= last.1 => last.1 = last.1.max(b),
            _ => out.push((a, b)),
        }
    }
    *list = out;
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fired(actions: &[Action]) -> Vec<&'static str> {
        actions
            .iter()
            .filter_map(|a| match a {
                Action::Fire(e) => Some(*e),
                _ => None,
            })
            .collect()
    }

    fn sent(actions: &[Action]) -> Vec<Command> {
        actions
            .iter()
            .filter_map(|a| match a {
                Action::Send(c) => Some(c.clone()),
                _ => None,
            })
            .collect()
    }

    fn yes(_: bool) -> bool {
        true
    }

    fn loaded(url: &str) -> MediaElement {
        let mut e = MediaElement::new(false);
        let a = e.load(0.0);
        assert!(a.contains(&Action::Select));
        let a = e.select(Candidates::Attribute(Some(url.into())));
        assert_eq!(fired(&a), ["loadstart"]);
        assert!(matches!(sent(&a)[0], Command::Load { load: 1, .. }));
        assert_eq!(e.network_state(), NetworkState::Loading);
        e
    }

    fn deferred(url: &str) -> MediaElement {
        let mut e = MediaElement::new(false);
        e.set_attributes(Attributes {
            preload: Preload::None,
            ..Attributes::default()
        });
        e.load(0.0);
        let a = e.select(Candidates::Attribute(Some(url.into())));
        assert_eq!(fired(&a), ["loadstart", "suspend"]);
        assert!(sent(&a).is_empty(), "no player for preload=none: {a:?}");
        assert_eq!(e.network_state(), NetworkState::Idle);
        e
    }

    #[test]
    fn preload_none_creates_no_player_until_play() {
        let mut e = deferred("https://a/v.webm");
        let a = e.play(7, true, 0.0);
        assert!(
            matches!(&sent(&a)[0], Command::Load { load: 1, url, play: true, .. } if url == "https://a/v.webm"),
            "{a:?}"
        );
        assert!(!sent(&a).contains(&Command::Play), "the load plays");
        assert_eq!(e.network_state(), NetworkState::Loading);
        // A new load forgets the deferred one.
        let mut e = deferred("https://a/v.webm");
        e.load(0.0);
        let a = e.play(8, true, 0.0);
        assert!(!sent(&a).iter().any(|c| matches!(c, Command::Load { .. })));
    }

    #[test]
    fn preload_none_loads_when_preload_changes() {
        let mut e = deferred("https://a/v.webm");
        let a = e.set_attributes(Attributes {
            preload: Preload::None,
            looping: true,
            ..Attributes::default()
        });
        assert!(sent(&a).iter().all(|c| !matches!(c, Command::Load { .. })));
        let a = e.set_attributes(Attributes {
            preload: Preload::Metadata,
            looping: true,
            ..Attributes::default()
        });
        let cmds = sent(&a);
        assert!(
            matches!(
                &cmds[0],
                Command::Load {
                    play: false,
                    preload: Preload::Metadata,
                    ..
                }
            ),
            "{cmds:?}"
        );
        assert!(cmds.contains(&Command::Loop(true)));
        assert_eq!(e.network_state(), NetworkState::Loading);
        // Media sources attach at once.
        let mut e = MediaElement::new(false);
        e.set_attributes(Attributes {
            preload: Preload::None,
            ..Attributes::default()
        });
        e.load(0.0);
        let a = e.select(Candidates::Attribute(Some("blob:https://a/1".into())));
        assert!(matches!(sent(&a)[0], Command::Load { .. }));
    }

    #[test]
    fn can_play_type_is_honest() {
        assert_eq!(can_play_type("audio/mpeg"), "probably");
        assert_eq!(can_play_type("audio/ogg"), "maybe");
        assert_eq!(can_play_type("audio/ogg; codecs=vorbis"), "probably");
        assert_eq!(
            can_play_type("audio/ogg; codecs=\"vorbis, flac\""),
            "probably"
        );
        assert_eq!(can_play_type("audio/ogg; codecs=theora"), "");
        assert_eq!(can_play_type("audio/wav; codecs=1"), "probably");
        assert_eq!(can_play_type("AUDIO/FLAC"), "probably");
        assert_eq!(can_play_type("audio/webm; codecs=vorbis"), "probably");
        let opus = if decodes(AudioCodec::Opus) {
            "probably"
        } else {
            ""
        };
        assert_eq!(can_play_type("audio/ogg; codecs=opus"), opus);
        assert_eq!(can_play_type("audio/webm; codecs=opus"), opus);
        // OS decoders (M4): as the system says.
        let os = crate::caps::os_codecs();
        let yes_if = |ok: bool| if ok { "probably" } else { "" };
        let video = decodes_video();
        for (t, ok) in [
            ("audio/mp4; codecs=mp4a.40.2", os.aac),
            ("audio/mp4; codecs=\"mp4a.40.5\"", os.aac),
            ("audio/x-m4a; codecs=mp4a.40.29", os.aac),
            ("video/mp4; codecs=avc1.42E01E", video && os.h264),
            (
                "video/mp4; codecs=\"avc3.640028, mp4a.40.2\"",
                video && os.h264 && os.aac,
            ),
            (
                "video/mp4; codecs=\"avc1.4D401E, mp4a.40.2\"",
                video && os.h264 && os.aac,
            ),
            ("video/mp4; codecs=hev1.1.6.L93.B0", video && os.hevc),
            ("video/mp4; codecs=hvc1.1.6.L93.B0", video && os.hevc),
            (
                "video/mp4; codecs=\"av01.0.05M.08, mp4a.40.2\"",
                video && os.aac,
            ),
        ] {
            assert_eq!(can_play_type(t), yes_if(ok), "{t}");
        }
        let m4a = if decodes(AudioCodec::Aac) || decodes(AudioCodec::Opus) {
            "maybe"
        } else {
            ""
        };
        assert_eq!(can_play_type("audio/mp4"), m4a);
        for no in [
            "audio/aac",
            "audio/mp4; codecs=avc1.42E01E",
            "video/mp4; codecs=avc1.6E0028",
            "video/mp4; codecs=mp4a.40.1",
            "application/vnd.apple.mpegurl",
            "video/webm; codecs=avc1.42E01E",
            "video/webm; codecs=theora",
            "video/ogg",
            "application/x-mpegURL",
            "",
            "text/html",
        ] {
            assert_eq!(can_play_type(no), "", "{no}");
        }
        let (maybe, probably) = if decodes_video() {
            ("maybe", "probably")
        } else {
            ("", "")
        };
        assert_eq!(can_play_type("video/webm"), maybe);
        assert_eq!(can_play_type("video/mp4"), maybe);
        for yes in [
            "video/webm; codecs=vp8",
            "video/webm; codecs=\"vp8, vorbis\"",
            "video/webm; codecs=vp9",
            "video/webm; codecs=vp9.0",
            "video/webm; codecs=\"vp09.00.10.08\"",
            "VIDEO/WEBM; CODECS=\"AV01.0.05M.08\"",
            "video/mp4; codecs=av01.0.05M.08",
            "video/mp4; codecs=\"vp09.00.10.08\"",
        ] {
            assert_eq!(can_play_type(yes), probably, "{yes}");
        }
        let with_opus = if decodes_video() && decodes(AudioCodec::Opus) {
            "probably"
        } else {
            ""
        };
        assert_eq!(can_play_type("video/webm; codecs=\"vp9, opus\""), with_opus);
        assert_eq!(
            can_play_type("video/mp4; codecs=\"av01.0.05M.08, opus\""),
            with_opus
        );
    }

    #[test]
    fn a_load_goes_through_the_ready_states() {
        let mut e = loaded("https://a/x.mp3");
        let a = e.player_event(
            1,
            PlayerEvent::Metadata {
                duration: 10.0,
                seekable: true,
                video: None,
            },
            1.0,
            &yes,
        );
        assert_eq!(fired(&a), ["durationchange", "loadedmetadata"]);
        assert_eq!(e.duration(), 10.0);
        assert_eq!(e.seekable(), vec![(0.0, 10.0)]);
        let a = e.player_event(
            1,
            PlayerEvent::ReadyState(ReadyState::EnoughData),
            2.0,
            &yes,
        );
        assert_eq!(fired(&a), ["loadeddata", "canplay", "canplaythrough"]);
        // Events of another load are ignored.
        assert!(e.player_event(7, PlayerEvent::Ended, 3.0, &yes).is_empty());
        let a = e.player_event(
            1,
            PlayerEvent::Network(NetworkActivity::Suspended),
            3.0,
            &yes,
        );
        assert_eq!(fired(&a), ["suspend"]);
        assert_eq!(e.network_state(), NetworkState::Idle);
    }

    #[test]
    fn play_resolves_when_playing_and_pause_rejects() {
        let mut e = loaded("https://a/x.mp3");
        let a = e.play(1, true, 0.0);
        assert_eq!(fired(&a), ["play", "waiting"]);
        assert_eq!(sent(&a), [Command::Play]);
        assert!(!e.paused());
        e.player_event(
            1,
            PlayerEvent::Metadata {
                duration: 5.0,
                seekable: true,
                video: None,
            },
            1.0,
            &yes,
        );
        let a = e.player_event(
            1,
            PlayerEvent::ReadyState(ReadyState::FutureData),
            2.0,
            &yes,
        );
        assert_eq!(fired(&a), ["loadeddata", "canplay", "playing"]);
        assert!(a.contains(&Action::Resolve(vec![1])));
        // Playing: play() resolves right away.
        let a = e.play(2, true, 3.0);
        assert_eq!(a, vec![Action::Resolve(vec![2])]);
        // A play() whose promise is pending when pause() comes is rejected.
        let mut e2 = loaded("https://a/y.mp3");
        e2.play(5, true, 0.0);
        let a = e2.pause(1.0);
        assert_eq!(fired(&a), ["timeupdate", "pause"]);
        assert!(a.contains(&Action::Reject(vec![5], "AbortError")));
        assert!(e2.paused());
        // The autoplay policy.
        assert_eq!(
            e2.play(6, false, 2.0),
            vec![Action::Reject(vec![6], "NotAllowedError")]
        );
    }

    #[test]
    fn the_clock_extrapolates_and_seeking_reports() {
        let mut e = loaded("https://a/x.mp3");
        e.player_event(
            1,
            PlayerEvent::Metadata {
                duration: 100.0,
                seekable: true,
                video: None,
            },
            0.0,
            &yes,
        );
        e.player_event(
            1,
            PlayerEvent::ReadyState(ReadyState::EnoughData),
            0.0,
            &yes,
        );
        e.play(1, true, 0.0);
        let a = e.player_event(
            1,
            PlayerEvent::Time {
                seconds: 2.0,
                advancing: true,
            },
            1000.0,
            &yes,
        );
        assert_eq!(fired(&a), ["timeupdate"]);
        assert!((e.current_time(1500.0) - 2.5).abs() < 1e-9);
        // Stable within a task (same clock value).
        assert_eq!(e.current_time(1500.0), e.current_time(1500.0));
        let a = e.seek(50.0, 1600.0);
        assert_eq!(fired(&a), ["seeking"]);
        assert_eq!(sent(&a), [Command::Seek(50.0)]);
        assert!(e.seeking());
        assert_eq!(e.current_time(2000.0), 50.0);
        let a = e.player_event(1, PlayerEvent::Seeked { seconds: 50.0 }, 2000.0, &yes);
        assert_eq!(fired(&a), ["timeupdate", "seeked"]);
        assert!(!e.seeking());
        // Seeks beyond the end clamp.
        e.seek(1e9, 2100.0);
        assert_eq!(e.current_time(2100.0), 100.0);
    }

    #[test]
    fn the_end_pauses_and_ended_is_reported() {
        let mut e = loaded("https://a/x.mp3");
        e.player_event(
            1,
            PlayerEvent::Metadata {
                duration: 3.0,
                seekable: true,
                video: None,
            },
            0.0,
            &yes,
        );
        e.player_event(
            1,
            PlayerEvent::ReadyState(ReadyState::EnoughData),
            0.0,
            &yes,
        );
        e.play(1, true, 0.0);
        let a = e.player_event(1, PlayerEvent::Ended, 3000.0, &yes);
        assert_eq!(fired(&a), ["timeupdate", "pause", "ended"]);
        assert!(e.ended() && e.paused());
        assert_eq!(e.current_time(4000.0), 3.0);
        // play() at the end starts over.
        let a = e.play(2, true, 5000.0);
        assert!(sent(&a).contains(&Command::Seek(0.0)));
        assert!(!e.ended());
        assert_eq!(e.played(5000.0), vec![(0.0, 3.0)]);
    }

    #[test]
    fn autoplay_follows_the_policy() {
        let mut e = MediaElement::new(true);
        e.set_attributes(Attributes {
            autoplay: true,
            ..Attributes::default()
        });
        e.load(0.0);
        let a = e.select(Candidates::Attribute(Some("https://a/x.mp3".into())));
        assert!(matches!(
            sent(&a)[0],
            Command::Load {
                preload: Preload::Auto,
                play: false,
                ..
            }
        ));
        e.player_event(
            1,
            PlayerEvent::Metadata {
                duration: 3.0,
                seekable: true,
                video: None,
            },
            0.0,
            &yes,
        );
        let muted_only = |muted: bool| muted;
        let a = e.player_event(
            1,
            PlayerEvent::ReadyState(ReadyState::EnoughData),
            0.0,
            &muted_only,
        );
        assert_eq!(
            fired(&a),
            ["loadeddata", "canplay", "play", "playing", "canplaythrough"]
        );
        assert!(sent(&a).contains(&Command::Play));
        // Unmuted autoplay without activation: blocked, stays paused.
        let mut e = MediaElement::new(false);
        e.set_attributes(Attributes {
            autoplay: true,
            ..Attributes::default()
        });
        e.load(0.0);
        e.select(Candidates::Attribute(Some("https://a/x.mp3".into())));
        e.player_event(
            1,
            PlayerEvent::Metadata {
                duration: 3.0,
                seekable: true,
                video: None,
            },
            0.0,
            &yes,
        );
        let a = e.player_event(
            1,
            PlayerEvent::ReadyState(ReadyState::EnoughData),
            0.0,
            &muted_only,
        );
        assert_eq!(fired(&a), ["loadeddata", "canplay", "canplaythrough"]);
        assert!(e.paused());
    }

    #[test]
    fn source_children_are_tried_in_order() {
        let mut e = MediaElement::new(false);
        e.load(0.0);
        let list = vec![
            Candidate {
                url: Some("https://a/x.mp4".into()),
                mime: Some("video/mp4; codecs=avc1.6E0028".into()),
            },
            Candidate {
                url: None,
                mime: None,
            },
            Candidate {
                url: Some("https://a/x.ogg".into()),
                mime: Some("audio/ogg".into()),
            },
            Candidate {
                url: Some("https://a/x.mp3".into()),
                mime: None,
            },
        ];
        let a = e.select(Candidates::Children(list.clone()));
        assert_eq!(
            a.iter()
                .filter(|a| matches!(a, Action::SourceError(_)))
                .count(),
            2
        );
        assert_eq!(e.current_src(), "https://a/x.ogg");
        // The ogg fails: an error at that source, then the mp3.
        let a = e.player_event(
            1,
            PlayerEvent::Error {
                code: MediaErrorCode::SrcNotSupported,
                message: "no".into(),
            },
            1.0,
            &yes,
        );
        assert!(a.contains(&Action::SourceError(2)));
        assert!(e.error().is_none());
        let a = e.next_source(&list).unwrap();
        assert!(
            matches!(&sent(&a)[0], Command::Load { url, load: 2, .. } if url == "https://a/x.mp3")
        );
        // The mp3 fails too: waiting for more sources, no element error.
        e.player_event(
            2,
            PlayerEvent::Error {
                code: MediaErrorCode::SrcNotSupported,
                message: "no".into(),
            },
            1.0,
            &yes,
        );
        let a = e.next_source(&list).unwrap();
        assert!(sent(&a).is_empty());
        assert_eq!(e.network_state(), NetworkState::NoSource);
        // A new source child resumes.
        let mut more = list.clone();
        more.push(Candidate {
            url: Some("https://a/z.flac".into()),
            mime: Some("audio/flac".into()),
        });
        let a = e.source_inserted(Some(more));
        assert!(matches!(&sent(&a)[0], Command::Load { url, .. } if url == "https://a/z.flac"));
    }

    #[test]
    fn a_bad_src_attribute_is_an_element_error() {
        let mut e = MediaElement::new(false);
        e.load(0.0);
        e.play(9, true, 0.0);
        let a = e.select(Candidates::Attribute(None));
        assert_eq!(fired(&a), ["loadstart", "error"]);
        assert!(a.contains(&Action::Reject(vec![9], "NotSupportedError")));
        assert_eq!(e.error().unwrap().0, MediaErrorCode::SrcNotSupported);
        assert_eq!(e.network_state(), NetworkState::NoSource);
        assert_eq!(
            e.play(10, true, 0.0),
            vec![Action::Reject(vec![10], "NotSupportedError")]
        );
        // A new load clears the error.
        let a = e.load(1.0);
        assert!(fired(&a).contains(&"emptied"));
        assert!(e.error().is_none());
    }

    #[test]
    fn volume_and_rate_fire_once_per_change() {
        let mut e = MediaElement::new(false);
        assert_eq!(fired(&e.set_volume(0.5, false)), ["volumechange"]);
        assert!(e.set_volume(0.5, false).is_empty());
        assert_eq!(fired(&e.set_volume(0.5, true)), ["volumechange"]);
        assert_eq!(fired(&e.set_rate(2.0, 0.0)), ["ratechange"]);
        assert!(e.set_rate(2.0, 0.0).is_empty());
        // A load resets the rate to the default.
        e.load(0.0);
        assert_eq!(e.playback_rate(), 1.0);
    }

    #[test]
    fn video_size_resize_and_quality() {
        let mut e = loaded("https://a/x.webm");
        assert_eq!(e.video_size(), (0, 0));
        assert!(e.shows_poster());
        let a = e.player_event(
            1,
            PlayerEvent::Metadata {
                duration: 10.0,
                seekable: true,
                video: Some((640, 360)),
            },
            0.0,
            &yes,
        );
        assert_eq!(fired(&a), ["durationchange", "loadedmetadata", "resize"]);
        assert_eq!(e.video_size(), (640, 360));
        // The same size again: no event; a new one: `resize`.
        let same = PlayerEvent::VideoSize {
            width: 640,
            height: 360,
        };
        assert!(fired(&e.player_event(1, same, 1.0, &yes)).is_empty());
        let a = e.player_event(
            1,
            PlayerEvent::VideoSize {
                width: 1280,
                height: 720,
            },
            1.0,
            &yes,
        );
        assert_eq!(fired(&a), ["resize"]);
        assert_eq!(e.video_size(), (1280, 720));
        e.player_event(
            1,
            PlayerEvent::Quality {
                total: 30,
                dropped: 2,
            },
            1.0,
            &yes,
        );
        assert_eq!(e.frame_counts(), (30, 2));
        // The poster shows until playback starts, even with data.
        e.player_event(
            1,
            PlayerEvent::ReadyState(ReadyState::EnoughData),
            1.0,
            &yes,
        );
        assert!(e.shows_poster());
        e.play(1, true, 2.0);
        assert!(!e.shows_poster());
        // A new load forgets the size and the counters.
        let a = e.load(3.0);
        assert!(!fired(&a).contains(&"resize"));
        assert_eq!(e.video_size(), (0, 0));
        assert_eq!(e.frame_counts(), (0, 0));
        assert!(e.shows_poster());
        // Audio-only media: no `resize`.
        let mut e = loaded("https://a/x.mp3");
        let a = e.player_event(
            1,
            PlayerEvent::Metadata {
                duration: 10.0,
                seekable: true,
                video: None,
            },
            0.0,
            &yes,
        );
        assert_eq!(fired(&a), ["durationchange", "loadedmetadata"]);
    }

    /// A video playing because of `autoplay` alone pauses off screen and
    /// goes on when it is back; a script's `play()` or `pause()` ends that.
    #[test]
    fn muted_autoplay_plays_only_on_screen() {
        let muted_only = |muted: bool| muted;
        let video = |policy: &dyn Fn(bool) -> bool| {
            let mut e = MediaElement::new(true);
            e.set_attributes(Attributes {
                autoplay: true,
                ..Attributes::default()
            });
            assert!(e.set_visible(false, 0.0, policy).is_empty());
            e.load(0.0);
            e.select(Candidates::Attribute(Some("https://a/x.webm".into())));
            e.player_event(
                1,
                PlayerEvent::Metadata {
                    duration: 3.0,
                    seekable: true,
                    video: Some((320, 240)),
                },
                0.0,
                policy,
            );
            assert!(!e.watches_visibility());
            let event = PlayerEvent::ReadyState(ReadyState::EnoughData);
            let a = e.player_event(1, event, 0.0, policy);
            (e, a)
        };
        let (mut e, a) = video(&muted_only);
        assert_eq!(fired(&a), ["loadeddata", "canplay", "canplaythrough"]);
        assert!(e.paused() && e.watches_visibility() && e.busy());
        let a = e.set_visible(true, 0.0, &muted_only);
        assert_eq!(fired(&a), ["play", "playing"]);
        assert!(sent(&a).contains(&Command::Play) && e.watches_visibility());
        let a = e.set_visible(false, 0.0, &muted_only);
        assert_eq!(fired(&a), ["timeupdate", "pause"]);
        assert!(sent(&a).contains(&Command::Pause) && e.watches_visibility());
        assert_eq!(
            fired(&e.set_visible(true, 0.0, &muted_only)),
            ["play", "playing"]
        );
        // With sound turned on, or started by a script, it goes on.
        e.set_volume(1.0, false);
        assert!(!e.watches_visibility());
        assert!(e.set_visible(false, 0.0, &muted_only).is_empty());
        let (mut e, _) = video(&muted_only);
        e.play(1, true, 0.0);
        assert!(!e.watches_visibility());
        assert!(e.set_visible(false, 0.0, &muted_only).is_empty());
        // Paused by a script, it stays paused.
        e.pause(0.0);
        assert!(e.set_visible(true, 0.0, &muted_only).is_empty() && e.paused());
        // Where media may play with sound anyway, it need not show.
        let (e, _) = video(&yes);
        assert!(!e.paused() && !e.watches_visibility());
    }

    #[test]
    fn muted_video_autoplays() {
        // `<video autoplay muted>`: the muted content attribute is the
        // default muted state, and muted media may autoplay.
        let mut e = MediaElement::new(true);
        e.set_attributes(Attributes {
            autoplay: true,
            ..Attributes::default()
        });
        e.load(0.0);
        e.select(Candidates::Attribute(Some("https://a/x.webm".into())));
        e.player_event(
            1,
            PlayerEvent::Metadata {
                duration: 3.0,
                seekable: true,
                video: Some((320, 240)),
            },
            0.0,
            &yes,
        );
        let a = e.player_event(
            1,
            PlayerEvent::ReadyState(ReadyState::EnoughData),
            0.0,
            &|muted| muted,
        );
        assert!(sent(&a).contains(&Command::Play));
        assert!(!e.paused() && !e.shows_poster());
    }

    #[test]
    fn played_ranges_merge() {
        let mut v = Vec::new();
        add_range(&mut v, (2.0, 3.0));
        add_range(&mut v, (0.0, 1.0));
        add_range(&mut v, (0.5, 2.5));
        assert_eq!(v, vec![(0.0, 3.0)]);
        add_range(&mut v, (5.0, 5.0));
        assert_eq!(v.len(), 1);
    }
}
