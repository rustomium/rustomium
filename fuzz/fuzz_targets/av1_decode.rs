//! The bundled AV1 decoder (rav1d) through its safe wrapper
//! (`rustomium_media_native::av1`, docs/design-media.md §10): any sequence
//! of temporal units, flushes and the final drain must give pictures or
//! errors, never crash, and every picture must be self-consistent.
//!
//! Input: one selector byte (bits 0-1: thread count), then temporal units,
//! each a little-endian `u16` length and that many bytes; a zero length
//! flushes the decoder (as after a seek). Seed with temporal units of real
//! streams (e.g. the IVF test vectors in
//! `crates/engine/media-native/tests/vectors`, rewrapped this way).
#![no_main]

use libfuzzer_sys::fuzz_target;
use rustomium_media_native::av1::Av1Decoder;
use rustomium_media_native::video::Picture;

/// Bounds the work per input.
const MAX_UNITS: usize = 32;

fn check(p: &Picture) {
    assert!(p.width > 0 && p.height > 0 && p.width <= 8192 && p.height <= 8192);
    assert!(matches!(p.bit_depth, 8 | 10 | 12));
    for i in 0..3 {
        let _ = p.plane(i);
    }
}

fuzz_target!(|data: &[u8]| {
    let Some((&selector, mut rest)) = data.split_first() else {
        return;
    };
    let threads = 2 + u32::from(selector & 3);
    let mut decoder = Av1Decoder::new(threads).expect("decoder");
    let mut units = 0;
    while rest.len() >= 2 && units < MAX_UNITS {
        let n = usize::from(u16::from_le_bytes([rest[0], rest[1]])).min(rest.len() - 2);
        let (unit, tail) = rest[2..].split_at(n);
        rest = tail;
        units += 1;
        if unit.is_empty() {
            decoder.flush();
            continue;
        }
        if let Ok(pictures) = decoder.decode(unit, units as i64) {
            pictures.iter().for_each(check);
        }
    }
    if let Ok(pictures) = decoder.drain() {
        pictures.iter().for_each(check);
    }
});
