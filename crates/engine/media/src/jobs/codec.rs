//! WebCodecs codecs as media jobs: a `VideoDecoder`, `AudioDecoder`,
//! `VideoEncoder` or `AudioEncoder` of a page runs here (never in the
//! renderer) with the decoders and encoders the players and the WebRTC
//! senders use: libvpx, rav1d and the OS decoders for video, libopus,
//! symphonia and the OS AAC decoder for audio, libvpx and the OS H.264
//! encoder for video encoding, libopus for audio encoding.
//!
//! The job takes its inputs in order on a thread of its own and answers
//! each with [`JobEvent::Done`] after its outputs, and each flush with
//! [`JobEvent::Flushed`] after the outputs still inside the codec.

use std::sync::mpsc;

use super::{CodecConfig, JobCommand, JobEvent, JobEvents};

/// Starts a codec job; returns its command channel.
pub(super) fn start(job: u64, config: CodecConfig, events: JobEvents) -> mpsc::Sender<JobCommand> {
    let (tx, rx) = mpsc::channel::<JobCommand>();
    let spawned = std::thread::Builder::new()
        .name(format!("webcodecs-{job}"))
        .spawn(move || {
            let send = |e: JobEvent| events(job, e);
            let mut codec = match imp::Codec::new(&config) {
                Ok(c) => c,
                Err(message) => {
                    send(JobEvent::error("NotSupportedError", message));
                    return;
                }
            };
            for cmd in rx {
                let r = match cmd {
                    JobCommand::Decode {
                        data,
                        key,
                        timestamp,
                        ..
                    } => codec.decode(&data, key, timestamp, &send),
                    JobCommand::EncodeVideo {
                        data,
                        width,
                        height,
                        timestamp,
                        duration,
                        key,
                    } => {
                        codec.encode_video(&data, (width, height), timestamp, duration, key, &send)
                    }
                    JobCommand::EncodeAudio { samples, timestamp } => {
                        codec.encode_audio(&samples, timestamp, &send)
                    }
                    JobCommand::Flush { id } => codec.flush(&send).map(|()| {
                        send(JobEvent::Flushed { id });
                    }),
                    // A new configuration (`configure()` again, after a
                    // flush the page asked for when it should keep the
                    // old outputs).
                    JobCommand::Codec(config) => match imp::Codec::new(&config) {
                        Ok(c) => {
                            codec = c;
                            Ok(())
                        }
                        Err(message) => {
                            send(JobEvent::error("NotSupportedError", message));
                            return;
                        }
                    },
                    JobCommand::Close => return,
                    _ => Ok(()),
                };
                if let Err(message) = r {
                    send(JobEvent::error("EncodingError", message));
                    return;
                }
            }
        });
    if spawned.is_err() {
        // No thread: the commands go nowhere (the page's codec stays
        // pending until it is closed).
    }
    tx
}

/// What this build and system can do, for `isConfigSupported()`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct CodecCaps {
    /// VP8 and VP9 (profile 0, 2) decoding.
    pub vpx: bool,
    /// AV1 (main profile) decoding.
    pub av1: bool,
    /// H.264 decoding (an OS decoder).
    pub h264: bool,
    /// HEVC decoding (an OS decoder).
    pub hevc: bool,
    /// AAC decoding (an OS decoder).
    pub aac: bool,
    /// Opus decoding.
    pub opus: bool,
    /// VP8 and VP9 (profile 0) encoding.
    pub vpx_encode: bool,
    /// H.264 encoding (an OS encoder).
    pub h264_encode: bool,
    /// Opus encoding.
    pub opus_encode: bool,
}

/// What this build and system can do.
pub fn caps() -> CodecCaps {
    let native = cfg!(feature = "native");
    let os = if native {
        crate::caps::os_codecs()
    } else {
        crate::caps::OsCodecs::NONE
    };
    CodecCaps {
        vpx: native,
        av1: native,
        h264: os.h264,
        hevc: os.hevc,
        aac: os.aac,
        opus: native,
        vpx_encode: native,
        h264_encode: native && cfg!(windows) && os.h264,
        opus_encode: native,
    }
}

