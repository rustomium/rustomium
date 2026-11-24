//! The bundled decoders on the checked-in fixtures (`tests/fixtures`): one
//! second of a 440 Hz tone at amplitude 0.25 in each format.

use rustomium_media::decode::{AudioCodec, AudioDecoder, PacketDecoder, vorbis_extra_data};
use rustomium_media::demux::{TrackCodec, TrackInfo};

fn fixture(name: &str) -> Vec<u8> {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures")
        .join(name);
    std::fs::read(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()))
}

/// Decodes everything; returns (rate, frames, peak, zero crossings).
fn decode(name: &str, codec: AudioCodec) -> (u32, usize, f32, usize) {
    let mut d = AudioDecoder::open(Box::new(std::io::Cursor::new(fixture(name))), None)
        .unwrap_or_else(|e| panic!("{name}: {e}"));
    let info = d.info().clone();
    assert_eq!(info.codec, codec, "{name}");
    assert_eq!(info.format.channels, 1, "{name}");
    if let Some(duration) = info.duration {
        assert!((duration - 1.0).abs() < 0.06, "{name}: duration {duration}");
    }
    let (mut frames, mut peak, mut crossings, mut last) = (0, 0f32, 0, 0f32);
    let mut prev_end = None;
    while let Some(chunk) = d.next_chunk().unwrap() {
        if let Some(end) = prev_end {
            assert!(
                (chunk.start - end as f64).abs() < 0.03,
                "{name}: gap at {}",
                chunk.start
            );
        }
        for &s in &chunk.samples {
            peak = peak.max(s.abs());
            if (s >= 0.0) != (last >= 0.0) {
                crossings += 1;
            }
            last = s;
        }
        frames += chunk.samples.len();
        prev_end =
            Some(chunk.start as f32 + chunk.samples.len() as f32 / info.format.sample_rate as f32);
    }
    (info.format.sample_rate, frames, peak, crossings)
}

fn check(name: &str, codec: AudioCodec) {
    let (rate, frames, peak, crossings) = decode(name, codec);
    let seconds = frames as f64 / f64::from(rate);
    assert!((seconds - 1.0).abs() < 0.06, "{name}: {seconds} s");
    assert!((0.2..0.32).contains(&peak), "{name}: peak {peak}");
    // 440 Hz: about 880 sign changes per second.
    assert!(
        (840..=920).contains(&crossings),
        "{name}: {crossings} crossings"
    );
}

#[test]
fn mp3_decodes() {
    check("tone.mp3", AudioCodec::Mp3);
}

#[test]
fn flac_decodes() {
    check("tone.flac", AudioCodec::Flac);
}

#[test]
fn ogg_vorbis_decodes() {
    check("tone.ogg", AudioCodec::Vorbis);
}

#[cfg(feature = "native")]
#[test]
fn ogg_opus_decodes() {
    check("tone.opus", AudioCodec::Opus);
}

#[cfg(feature = "native")]
#[test]
fn webm_opus_decodes() {
    check("tone.webm", AudioCodec::Opus);
}

#[test]
fn every_fixture_seeks() {
    let mut names = vec!["tone.mp3", "tone.flac", "tone.ogg"];
    if cfg!(feature = "native") {
        names.push("tone.opus");
        names.push("tone.webm");
    }
    for name in names {
        let mut d =
            AudioDecoder::open(Box::new(std::io::Cursor::new(fixture(name))), None).unwrap();
        let at = d.seek(0.5).unwrap();
        assert!((at - 0.5).abs() < 0.05, "{name}: seeked to {at}");
        let chunk = d.next_chunk().unwrap().unwrap();
        assert!(
            (chunk.start - 0.5).abs() < 0.05,
            "{name}: first chunk at {}",
            chunk.start
        );
    }
}

/// The packets of an Ogg file (RFC 3533: pages of lacing segments; a
/// segment shorter than 255 bytes ends a packet).
fn ogg_packets(bytes: &[u8]) -> Vec<Vec<u8>> {
    let mut packets = Vec::new();
    let mut packet = Vec::new();
    let mut i = 0;
    while i + 27 <= bytes.len() {
        assert_eq!(&bytes[i..i + 4], b"OggS");
        let segments = usize::from(bytes[i + 26]);
        let table = &bytes[i + 27..i + 27 + segments];
        let mut at = i + 27 + segments;
        for &len in table {
            packet.extend_from_slice(&bytes[at..at + usize::from(len)]);
            at += usize::from(len);
            if len < 255 {
                packets.push(std::mem::take(&mut packet));
            }
        }
        i = at;
    }
    packets
}

/// WebM Vorbis goes through `PacketDecoder`: the three headers become a
/// Matroska CodecPrivate (Xiph lacing), the rest are audio packets.
#[test]
fn vorbis_packets_decode_from_a_matroska_codec_private() {
    let packets = ogg_packets(&fixture("tone.ogg"));
    let (headers, audio) = packets.split_at(3);
    let mut private = vec![2u8];
    for h in &headers[..2] {
        let mut len = h.len();
        while len >= 255 {
            private.push(255);
            len -= 255;
        }
        private.push(len as u8);
    }
    for h in headers {
        private.extend_from_slice(h);
    }
    let extra = vorbis_extra_data(&private).expect("valid CodecPrivate");
    assert_eq!(extra.len(), headers[0].len() + headers[2].len());
    assert!(vorbis_extra_data(&private[..10]).is_none());
    assert!(vorbis_extra_data(&[1, 0]).is_none());
    let track = TrackInfo::audio(1, TrackCodec::Vorbis, 22_050, 1, private);
    let mut d = PacketDecoder::for_track(&track).expect("Vorbis decoder");
    assert_eq!(d.kind(), AudioCodec::Vorbis);
    assert_eq!(d.format().sample_rate, 22_050);
    let (mut frames, mut peak) = (0, 0f32);
    let mut out = Vec::new();
    for p in audio {
        let packet = symphonia::core::packet::Packet::new(
            0,
            symphonia::core::units::Timestamp::new(0),
            symphonia::core::units::Duration::new(0),
            p.clone(),
        );
        d.decode(&packet, &mut out).expect("a good packet");
        frames += out.len();
        peak = out.iter().fold(peak, |m, s| m.max(s.abs()));
    }
    let seconds = frames as f64 / 22_050.0;
    assert!((seconds - 1.0).abs() < 0.06, "{seconds} s");
    assert!((0.2..0.32).contains(&peak), "peak {peak}");
}
