//! Demuxing and decoding of audio resources in the media process
//! (docs/design-media.md §3, §4): symphonia's readers for MP3, FLAC, Ogg,
//! WAV and WebM/Matroska, symphonia's decoders for MP3, FLAC, Vorbis and
//! PCM, and the bundled libopus (`rustomium-media-native`, feature
//! `native`) for Opus. AAC is off (D5).
//!
//! [`AudioDecoder`] reads any [`MediaSource`] (the player's progressive
//! download, or bytes in memory) and produces interleaved `f32` chunks with
//! their presentation time. Everything it reads is untrusted: symphonia is
//! safe Rust with its own limits, the Opus glue ([`opus_layout`]) checks
//! every field, and decoded samples are bounded by the PCM ring's reader
//! anyway. The `media_decode` fuzz target drives this module.
//!
//! [`PacketDecoder`] is the codec half alone, fed packets one at a time:
//! the WebM/MP4 video pipeline (`av`, private) demuxes with its own
//! parsers ([`crate::demux`]) and decodes Opus and Vorbis through it.

use std::fmt;

use symphonia::core::codecs::CodecParameters;
use symphonia::core::codecs::audio::well_known::CODEC_ID_OPUS;
use symphonia::core::codecs::audio::{AudioDecoder as SymphoniaDecoder, AudioDecoderOptions};
use symphonia::core::errors::Error as SymphoniaError;
use symphonia::core::formats::probe::Hint;
use symphonia::core::formats::{FormatOptions, FormatReader, SeekMode, SeekTo, TrackType};
use symphonia::core::io::{MediaSource, MediaSourceStream, MediaSourceStreamOptions};
use symphonia::core::meta::MetadataOptions;
use symphonia::core::packet::Packet;
use symphonia::core::units::{Time, TimeBase, Timestamp};

use crate::ring::pcm::PcmFormat;

/// Why a resource cannot be played or decoding stopped.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DecodeError {
    /// Not a format or codec this build plays (`MEDIA_ERR_SRC_NOT_SUPPORTED`).
    Unsupported(String),
    /// The data is corrupt beyond recovery (`MEDIA_ERR_DECODE`).
    Corrupt(String),
    /// The bytes could not be fetched (`MEDIA_ERR_NETWORK`).
    Network(String),
    /// The read was interrupted by the player (a seek, a new load, the end
    /// of the player): not an error of the resource.
    Interrupted,
}

impl fmt::Display for DecodeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            DecodeError::Unsupported(m) => write!(f, "unsupported media: {m}"),
            DecodeError::Corrupt(m) => write!(f, "cannot decode the media: {m}"),
            DecodeError::Network(m) => write!(f, "network error: {m}"),
            DecodeError::Interrupted => f.write_str("interrupted"),
        }
    }
}

impl std::error::Error for DecodeError {}

/// The `io::Error` a source returns when the player interrupts a blocked
/// read (its message; the kind is `Interrupted`).
pub const INTERRUPTED: &str = "rustomium media read interrupted";

fn io_error(e: &std::io::Error, at_start: bool) -> DecodeError {
    if e.kind() == std::io::ErrorKind::Interrupted {
        return DecodeError::Interrupted;
    }
    if e.kind() == std::io::ErrorKind::UnexpectedEof {
        return if at_start {
            DecodeError::Unsupported("the resource is empty or truncated".into())
        } else {
            DecodeError::Corrupt("unexpected end of data".into())
        };
    }
    DecodeError::Network(e.to_string())
}

/// Codecs a stream may use, as `canPlayType` reports them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AudioCodec {
    /// MPEG-1/2 Layer III.
    Mp3,
    /// FLAC.
    Flac,
    /// Vorbis.
    Vorbis,
    /// Opus (needs the `native` feature: libopus).
    Opus,
    /// Linear PCM (WAV).
    Pcm,
    /// AAC (LC, HE-AAC v1/v2): OS decoders only ([`crate::caps`]).
    Aac,
}

