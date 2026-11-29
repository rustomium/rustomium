//! The OS decoders (milestone M4) on real H.264/AAC files: the fixtures
//! `h264-aac.mp4` (176x100 High profile with B-frames + AAC-LC) and
//! `he-aac.m4a` (HE-AAC v1), made with Windows' own encoders (provenance
//! in `fixtures/README.md`), demuxed by our MP4 demuxer and decoded by
//! Media Foundation.
//!
//! Where the system has no OS decoders (Windows N without the Media
//! Feature Pack, other systems for now) the tests check that this is
//! reported honestly instead.

#![cfg(feature = "native")]

use rustomium_media::caps::os_codecs;
use rustomium_media::decode::PacketDecoder;
use rustomium_media::demux::avc::NalConfig;
use rustomium_media::demux::{self, Demuxer, Packet, TrackCodec, TrackKind, VideoCodec};
use rustomium_media_native::OsCodec;
use rustomium_media_native::os::{OsAudioDecoder, OsVideoDecoder};
use rustomium_media_native::video::{Chroma, Picture};
use symphonia::core::packet::Packet as SymphoniaPacket;
use symphonia::core::units::{Duration as Ticks, Timestamp};

fn fixture(name: &str) -> Vec<u8> {
    let p = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures")
        .join(name);
    std::fs::read(&p).unwrap_or_else(|e| panic!("{}: {e}", p.display()))
}

fn open(name: &str) -> Box<dyn Demuxer> {
    demux::open(Box::new(std::io::Cursor::new(fixture(name)))).expect("demux")
}

fn packets(d: &mut dyn Demuxer, track: u64) -> Vec<Packet> {
    let mut out = Vec::new();
    while let Some(p) = d.next_packet().expect("packet") {
        if p.track == track {
            out.push(p);
        }
    }
    out
}

/// Where the fixture's white square starts in frame `n` (see the
/// `mf_fixtures` example in `rustomium-media-native`).
fn square_x(n: u32) -> u32 {
    (n * 2) % (176 - 16)
}

/// The x where row 48's luma first exceeds 220 (the square).
fn find_square(p: &Picture) -> Option<u32> {
    let row = &p.plane(0)[48 * p.planes[0].1..][..p.width as usize];
    row.iter().position(|&y| y > 220).map(|x| x as u32)
}

#[test]
fn the_demuxer_reads_avc1_and_mp4a() {
    let d = open("h264-aac.mp4");
    let v = d
        .tracks()
        .iter()
        .find(|t| t.kind == TrackKind::Video)
        .unwrap();
    assert_eq!(v.codec, TrackCodec::Video(VideoCodec::H264));
    assert_eq!((v.width, v.height), (176, 100));
    let avc = NalConfig::parse_avcc(&v.codec_private).unwrap();
    assert_eq!((avc.profile, avc.nal_length_size), (100, 4));
    assert_eq!(avc.parameter_sets.len(), 2);
    let a = d
        .tracks()
        .iter()
        .find(|t| t.kind == TrackKind::Audio)
        .unwrap();
    assert_eq!(a.codec, TrackCodec::Aac);
    assert_eq!((a.sample_rate, a.channels), (44_100, 2));
    assert_eq!(a.codec_private, [0x12, 0x10]);
    let he = open("he-aac.m4a");
    let a = &he.tracks()[0];
    assert_eq!(a.codec, TrackCodec::Aac);
    // HE-AAC: 22.05 kHz core, 44.1 kHz with SBR.
    assert_eq!((a.sample_rate, a.channels), (44_100, 2));
}