#[cfg(feature = "native")]
mod imp {
    use rustomium_media_native::opus_enc::{FRAME_SAMPLES, OpusEncoder, OpusEncoderConfig};
    use rustomium_media_native::os::OsH264Encoder;
    use rustomium_media_native::video::{Chroma, Picture};
    use rustomium_media_native::vpx::VpxCodec;
    use rustomium_media_native::vpx_enc::{I420, VpxEncoder};

    use super::super::{CodecConfig, CodecKind, JobEvent};
    use crate::av::video::Decoder as VideoDecoder;
    use crate::decode::PacketDecoder;
    use crate::demux::{Packet, TrackCodec, TrackInfo, VideoCodec};

    type Send<'a> = &'a dyn Fn(JobEvent);

    pub(super) enum Codec {
        VideoDecoder(Box<VideoDecoder>, VideoCodec),
        /// With the samples (per channel) still to drop: an Opus
        /// stream's pre-skip.
        AudioDecoder(PacketDecoder, usize),
        Vpx(VpxEncoder, Encoding),
        H264(OsH264Encoder, Encoding),
        Opus(OpusEncoder, Box<AudioEncoding>),
    }

    pub(super) struct Encoding {
        frame_us: i64,
        /// H.264: Annex B output (else length-prefixed with an `avcC`
        /// description).
        annexb: bool,
    }

    pub(super) struct AudioEncoding {
        channels: usize,
        /// Samples per channel per packet (at 48 kHz).
        frame: usize,
        /// The `OpusHead` the first packet carries (then `None`).
        head: Option<Vec<u8>>,
        /// The encoder's delay (samples per channel): a flush encodes
        /// that much silence more, so decoders get all the input.
        pre_skip: usize,
        /// DTX: the 1–2 byte packets of silence are not output.
        dtx: bool,
        /// Samples not encoded yet (interleaved).
        pending: Vec<f32>,
        /// The time of the first pending sample (µs).
        next_us: Option<i64>,
        /// To 48 kHz, for other input rates.
        resampler: Option<crate::audio::resample::Resampler>,
    }

    fn video_codec(name: &str) -> Option<VideoCodec> {
        Some(match name {
            "vp8" => VideoCodec::Vp8,
            "vp9" => VideoCodec::Vp9,
            "av1" => VideoCodec::Av1,
            "h264" => VideoCodec::H264,
            "hevc" => VideoCodec::Hevc,
            _ => return None,
        })
    }

    /// An `OpusHead` (RFC 7845 §5.1: mapping family 0): the input rate,
    /// the samples a decoder drops first.
    fn opus_head(rate: u32, channels: u32, pre_skip: u16) -> Vec<u8> {
        let mut h = b"OpusHead".to_vec();
        h.push(1);
        h.push(channels.clamp(1, 2) as u8);
        h.extend_from_slice(&pre_skip.to_le_bytes());
        h.extend_from_slice(&rate.to_le_bytes());
        h.extend_from_slice(&0i16.to_le_bytes());
        h.push(0);
        h
    }