/// Whether this build (and, for AAC, this system: [`crate::caps`])
/// decodes `codec`.
pub fn decodes(codec: AudioCodec) -> bool {
    match codec {
        AudioCodec::Opus => cfg!(feature = "native"),
        AudioCodec::Aac => crate::caps::os_codecs().aac,
        _ => true,
    }
}

/// What the media process learns when it opens a resource.
#[derive(Debug, Clone, PartialEq)]
pub struct StreamInfo {
    /// Rate and channels of the decoded audio.
    pub format: PcmFormat,
    /// Duration in seconds, if the container says (`None`: unknown, the
    /// element reports `Infinity`).
    pub duration: Option<f64>,
    /// The container has tracks that are not audio (video).
    pub has_video: bool,
    /// The audio codec.
    pub codec: AudioCodec,
}

/// Most consecutive undecodable packets before giving up.
pub(crate) const MAX_BAD_PACKETS: u32 = 64;

enum Codec {
    Symphonia(Box<dyn SymphoniaDecoder>),
    #[cfg(feature = "native")]
    Opus {
        decoder: rustomium_media_native::opus::OpusDecoder,
        /// For a fresh decoder after a seek.
        layout: rustomium_media_native::opus::OpusLayout,
        /// The OpusHead output gain as a factor.
        gain: f32,
    },
    /// AAC through the OS decoder.
    #[cfg(feature = "native")]
    Os(rustomium_media_native::os::OsAudioDecoder),
}

/// A decoded chunk.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Decoded {
    /// Presentation time of the first frame, in seconds.
    pub start: f64,
    /// Interleaved samples, [`StreamInfo::format`]'s channel count.
    pub samples: Vec<f32>,
}

/// One resource's audio track: demuxer plus decoder.
pub struct AudioDecoder {
    reader: Box<dyn FormatReader>,
    track: u32,
    codec: PacketDecoder,
    time_base: Option<TimeBase>,
    info: StreamInfo,
    /// After a seek: output before this time is dropped (accurate seeks).
    skip_until: Option<f64>,
    scratch: Vec<f32>,
}

impl fmt::Debug for AudioDecoder {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AudioDecoder")
            .field("track", &self.track)
            .field("info", &self.info)
            .finish_non_exhaustive()
    }
}

/// Most samples [`decode_all`] produces (all channels; 1 GiB of `f32`).
pub const MAX_DECODED_SAMPLES: usize = 1 << 28;

/// Decodes a whole file in memory (`decodeAudioData`, in the media
/// process): MP3, FLAC, Ogg, WAV and WebM through symphonia (Opus with the
/// bundled libopus), MP4/M4A audio through our demuxer and its decoder
/// (AAC: the OS decoder). Returns the format and interleaved samples.
pub fn decode_all(bytes: Vec<u8>) -> Result<(PcmFormat, Vec<f32>), DecodeError> {
    if crate::demux::sniff(&bytes[..bytes.len().min(16)]) == Some(crate::demux::Container::Mp4) {
        return decode_mp4(bytes);
    }
    let mut d = AudioDecoder::open(Box::new(std::io::Cursor::new(bytes)), None)?;
    let format = d.info().format;
    let mut out = Vec::new();
    while let Some(chunk) = d.next_chunk()? {
        if out.len() + chunk.samples.len() > MAX_DECODED_SAMPLES {
            return Err(DecodeError::Unsupported(
                "the decoded audio is too long".into(),
            ));
        }
        out.extend_from_slice(&chunk.samples);
    }
    Ok((format, out))
}

