//! The audio demuxing and decoding path of the media process
//! (docs/design-media.md §10): symphonia's probe and readers through our
//! wrapper (`rustomium_media::decode`), the Opus glue (`opus_layout`, the
//! OpusHead/CodecPrivate parser) and, with the `native` feature, libopus.
//! Opening, decoding a bounded number of chunks and seeking must never
//! panic, and decoded chunks must match the stream's format.
#![no_main]

use libfuzzer_sys::fuzz_target;
use rustomium_media::decode::{AudioDecoder, opus_layout};

fuzz_target!(|data: &[u8]| {
    let Some((&selector, rest)) = data.split_first() else {
        return;
    };
    if selector % 4 == 0 {
        if let Some((channels, streams, coupled, mapping, _, _)) = opus_layout(rest) {
            assert!((1..=8).contains(&channels));
            assert!(streams >= 1 && coupled <= streams);
            assert_eq!(mapping.len(), usize::from(channels));
        }
        return;
    }
    let hint = match selector % 8 {
        1 => Some("mp3"),
        2 => Some("audio/ogg"),
        3 => Some("flac"),
        5 => Some("wav"),
        6 => Some("webm"),
        _ => None,
    };
    let Ok(mut d) = AudioDecoder::open(Box::new(std::io::Cursor::new(rest.to_vec())), hint) else {
        return;
    };
    let channels = d.info().format.channels.max(1) as usize;
    for i in 0..64 {
        match d.next_chunk() {
            Ok(Some(chunk)) => {
                assert_eq!(chunk.samples.len() % channels, 0);
                assert!(chunk.start.is_finite() && chunk.start >= 0.0);
            }
            Ok(None) | Err(_) => break,
        }
        if i == 8 && selector & 0x10 != 0 {
            let _ = d.seek(f64::from(selector >> 5));
        }
    }
});