    impl Codec {
        pub(super) fn new(c: &CodecConfig) -> Result<Codec, String> {
            match c.kind {
                CodecKind::VideoDecoder => {
                    let codec = video_codec(&c.codec)
                        .ok_or_else(|| format!("unknown video codec {}", c.codec))?;
                    let mut track = TrackInfo::video(1, codec, c.width, c.height);
                    track.codec_private = c.description.clone();
                    let d = VideoDecoder::new(codec, &track).map_err(|e| e.to_string())?;
                    Ok(Codec::VideoDecoder(Box::new(d), codec))
                }
                CodecKind::AudioDecoder => {
                    let (codec, private) = match c.codec.as_str() {
                        "opus" => (
                            TrackCodec::Opus,
                            if c.description.is_empty() {
                                opus_head(c.rate, c.channels, 0)
                            } else {
                                c.description.clone()
                            },
                        ),
                        "vorbis" => (TrackCodec::Vorbis, c.description.clone()),
                        "mp3" => (TrackCodec::Mp3, Vec::new()),
                        "aac" => (TrackCodec::Aac, c.description.clone()),
                        other => return Err(format!("unknown audio codec {other}")),
                    };
                    // OpusHead: the pre-skip (RFC 7845 §5.1), at 48 kHz.
                    let skip = match (&codec, private.get(10..12)) {
                        (TrackCodec::Opus, Some(b)) if private.starts_with(b"OpusHead") => {
                            usize::from(u16::from_le_bytes([b[0], b[1]]))
                        }
                        _ => 0,
                    };
                    let track = TrackInfo::audio(1, codec, c.rate, c.channels, private);
                    PacketDecoder::for_track(&track)
                        .map(|d| Codec::AudioDecoder(d, skip))
                        .map_err(|e| e.to_string())
                }
                CodecKind::VideoEncoder => {
                    let frame_us = (1e6 / c.framerate.clamp(1.0, 240.0)) as i64;
                    let bitrate = if c.bitrate == 0 {
                        // About 0.1 bit per pixel at 30 fps.
                        (u64::from(c.width) * u64::from(c.height) * 3).clamp(100_000, 20_000_000)
                            as u32
                    } else {
                        c.bitrate
                    };
                    match c.codec.as_str() {
                        "vp8" | "vp9" => {
                            let cores =
                                std::thread::available_parallelism().map_or(2, |n| n.get() as u32);
                            let codec = if c.codec == "vp9" {
                                VpxCodec::Vp9
                            } else {
                                VpxCodec::Vp8
                            };
                            VpxEncoder::new(codec, c.width, c.height, bitrate, cores.min(4))
                                .map(|e| {
                                    Codec::Vpx(
                                        e,
                                        Encoding {
                                            frame_us,
                                            annexb: false,
                                        },
                                    )
                                })
                                .map_err(|e| e.to_string())
                        }
                        "h264" => OsH264Encoder::new(
                            c.width,
                            c.height,
                            bitrate,
                            c.framerate.clamp(1.0, 240.0) as u32,
                        )
                        .map(|e| {
                            Codec::H264(
                                e,
                                Encoding {
                                    frame_us,
                                    annexb: c.annexb,
                                },
                            )
                        })
                        .map_err(|e| e.to_string()),
                        other => Err(format!("no encoder for {other}")),
                    }
                }
                CodecKind::AudioEncoder => {
                    if c.codec != "opus" {
                        return Err(format!("no encoder for {}", c.codec));
                    }
                    if !(3_000..=768_000).contains(&c.rate) || !(1..=2).contains(&c.channels) {
                        return Err("Opus encoding takes mono or stereo".into());
                    }
                    let bitrate = if c.bitrate == 0 { 64_000 } else { c.bitrate };
                    // Packets of the asked duration (a multiple of 2.5 ms;
                    // else 20 ms).
                    let frame = Some(c.frame_us as usize * 48 / 1000)
                        .filter(|n| *n > 0 && n % 120 == 0 && *n <= 5760)
                        .unwrap_or(FRAME_SAMPLES);
                    OpusEncoder::new(OpusEncoderConfig {
                        channels: c.channels as u8,
                        bitrate,
                        fec: c.fec,
                        dtx: c.dtx,
                        music: true,
                    })
                    .map(|mut e| {
                        e.set_vbr(!c.constant);
                        let pre_skip = u16::try_from(e.lookahead()).unwrap_or(u16::MAX);
                        let head = opus_head(c.rate, c.channels, pre_skip);
                        Codec::Opus(
                            e,
                            Box::new(AudioEncoding {
                                channels: c.channels as usize,
                                frame,
                                head: Some(head),
                                pre_skip: usize::from(pre_skip),
                                dtx: c.dtx,
                                pending: Vec::new(),
                                next_us: None,
                                resampler: (c.rate != 48_000).then(|| {
                                    crate::audio::resample::Resampler::new(
                                        c.rate, c.channels, 48_000, c.channels,
                                    )
                                }),
                            }),
                        )
                    })
                    .map_err(|e| format!("{e:?}"))
                }
            }
        }