fn decode_mp4(bytes: Vec<u8>) -> Result<(PcmFormat, Vec<f32>), DecodeError> {
    use symphonia::core::units::Duration as Ticks;
    let mut demuxer = crate::demux::open(Box::new(std::io::Cursor::new(bytes)))
        .map_err(|e| DecodeError::Unsupported(e.to_string()))?;
    let track = demuxer
        .tracks()
        .iter()
        .find(|t| t.kind == crate::demux::TrackKind::Audio)
        .cloned()
        .ok_or_else(|| DecodeError::Unsupported("no audio track".into()))?;
    demuxer.select(&[track.id]);
    let mut decoder = PacketDecoder::for_track(&track)?;
    let format = decoder.format();
    let mut out = Vec::new();
    let mut samples = Vec::new();
    let mut bad = 0;
    while let Some(p) = demuxer
        .next_packet()
        .map_err(|e| DecodeError::Corrupt(e.to_string()))?
    {
        if p.track != track.id {
            continue;
        }
        let packet = Packet::new(0, Timestamp::new(0), Ticks::new(0), p.data);
        if decoder.decode(&packet, &mut samples).is_err() {
            bad += 1;
            if bad > MAX_BAD_PACKETS {
                return Err(DecodeError::Corrupt("too many bad audio packets".into()));
            }
            continue;
        }
        if out.len() + samples.len() > MAX_DECODED_SAMPLES {
            return Err(DecodeError::Unsupported(
                "the decoded audio is too long".into(),
            ));
        }
        out.extend_from_slice(&samples);
    }
    Ok((format, out))
}

/// The Opus channel layout from an `OpusHead` (RFC 7845 §5.1; also the
/// WebM `CodecPrivate`): `(channels, streams, coupled, mapping, pre_skip,
/// gain_q8)`. `None` for anything malformed or unsupported.
pub fn opus_layout(head: &[u8]) -> Option<(u8, u8, u8, Vec<u8>, u16, i16)> {
    if head.len() < 19 || &head[..8] != b"OpusHead" {
        return None;
    }
    // Version 0.x only (the low nibble may grow compatibly).
    if head[8] >> 4 != 0 {
        return None;
    }
    let channels = head[9];
    let pre_skip = u16::from_le_bytes([head[10], head[11]]);
    let gain = i16::from_le_bytes([head[16], head[17]]);
    let family = head[18];
    if !(1..=8).contains(&channels) {
        return None;
    }
    match family {
        0 => {
            if channels > 2 {
                return None;
            }
            let coupled = u8::from(channels == 2);
            let mapping = (0..channels).collect();
            Some((channels, 1, coupled, mapping, pre_skip, gain))
        }
        1 => {
            let table = head.get(19..21 + usize::from(channels))?;
            let (streams, coupled) = (table[0], table[1]);
            let mapping = table[2..].to_vec();
            let decoded = u16::from(streams) + u16::from(coupled);
            let ok = streams >= 1
                && coupled <= streams
                && decoded <= 255
                && mapping.iter().all(|&m| m == 255 || u16::from(m) < decoded);
            ok.then_some((channels, streams, coupled, mapping, pre_skip, gain))
        }
        _ => None,
    }
}

fn make_codec(params: &CodecParameters) -> Result<(Codec, PcmFormat, AudioCodec), DecodeError> {
    let Some(audio) = params.audio() else {
        return Err(DecodeError::Unsupported("not an audio track".into()));
    };
    if audio.codec == CODEC_ID_OPUS {
        #[cfg(feature = "native")]
        {
            use rustomium_media_native::opus::{OPUS_RATE, OpusDecoder, OpusLayout};
            let head = audio.extra_data.as_deref().unwrap_or_default();
            let (channels, streams, coupled, mapping, _, gain) = opus_layout(head)
                .ok_or_else(|| DecodeError::Unsupported("invalid Opus header".into()))?;
            let layout = OpusLayout {
                channels,
                streams,
                coupled,
                mapping,
            };
            let decoder =
                OpusDecoder::new(&layout).map_err(|e| DecodeError::Unsupported(e.to_string()))?;
            let gain = 10f32.powf(f32::from(gain) / (20.0 * 256.0));
            return Ok((
                Codec::Opus {
                    decoder,
                    layout,
                    gain: if gain.is_finite() { gain } else { 1.0 },
                },
                PcmFormat {
                    sample_rate: OPUS_RATE,
                    channels: u32::from(channels),
                },
                AudioCodec::Opus,
            ));
        }
        #[cfg(not(feature = "native"))]
        return Err(DecodeError::Unsupported("Opus is not in this build".into()));
    }
    let codec = codec_kind(audio.codec)
        .ok_or_else(|| DecodeError::Unsupported("audio codec not supported".into()))?;
    let decoder = symphonia::default::get_codecs()
        .make_audio_decoder(audio, &AudioDecoderOptions::default())
        .map_err(|e| DecodeError::Unsupported(e.to_string()))?;
    let channels = audio
        .channels
        .as_ref()
        .map(|c| c.count())
        .unwrap_or_default();
    let format = PcmFormat {
        sample_rate: audio.sample_rate.unwrap_or_default(),
        channels: u32::try_from(channels).unwrap_or(0),
    };
    Ok((Codec::Symphonia(decoder), format, codec))
}