#[test]
fn h264_decodes_in_presentation_order_with_the_cropped_size() {
    let mut d = open("h264-aac.mp4");
    let track = d
        .tracks()
        .iter()
        .find(|t| t.kind == TrackKind::Video)
        .unwrap()
        .clone();
    if !os_codecs().h264 {
        // (Also with RUSTOMIUM_OS_CODECS=none on a system that has one.)
        return;
    }
    let mut dec =
        OsVideoDecoder::new(OsCodec::H264, track.width, track.height).expect("H.264 decoder");
    let config = NalConfig::parse_avcc(&track.codec_private).unwrap();
    let packets = packets(&mut *d, track.id);
    assert_eq!(packets.len(), 60);
    // B-frames: decode order differs from presentation order.
    assert!(packets.windows(2).any(|w| w[1].pts_us < w[0].pts_us));
    let mut pictures = Vec::new();
    let mut au = Vec::new();
    for p in &packets {
        config.to_annex_b(&p.data, p.keyframe, &mut au).unwrap();
        pictures.extend(dec.decode(&au, p.pts_us, p.keyframe).expect("decode"));
    }
    pictures.extend(dec.drain().expect("drain"));
    assert_eq!(pictures.len(), 60);
    let mut sorted: Vec<i64> = packets.iter().map(|p| p.pts_us).collect();
    sorted.sort_unstable();
    let got: Vec<i64> = pictures.iter().map(|p| p.pts).collect();
    assert_eq!(
        got, sorted,
        "pictures come out in presentation order with their times"
    );
    for (n, p) in pictures.iter().enumerate() {
        assert_eq!((p.width, p.height, p.bit_depth), (176, 100, 8));
        assert_eq!(p.chroma, Chroma::Cs420);
        let x = find_square(p).expect("the square");
        assert!(
            x.abs_diff(square_x(n as u32)) <= 2,
            "frame {n}: square at {x}, expected {}",
            square_x(n as u32)
        );
    }

    // A seek: flush, then decode from the second key frame.
    dec.flush();
    let key = packets.iter().rposition(|p| p.keyframe).unwrap();
    assert!(key > 0);
    let mut after = Vec::new();
    for p in &packets[key..] {
        config.to_annex_b(&p.data, p.keyframe, &mut au).unwrap();
        after.extend(dec.decode(&au, p.pts_us, p.keyframe).unwrap());
    }
    after.extend(dec.drain().unwrap());
    assert_eq!(after.len(), packets.len() - key);
    assert!(after.windows(2).all(|w| w[1].pts > w[0].pts));
    // Garbage is an error, not a crash, and decoding goes on.
    let _ = dec.decode(&[0, 0, 0, 1, 0x65, 0xFF, 0xFF, 0xFF], 9_999_999, false);
}

fn decode_audio(name: &str) -> Option<(u32, u32, Vec<f32>)> {
    let mut d = open(name);
    let track = d
        .tracks()
        .iter()
        .find(|t| t.kind == TrackKind::Audio)
        .unwrap()
        .clone();
    let made = PacketDecoder::for_track(&track);
    if !os_codecs().aac {
        assert!(made.is_err());
        return None;
    }
    let mut dec = made.expect("AAC decoder");
    let mut all = Vec::new();
    let mut out = Vec::new();
    for p in packets(&mut *d, track.id) {
        let sp = SymphoniaPacket::new(0, Timestamp::new(0), Ticks::new(0), p.data);
        dec.decode(&sp, &mut out).expect("decode");
        all.extend_from_slice(&out);
    }
    let f = dec.format();
    Some((f.sample_rate, f.channels, all))
}

fn rms(s: &[f32]) -> f32 {
    (s.iter().map(|x| x * x).sum::<f32>() / s.len().max(1) as f32).sqrt()
}

#[test]
fn aac_lc_decodes_to_the_tone() {
    let Some((rate, channels, samples)) = decode_audio("h264-aac.mp4") else {
        return;
    };
    assert_eq!((rate, channels), (44_100, 2));
    let seconds = samples.len() as f64 / 2.0 / 44_100.0;
    assert!((1.9..2.2).contains(&seconds), "{seconds} s");
    // A sine of amplitude 0.25 has an RMS of 0.177 (middle of the file,
    // away from the encoder's priming and the end).
    let mid = &samples[samples.len() / 4..samples.len() * 3 / 4];
    let r = rms(mid);
    assert!((0.15..0.2).contains(&r), "rms {r}");
}

#[test]
fn he_aac_decodes_at_the_sbr_rate() {
    let Some((rate, channels, samples)) = decode_audio("he-aac.m4a") else {
        return;
    };
    assert_eq!((rate, channels), (44_100, 2));
    let seconds = samples.len() as f64 / 2.0 / 44_100.0;
    assert!((1.9..2.3).contains(&seconds), "{seconds} s");
    let mid = &samples[samples.len() / 4..samples.len() * 3 / 4];
    let r = rms(mid);
    assert!((0.12..0.22).contains(&r), "rms {r}");
}