        pub(super) fn decode(
            &mut self,
            data: &[u8],
            key: bool,
            timestamp: i64,
            send: Send<'_>,
        ) -> Result<(), String> {
            let packet = Packet {
                track: 1,
                pts_us: timestamp,
                duration_us: None,
                keyframe: key,
                data: data.to_vec(),
                discard_padding_us: 0,
                config: None,
            };
            match self {
                Codec::VideoDecoder(d, _) => {
                    let pictures = d.decode(&packet).map_err(|e| e.to_string())?;
                    for p in pictures {
                        send(picture_event(&p));
                    }
                }
                Codec::AudioDecoder(d, skip) => {
                    use symphonia::core::units::{Duration as Ticks, Timestamp};
                    let packet = symphonia::core::packet::Packet::new(
                        0,
                        Timestamp::new(0),
                        Ticks::new(0),
                        packet.data,
                    );
                    let mut out = Vec::new();
                    d.decode(&packet, &mut out).map_err(|e| e.to_string())?;
                    let f = d.format();
                    let channels = (f.channels as usize).max(1);
                    if *skip > 0 {
                        let n = (*skip).min(out.len() / channels);
                        out.drain(..n * channels);
                        *skip -= n;
                    }
                    if !out.is_empty() {
                        send(JobEvent::Audio {
                            samples: out,
                            rate: f.sample_rate,
                            channels: f.channels,
                            timestamp,
                        });
                    }
                }
                _ => return Err("not a decoder".into()),
            }
            send(JobEvent::Done);
            Ok(())
        }

        pub(super) fn encode_video(
            &mut self,
            data: &[u8],
            (w, h): (u32, u32),
            timestamp: i64,
            duration: i64,
            key: bool,
            send: Send<'_>,
        ) -> Result<(), String> {
            let (wu, hu) = (w as usize, h as usize);
            let (cw, ch) = (wu.div_ceil(2), hu.div_ceil(2));
            if data.len() < wu * hu + 2 * cw * ch {
                return Err("short picture".into());
            }
            let pic = I420 {
                width: w,
                height: h,
                y: (&data[..wu * hu], wu),
                u: (&data[wu * hu..wu * hu + cw * ch], cw),
                v: (&data[wu * hu + cw * ch..wu * hu + 2 * cw * ch], cw),
            };
            let (out, avc) = match self {
                Codec::Vpx(e, enc) => {
                    let dur = if duration > 0 { duration } else { enc.frame_us };
                    let out = e
                        .encode(
                            &pic,
                            timestamp * 9 / 100,
                            (dur * 9 / 100).clamp(1, 900_000) as u32,
                            key,
                        )
                        .map_err(|e| e.to_string())?;
                    (out, false)
                }
                Codec::H264(e, enc) => {
                    let dur = if duration > 0 { duration } else { enc.frame_us };
                    let out = e
                        .encode(&pic, timestamp, dur, key)
                        .map_err(|e| e.to_string())?;
                    (out, !enc.annexb)
                }
                _ => return Err("not a video encoder".into()),
            };
            for f in out {
                let (data, description) = if avc { to_avc(&f.data) } else { (f.data, None) };
                send(JobEvent::Chunk {
                    data,
                    key: f.keyframe,
                    timestamp,
                    duration,
                    description,
                });
            }
            send(JobEvent::Done);
            Ok(())
        }