fn codec_kind(id: symphonia::core::codecs::audio::AudioCodecId) -> Option<AudioCodec> {
    use symphonia::core::codecs::audio::well_known as w;
    if id == w::CODEC_ID_MP3 || id == w::CODEC_ID_MP2 || id == w::CODEC_ID_MP1 {
        Some(AudioCodec::Mp3)
    } else if id == w::CODEC_ID_FLAC {
        Some(AudioCodec::Flac)
    } else if id == w::CODEC_ID_VORBIS {
        Some(AudioCodec::Vorbis)
    } else if (w::CODEC_ID_PCM_S32LE..=w::CODEC_ID_PCM_MULAW).contains(&id) {
        Some(AudioCodec::Pcm)
    } else {
        None
    }
}

/// An audio codec fed packets one at a time (no container): symphonia's
/// decoders, or libopus for Opus.
pub struct PacketDecoder {
    codec: Codec,
    format: PcmFormat,
    kind: AudioCodec,
}

impl fmt::Debug for PacketDecoder {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PacketDecoder")
            .field("format", &self.format)
            .field("kind", &self.kind)
            .finish_non_exhaustive()
    }
}

impl PacketDecoder {
    /// A decoder for an audio track described by symphonia's parameters
    /// (Opus: the `OpusHead` as extra data).
    pub fn new(params: &CodecParameters) -> Result<PacketDecoder, DecodeError> {
        let (codec, format, kind) = make_codec(params)?;
        format
            .validate()
            .map_err(|e| DecodeError::Unsupported(format!("audio format: {e}")))?;
        Ok(PacketDecoder {
            codec,
            format,
            kind,
        })
    }

    /// A decoder for a WebM/MP4 audio track ([`crate::demux`]): Opus
    /// (CodecPrivate is an `OpusHead`) or Vorbis (CodecPrivate holds the
    /// three Xiph-laced headers).
    pub fn for_track(track: &crate::demux::TrackInfo) -> Result<PacketDecoder, DecodeError> {
        use symphonia::core::audio::Channels;
        use symphonia::core::codecs::audio::AudioCodecParameters;
        use symphonia::core::codecs::audio::well_known::CODEC_ID_VORBIS;
        let mut params = AudioCodecParameters::new();
        match &track.codec {
            crate::demux::TrackCodec::Opus => {
                params.for_codec(CODEC_ID_OPUS);
                params.with_extra_data(track.codec_private.clone().into_boxed_slice());
            }
            crate::demux::TrackCodec::Vorbis => {
                let extra = vorbis_extra_data(&track.codec_private)
                    .ok_or_else(|| DecodeError::Unsupported("invalid Vorbis headers".into()))?;
                params.for_codec(CODEC_ID_VORBIS);
                params.with_extra_data(extra.into_boxed_slice());
            }
            crate::demux::TrackCodec::Mp3 => {
                params.for_codec(symphonia::core::codecs::audio::well_known::CODEC_ID_MP3);
            }
            crate::demux::TrackCodec::Aac => return PacketDecoder::aac(track),
            other => {
                return Err(DecodeError::Unsupported(format!(
                    "audio codec {other:?} is not supported"
                )));
            }
        }
        if track.sample_rate > 0 {
            params.with_sample_rate(track.sample_rate);
        }
        if let Ok(channels) = u16::try_from(track.channels)
            && channels > 0
        {
            params.with_channels(Channels::Discrete(channels));
        }
        PacketDecoder::new(&CodecParameters::Audio(params))
    }

