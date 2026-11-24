//! The bundled decoders on the checked-in fixtures (`tests/fixtures`): one
//! second of a 440 Hz tone at amplitude 0.25 in each format.

use rustomium_media::decode::{AudioCodec, AudioDecoder};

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