        pub(super) fn encode_audio(
            &mut self,
            samples: &[f32],
            timestamp: i64,
            send: Send<'_>,
        ) -> Result<(), String> {
            let Codec::Opus(e, st) = self else {
                return Err("not an audio encoder".into());
            };
            if st.next_us.is_none() {
                st.next_us = Some(timestamp);
            }
            match &mut st.resampler {
                Some(r) => {
                    r.push(samples);
                    pull(r, st.channels, &mut st.pending);
                }
                None => st.pending.extend_from_slice(samples),
            }
            encode_frames(e, st, false, send)?;
            send(JobEvent::Done);
            Ok(())
        }

        pub(super) fn flush(&mut self, send: Send<'_>) -> Result<(), String> {
            match self {
                Codec::VideoDecoder(d, codec) => {
                    let pictures = d.drain().map_err(|e| e.to_string())?;
                    for p in pictures {
                        send(picture_event(&p));
                    }
                    // A flushed decoder starts again at a key frame.
                    let _ = codec;
                    d.flush();
                }
                Codec::AudioDecoder(d, _) => d.reset(),
                Codec::Opus(e, st) => {
                    if let Some(r) = &mut st.resampler {
                        r.flush();
                        pull(r, st.channels, &mut st.pending);
                        r.reset();
                    }
                    encode_frames(e, st, true, send)?;
                    st.next_us = None;
                }
                Codec::Vpx(..) | Codec::H264(..) => {}
            }
            Ok(())
        }
    }

    /// Moves the resampled frames into `out`.
    fn pull(r: &mut crate::audio::resample::Resampler, channels: usize, out: &mut Vec<f32>) {
        let n = r.ready();
        if n == 0 {
            return;
        }
        let at = out.len();
        out.resize(at + n * channels, 0.0);
        let got = r.pull(&mut out[at..]);
        out.truncate(at + got * channels);
    }

    /// Encodes the whole 20 ms frames pending (`all`: the rest too, padded
    /// with silence).
    fn encode_frames(
        e: &mut OpusEncoder,
        st: &mut AudioEncoding,
        all: bool,
        send: Send<'_>,
    ) -> Result<(), String> {
        let frame = st.frame * st.channels;
        // (Input since the last flush: `next_us` is set.)
        if all && st.next_us.is_some() {
            st.pending
                .extend(std::iter::repeat_n(0.0, st.pre_skip * st.channels));
        }
        if all && !st.pending.is_empty() && !st.pending.len().is_multiple_of(frame) {
            let pad = frame - st.pending.len() % frame;
            st.pending.extend(std::iter::repeat_n(0.0, pad));
        }
        let mut at = 0;
        while st.pending.len() - at >= frame {
            let packet = e
                .encode_packet(&st.pending[at..at + frame], st.frame)
                .map_err(|e| format!("{e:?}"))?;
            let ts = st.next_us.unwrap_or(0);
            let dur = (st.frame as i64) * 1_000_000 / 48_000;
            if !(st.dtx && packet.len() <= 2) {
                send(JobEvent::Chunk {
                    data: packet,
                    key: true,
                    timestamp: ts,
                    duration: dur,
                    description: st.head.take(),
                });
            }
            st.next_us = Some(ts + dur);
            at += frame;
        }
        st.pending.drain(..at);
        Ok(())
    }