    /// An AAC decoder (the OS's) for an MP4/WebM track whose
    /// `codec_private` is the AudioSpecificConfig.
    fn aac(track: &crate::demux::TrackInfo) -> Result<PacketDecoder, DecodeError> {
        if !decodes(AudioCodec::Aac) {
            return Err(DecodeError::Unsupported(
                "AAC needs an OS decoder, and this system has none".into(),
            ));
        }
        #[cfg(feature = "native")]
        {
            let config = crate::demux::aac::AudioSpecificConfig::parse(&track.codec_private)
                .map_err(|e| DecodeError::Unsupported(format!("AAC: {e}")))?;
            let channels = config.channels().unwrap_or(track.channels);
            let decoder = rustomium_media_native::os::OsAudioDecoder::new_aac(
                &track.codec_private,
                config.output_rate,
                channels,
            )
            .map_err(DecodeError::Unsupported)?;
            let format = PcmFormat {
                sample_rate: decoder.rate(),
                channels: decoder.channels(),
            };
            format
                .validate()
                .map_err(|e| DecodeError::Unsupported(format!("audio format: {e}")))?;
            Ok(PacketDecoder {
                codec: Codec::Os(decoder),
                format,
                kind: AudioCodec::Aac,
            })
        }
        #[cfg(not(feature = "native"))]
        {
            let _ = track;
            Err(DecodeError::Unsupported("AAC is not in this build".into()))
        }
    }

    /// Rate and channels of the output.
    pub fn format(&self) -> PcmFormat {
        self.format
    }

    /// The codec.
    pub fn kind(&self) -> AudioCodec {
        self.kind
    }

    /// Decodes one packet into `out` (replacing its contents) as
    /// interleaved samples. For Opus, `packet.trim_start`/`trim_end` frames
    /// are cut and the header's output gain applied. `Err`: a bad packet
    /// (or a format change midway, which is not supported); decoding can
    /// go on with the next one.
    pub fn decode(&mut self, packet: &Packet, out: &mut Vec<f32>) -> Result<(), DecodeError> {
        let channels = self.format.channels as usize;
        let bad = |what: &str| DecodeError::Corrupt(what.to_owned());
        out.clear();
        match &mut self.codec {
            Codec::Symphonia(d) => {
                let buf = d.decode(packet).map_err(|e| bad(&e.to_string()))?;
                if buf.spec().rate() != self.format.sample_rate
                    || buf.spec().channels().count() != channels
                {
                    return Err(bad("the audio format changed"));
                }
                buf.copy_to_vec_interleaved(out);
            }
            #[cfg(feature = "native")]
            Codec::Opus { decoder, gain, .. } => {
                decoder
                    .decode(&packet.data, out)
                    .map_err(|e| bad(&e.to_string()))?;
                let frames = out.len() / channels.max(1);
                let skip = (packet.trim_start.get() as usize).min(frames);
                let keep_end = frames
                    .saturating_sub(packet.trim_end.get() as usize)
                    .max(skip);
                out.truncate(keep_end * channels);
                out.drain(..skip * channels);
                if *gain != 1.0 {
                    for s in out.iter_mut() {
                        *s *= *gain;
                    }
                }
            }
            #[cfg(feature = "native")]
            Codec::Os(decoder) => {
                decoder.decode(&packet.data, 0, out).map_err(|e| bad(&e))?;
                out.truncate(out.len() / channels.max(1) * channels.max(1));
            }
        }
        Ok(())
    }

    /// Forgets the decoder state (after a seek).
    pub fn reset(&mut self) {
        match &mut self.codec {
            Codec::Symphonia(d) => d.reset(),
            #[cfg(feature = "native")]
            Codec::Os(d) => d.flush(),
            #[cfg(feature = "native")]
            Codec::Opus {
                decoder, layout, ..
            } => {
                // A fresh decoder state (the layout cannot have changed).
                if let Ok(fresh) = rustomium_media_native::opus::OpusDecoder::new(layout) {
                    *decoder = fresh;
                }
            }
        }
    }
}

