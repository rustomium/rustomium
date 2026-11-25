//! The MSE ISO BMFF (fragmented MP4) byte-stream parser
//! (`rustomium_media::mse`): appended bytes split at arbitrary points (the
//! first byte picks the chunk size), then a parser reset. Must never panic;
//! samples must stay within the packet cap.
#![no_main]

use libfuzzer_sys::fuzz_target;
use rustomium_media::demux::{Container, MAX_PACKET_BYTES};
use rustomium_media::mse::stream::{StreamEvent, parser_for};

fuzz_target!(|data: &[u8]| {
    let Some((&selector, rest)) = data.split_first() else {
        return;
    };
    let mut p = parser_for(Container::Mp4);
    let mut out = Vec::new();
    for chunk in rest.chunks(usize::from(selector).max(1) * 7) {
        if p.push(chunk, &mut out).is_err() {
            p.reset(&mut out);
        }
        for e in out.drain(..) {
            if let StreamEvent::Frame(f) = e {
                assert!(f.data.len() <= MAX_PACKET_BYTES);
                assert!(f.duration > 0);
            }
        }
    }
    p.reset(&mut out);
});