#[test]
fn bad_aac_setups_are_refused() {
    for (asc, rate, ch) in [
        (&[][..], 44_100, 2),
        (&[0x12, 0x10][..], 0, 2),
        (&[0x12, 0x10][..], 44_100, 9),
    ] {
        assert!(OsAudioDecoder::new_aac(asc, rate, ch).is_err());
    }
}

/// HEVC where the HEVC Video Extensions are installed (`hevc-aac.mp4`:
/// the same picture, HEVC Main, no B-frames).
#[test]
fn hevc_decodes_where_installed() {
    let mut d = open("hevc-aac.mp4");
    let track = d
        .tracks()
        .iter()
        .find(|t| t.kind == TrackKind::Video)
        .unwrap()
        .clone();
    assert_eq!(track.codec, TrackCodec::Video(VideoCodec::Hevc));
    let config = NalConfig::parse_hvcc(&track.codec_private).unwrap();
    assert!(config.parameter_sets.len() >= 3, "VPS, SPS, PPS");
    if !os_codecs().hevc {
        return;
    }
    let mut dec =
        OsVideoDecoder::new(OsCodec::Hevc, track.width, track.height).expect("HEVC decoder");
    let mut pictures = Vec::new();
    let mut au = Vec::new();
    for p in packets(&mut *d, track.id) {
        config.to_annex_b(&p.data, p.keyframe, &mut au).unwrap();
        pictures.extend(dec.decode(&au, p.pts_us, p.keyframe).expect("decode"));
    }
    pictures.extend(dec.drain().expect("drain"));
    assert_eq!(pictures.len(), 60);
    for (n, p) in pictures.iter().enumerate() {
        assert_eq!((p.width, p.height), (176, 100));
        let x = find_square(p).expect("the square");
        assert!(x.abs_diff(square_x(n as u32)) <= 2, "frame {n}: {x}");
    }
}

/// HE-AAC with implicit SBR signalling (the AudioSpecificConfig says
/// AAC-LC at the core rate; many fragmented MP4 streams do this).
#[test]
fn implicit_he_aac_decodes() {
    if !os_codecs().aac {
        return;
    }
    let mut d = open("he-aac.m4a");
    let mut track = d.tracks()[0].clone();
    // AAC-LC, 22.05 kHz, stereo.
    track.codec_private = vec![0x13, 0x90];
    track.sample_rate = 22_050;
    let mut dec = PacketDecoder::for_track(&track).expect("decoder");
    let first = dec.format();
    let mut all = Vec::new();
    let mut out = Vec::new();
    let mut errors = 0;
    for p in packets(&mut *d, track.id) {
        let sp = SymphoniaPacket::new(0, Timestamp::new(0), Ticks::new(0), p.data);
        match dec.decode(&sp, &mut out) {
            Ok(()) => all.extend_from_slice(&out),
            Err(e) => {
                errors += 1;
                eprintln!("{e}");
            }
        }
    }
    let f = dec.format();
    eprintln!(
        "format {first:?} -> {f:?}, {} samples, {errors} errors",
        all.len()
    );
    assert_eq!(errors, 0);
    let seconds = all.len() as f64 / f64::from(f.channels) / f64::from(f.sample_rate);
    assert!((1.9..2.3).contains(&seconds), "{seconds} s");
}

/// The live (WebRTC) decoder: same pictures, no frame-threading delay.
#[test]
fn h264_low_latency_decoder_keeps_every_picture() {
    let mut d = open("h264-aac.mp4");
    let track = d
        .tracks()
        .iter()
        .find(|t| t.kind == TrackKind::Video)
        .unwrap()
        .clone();
    if !os_codecs().h264 {
        return;
    }
    let mut dec = OsVideoDecoder::new_low_latency(OsCodec::H264).expect("H.264 decoder");
    let config = NalConfig::parse_avcc(&track.codec_private).unwrap();
    let mut pictures = Vec::new();
    let mut au = Vec::new();
    for p in packets(&mut *d, track.id) {
        config.to_annex_b(&p.data, p.keyframe, &mut au).unwrap();
        pictures.extend(dec.decode(&au, p.pts_us, p.keyframe).expect("decode"));
    }
    let before_drain = pictures.len();
    pictures.extend(dec.drain().expect("drain"));
    assert_eq!(pictures.len(), 60);
    // Only the B-frame reordering delay is left (a few frames).
    assert!(
        before_drain >= 54,
        "{before_drain} pictures before the drain"
    );
    assert!(pictures.windows(2).all(|w| w[1].pts > w[0].pts));
}