/// Symphonia's Vorbis extra data (identification header followed by the
/// setup header) from a Matroska `A_VORBIS` CodecPrivate: a count byte
/// (packets − 1, always 2), the Xiph-laced sizes of the first two packets,
/// then the identification, comment and setup headers. `None` if
/// malformed.
pub fn vorbis_extra_data(private: &[u8]) -> Option<Vec<u8>> {
    let (&count, mut rest) = private.split_first()?;
    if count != 2 {
        return None;
    }
    let mut sizes = [0usize; 2];
    for size in &mut sizes {
        loop {
            let (&b, r) = rest.split_first()?;
            rest = r;
            *size = size.checked_add(usize::from(b))?;
            if b != 255 {
                break;
            }
        }
    }
    let (ident, rest) = rest.split_at_checked(sizes[0])?;
    let (_comment, setup) = rest.split_at_checked(sizes[1])?;
    if ident.first() != Some(&1) || setup.first() != Some(&5) {
        return None;
    }
    Some([ident, setup].concat())
}

impl AudioDecoder {
    /// Probes `source` and sets up its first audio track. `hint` is the
    /// MIME type or file extension, if known.
    pub fn open(source: Box<dyn MediaSource>, hint: Option<&str>) -> Result<Self, DecodeError> {
        let mss = MediaSourceStream::new(source, MediaSourceStreamOptions::default());
        let mut h = Hint::new();
        if let Some(hint) = hint {
            if hint.contains('/') {
                h.mime_type(hint);
            } else {
                h.with_extension(hint);
            }
        }
        let reader = symphonia::default::get_probe()
            .probe(
                &h,
                mss,
                FormatOptions::default(),
                MetadataOptions::default(),
            )
            .map_err(|e| match e {
                SymphoniaError::IoError(e) => io_error(&e, true),
                other => DecodeError::Unsupported(other.to_string()),
            })?;
        let has_video = reader.tracks().iter().any(|t| {
            !matches!(
                t.codec_params,
                Some(CodecParameters::Audio(_)) | Some(CodecParameters::Subtitle(_))
            )
        });
        let track = reader
            .default_track(TrackType::Audio)
            .or_else(|| reader.first_track(TrackType::Audio))
            .ok_or_else(|| DecodeError::Unsupported("no audio track".into()))?;
        let params = track
            .codec_params
            .clone()
            .ok_or_else(|| DecodeError::Unsupported("no codec parameters".into()))?;
        let codec = PacketDecoder::new(&params)?;
        let (format, kind) = (codec.format(), codec.kind());
        let time_base = track.time_base;
        let duration = time_base.and_then(|tb| {
            let frames = track
                .duration
                .map(|d| d.get())
                .or(track.num_frames)
                .filter(|&f| f > 0)?;
            let t = tb.calc_time(Timestamp::new(i64::try_from(frames).ok()?))?;
            Some(t.as_secs_f64()).filter(|s| s.is_finite() && *s > 0.0)
        });
        let id = track.id;
        Ok(AudioDecoder {
            reader,
            track: id,
            codec,
            time_base,
            info: StreamInfo {
                format,
                duration,
                has_video,
                codec: kind,
            },
            skip_until: None,
            scratch: Vec::new(),
        })
    }

    /// What was found when opening.
    pub fn info(&self) -> &StreamInfo {
        &self.info
    }

    fn time_of(&self, ts: Timestamp) -> f64 {
        match self.time_base {
            Some(tb) => tb.calc_time_saturating(ts).as_secs_f64(),
            None => 0.0,
        }
    }

    /// Decodes the next chunk; `Ok(None)` at the end of the stream.
    pub fn next_chunk(&mut self) -> Result<Option<Decoded>, DecodeError> {
        let mut bad = 0;
        loop {
            let packet = match self.reader.next_packet() {
                Ok(Some(p)) => p,
                Ok(None) => return Ok(None),
                Err(SymphoniaError::IoError(e))
                    if e.kind() == std::io::ErrorKind::UnexpectedEof =>
                {
                    return Ok(None);
                }
                Err(SymphoniaError::IoError(e)) => return Err(io_error(&e, false)),
                Err(SymphoniaError::DecodeError(_)) => {
                    bad += 1;
                    if bad > MAX_BAD_PACKETS {
                        return Err(DecodeError::Corrupt("too many bad packets".into()));
                    }
                    continue;
                }
                Err(SymphoniaError::ResetRequired) => {
                    return Err(DecodeError::Unsupported(
                        "the stream changes format midway".into(),
                    ));
                }
                Err(e) => return Err(DecodeError::Corrupt(e.to_string())),
            };
            if packet.track_id != self.track {
                continue;
            }
            match self.decode_packet(&packet) {
                Ok(Some(d)) => return Ok(Some(d)),
                Ok(None) => {}
                Err(()) => {
                    bad += 1;
                    if bad > MAX_BAD_PACKETS {
                        return Err(DecodeError::Corrupt("too many bad packets".into()));
                    }
                }
            }
        }
    }