    /// Annex B access unit → 4-byte length-prefixed NAL units, and the
    /// `avcC` record when it carries the parameter sets (a key frame).
    fn to_avc(annexb: &[u8]) -> (Vec<u8>, Option<Vec<u8>>) {
        let mut nals = Vec::new();
        let mut i = 0;
        let mut start = None;
        while i + 3 <= annexb.len() {
            let three = annexb[i] == 0 && annexb[i + 1] == 0 && annexb[i + 2] == 1;
            if three {
                if let Some(s) = start {
                    let mut end = i;
                    while end > s && annexb[end - 1] == 0 {
                        end -= 1;
                    }
                    nals.push(&annexb[s..end]);
                }
                i += 3;
                start = Some(i);
            } else {
                i += 1;
            }
        }
        if let Some(s) = start {
            nals.push(&annexb[s..]);
        }
        let (mut sps, mut pps) = (None, None);
        let mut out = Vec::with_capacity(annexb.len() + 16);
        for n in nals {
            if n.is_empty() {
                continue;
            }
            match n[0] & 0x1f {
                7 => sps = Some(n),
                8 => pps = Some(n),
                _ => {}
            }
            out.extend_from_slice(&(n.len() as u32).to_be_bytes());
            out.extend_from_slice(n);
        }
        let description = match (sps, pps) {
            (Some(sps), Some(pps)) if sps.len() >= 4 => {
                let mut d = vec![1, sps[1], sps[2], sps[3], 0xff, 0xe1];
                d.extend_from_slice(&(sps.len() as u16).to_be_bytes());
                d.extend_from_slice(sps);
                d.push(1);
                d.extend_from_slice(&(pps.len() as u16).to_be_bytes());
                d.extend_from_slice(pps);
                Some(d)
            }
            _ => None,
        };
        (out, description)
    }

    /// A decoded picture as WebCodecs takes it: tightly packed planes of
    /// `I420`, `I422`, `I444` (with `P10`/`P12` for deeper samples).
    fn picture_event(p: &Picture) -> JobEvent {
        let base = match p.chroma {
            Chroma::Cs420 | Chroma::Mono => "I420",
            Chroma::Cs422 => "I422",
            Chroma::Cs444 => "I444",
        };
        let format = match p.bit_depth {
            8 => base.to_owned(),
            d => format!("{base}P{d}"),
        };
        let bps = p.bytes_per_sample();
        let mut data = Vec::new();
        for i in 0..3 {
            let (pw, ph) = if p.chroma == Chroma::Mono && i > 0 {
                (p.width.div_ceil(2), p.height.div_ceil(2))
            } else {
                p.plane_size(i)
            };
            let row = pw as usize * bps;
            if p.chroma == Chroma::Mono && i > 0 {
                // Grey chroma.
                let mid = 1u16 << (p.bit_depth - 1);
                for _ in 0..(pw * ph) {
                    if bps == 1 {
                        data.push(mid as u8);
                    } else {
                        data.extend_from_slice(&mid.to_le_bytes());
                    }
                }
                continue;
            }
            let (offset, stride) = p.planes[i];
            for y in 0..ph as usize {
                let start = offset + y * stride;
                data.extend_from_slice(&p.data[start..start + row]);
            }
        }
        JobEvent::Picture {
            width: p.width,
            height: p.height,
            format,
            data,
            timestamp: p.pts,
            cicp: [
                p.cicp.primaries,
                p.cicp.transfer,
                p.cicp.matrix,
                u8::from(p.cicp.full_range),
            ],
        }
    }
}

#[cfg(not(feature = "native"))]
mod imp {
    use super::super::{CodecConfig, JobEvent};

    type Send<'a> = &'a dyn Fn(JobEvent);

    pub(super) struct Codec;

    impl Codec {
        pub(super) fn new(_c: &CodecConfig) -> Result<Codec, String> {
            Err("no codecs in this build".into())
        }

        pub(super) fn decode(
            &mut self,
            _: &[u8],
            _: bool,
            _: i64,
            _: Send<'_>,
        ) -> Result<(), String> {
            Err("no codecs in this build".into())
        }

        pub(super) fn encode_video(
            &mut self,
            _: &[u8],
            _: (u32, u32),
            _: i64,
            _: i64,
            _: bool,
            _: Send<'_>,
        ) -> Result<(), String> {
            Err("no codecs in this build".into())
        }

        pub(super) fn encode_audio(
            &mut self,
            _: &[f32],
            _: i64,
            _: Send<'_>,
        ) -> Result<(), String> {
            Err("no codecs in this build".into())
        }

        pub(super) fn flush(&mut self, _: Send<'_>) -> Result<(), String> {
            Ok(())
        }
    }
}
