//! The MSE WebM byte-stream parser (`rustomium_media::mse`): appended
//! bytes split at arbitrary points (the first byte picks the chunk size),
//! then a parser reset. Must never panic; frames must belong to a track of
//! the last initialization segment and stay within the packet cap.
#![no_main]

use libfuzzer_sys::fuzz_target;
use rustomium_media::demux::{Container, MAX_PACKET_BYTES};
use rustomium_media::mse::stream::{StreamEvent, parser_for};

fuzz_target!(|data: &[u8]| {
    let Some((&selector, rest)) = data.split_first() else {
        return;
    };
    let mut p = parser_for(Container::WebM);
    let mut out = Vec::new();
    let mut tracks: Vec<u64> = Vec::new();
    for chunk in rest.chunks(usize::from(selector).max(1)) {
        if p.push(chunk, &mut out).is_err() {
            p.reset(&mut out);
        }
        for e in out.drain(..) {
            match e {
                StreamEvent::Init(init) => tracks = init.tracks.iter().map(|t| t.id).collect(),
                StreamEvent::Frame(f) => {
                    assert!(tracks.contains(&f.track));
                    assert!(f.data.len() <= MAX_PACKET_BYTES);
                    assert!(f.duration > 0);
                }
            }
        }
    }
    p.reset(&mut out);
});