    /// Decodes one packet; `Ok(None)`: nothing to output (trimmed or
    /// before the seek target), `Err`: a bad packet.
    fn decode_packet(&mut self, packet: &Packet) -> Result<Option<Decoded>, ()> {
        let channels = self.info.format.channels as usize;
        let start_ts = packet
            .pts
            .saturating_add(symphonia::core::units::Duration::new(
                packet.trim_start.get(),
            ));
        // Samples before time 0 are codec delay (WebM's CodecDelay shifts
        // the first Opus packets below 0): dropped below.
        let raw_start = self.time_of(start_ts);
        let mut start = raw_start.max(0.0);
        let mut samples = std::mem::take(&mut self.scratch);
        if self.codec.decode(packet, &mut samples).is_err() {
            self.scratch = samples;
            return Err(());
        }
        if raw_start < 0.0 {
            let rate = f64::from(self.info.format.sample_rate);
            let frames = samples.len() / channels.max(1);
            let drop = ((-raw_start * rate).round() as usize).min(frames);
            samples.drain(..drop * channels);
        }
        if let Some(until) = self.skip_until {
            let rate = f64::from(self.info.format.sample_rate);
            let frames = samples.len() / channels.max(1);
            let end = start + frames as f64 / rate;
            if end <= until {
                self.scratch = samples;
                return Ok(None);
            }
            let drop = (((until - start) * rate).floor().max(0.0) as usize).min(frames);
            samples.drain(..drop * channels);
            start += drop as f64 / rate;
            self.skip_until = None;
        }
        if samples.is_empty() {
            self.scratch = samples;
            return Ok(None);
        }
        Ok(Some(Decoded { start, samples }))
    }

    /// Seeks to `seconds`; the next chunk starts at (about) that time.
    /// Returns the position actually reached.
    pub fn seek(&mut self, seconds: f64) -> Result<f64, DecodeError> {
        let target = seconds.max(0.0);
        let time = Time::try_from_secs_f64(target).unwrap_or_default();
        let seeked = self
            .reader
            .seek(
                SeekMode::Accurate,
                SeekTo::Time {
                    time,
                    track_id: Some(self.track),
                },
            )
            .map_err(|e| match e {
                SymphoniaError::IoError(e) => io_error(&e, false),
                other => DecodeError::Corrupt(other.to_string()),
            })?;
        self.codec.reset();
        let reached = self.time_of(seeked.actual_ts).max(0.0);
        let required = self.time_of(seeked.required_ts).max(0.0);
        self.skip_until = (required > reached).then_some(required);
        Ok(required.max(reached).min(target.max(reached)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A WAV file of `seconds` of a 16-bit tone.
    pub(crate) fn wav(rate: u32, channels: u16, seconds: f64) -> Vec<u8> {
        let frames = (f64::from(rate) * seconds) as u32;
        let data_len = frames * u32::from(channels) * 2;
        let mut v = Vec::new();
        v.extend_from_slice(b"RIFF");
        v.extend_from_slice(&(36 + data_len).to_le_bytes());
        v.extend_from_slice(b"WAVEfmt ");
        v.extend_from_slice(&16u32.to_le_bytes());
        v.extend_from_slice(&1u16.to_le_bytes());
        v.extend_from_slice(&channels.to_le_bytes());
        v.extend_from_slice(&rate.to_le_bytes());
        v.extend_from_slice(&(rate * u32::from(channels) * 2).to_le_bytes());
        v.extend_from_slice(&(channels * 2).to_le_bytes());
        v.extend_from_slice(&16u16.to_le_bytes());
        v.extend_from_slice(b"data");
        v.extend_from_slice(&data_len.to_le_bytes());
        for i in 0..frames {
            let s = ((f64::from(i) * 440.0 * 2.0 * std::f64::consts::PI / f64::from(rate)).sin()
                * 8000.0) as i16;
            for _ in 0..channels {
                v.extend_from_slice(&s.to_le_bytes());
            }
        }
        v
    }

    fn open(bytes: Vec<u8>) -> Result<AudioDecoder, DecodeError> {
        AudioDecoder::open(Box::new(std::io::Cursor::new(bytes)), None)
    }

    #[test]
    fn wav_files_decode_with_their_duration() {
        let mut d = open(wav(22_050, 2, 1.0)).unwrap();
        let info = d.info().clone();
        assert_eq!(info.format.sample_rate, 22_050);
        assert_eq!(info.format.channels, 2);
        assert_eq!(info.codec, AudioCodec::Pcm);
        assert!(!info.has_video);
        assert!((info.duration.unwrap() - 1.0).abs() < 1e-3, "{info:?}");
        let mut frames = 0;
        let mut first = None;
        while let Some(chunk) = d.next_chunk().unwrap() {
            first.get_or_insert(chunk.start);
            frames += chunk.samples.len() / 2;
            assert!(chunk.samples.iter().all(|s| s.abs() <= 0.3));
        }
        assert_eq!(first, Some(0.0));
        assert_eq!(frames, 22_050);
    }

    #[test]
    fn seeking_lands_on_the_target() {
        let mut d = open(wav(8_000, 1, 2.0)).unwrap();
        let at = d.seek(1.25).unwrap();
        assert!((at - 1.25).abs() < 0.01, "{at}");
        let chunk = d.next_chunk().unwrap().unwrap();
        assert!((chunk.start - 1.25).abs() < 0.01, "{}", chunk.start);
        let mut frames = chunk.samples.len();
        while let Some(c) = d.next_chunk().unwrap() {
            frames += c.samples.len();
        }
        assert!((5_900..=6_100).contains(&frames), "{frames}");
    }

    #[test]
    fn garbage_is_unsupported() {
        assert!(matches!(
            open(b"<html>not audio</html>".repeat(100)),
            Err(DecodeError::Unsupported(_))
        ));
        assert!(matches!(open(Vec::new()), Err(DecodeError::Unsupported(_))));
        let mut truncated = wav(8_000, 1, 1.0);
        truncated.truncate(30);
        assert!(open(truncated).is_err());
    }

    #[test]
    fn opus_headers_are_parsed_strictly() {
        let mut head = b"OpusHead".to_vec();
        head.extend_from_slice(&[1, 2, 0x38, 0x01, 0x80, 0xBB, 0, 0, 0, 0, 0]);
        let (ch, streams, coupled, mapping, pre_skip, gain) = opus_layout(&head).unwrap();
        assert_eq!((ch, streams, coupled, pre_skip, gain), (2, 1, 1, 312, 0));
        assert_eq!(mapping, vec![0, 1]);
        let mut bad = head.clone();
        bad[9] = 3;
        assert!(opus_layout(&bad).is_none());
        let mut surround = head.clone();
        surround[9] = 6;
        surround[18] = 1;
        surround.extend_from_slice(&[4, 2, 0, 4, 1, 2, 3, 5]);
        assert_eq!(opus_layout(&surround).unwrap().1, 4);
        surround[23] = 9;
        assert!(opus_layout(&surround).is_none());
        assert!(opus_layout(&surround[..20]).is_none());
        assert!(opus_layout(b"OpusHea").is_none());
        let mut v2 = head;
        v2[8] = 0x10;
        assert!(opus_layout(&v2).is_none());
    }

    #[test]
    fn opus_is_reported_honestly() {
        assert_eq!(decodes(AudioCodec::Opus), cfg!(feature = "native"));
        assert!(decodes(AudioCodec::Mp3));
    }
}
