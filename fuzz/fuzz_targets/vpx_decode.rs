//! The bundled libvpx VP8/VP9 decoders through their safe wrapper
//! (`rustomium_media_native::vpx`, docs/design-media.md §10): any sequence
//! of frames must decode to pictures or errors, never crash, and every
//! picture must be self-consistent.
//!
//! Input: one selector byte (bit 0: VP8 or VP9; bits 1-2: thread count),
//! then frames, each a little-endian `u16` length and that many bytes.
//! Seed with frames of real streams (e.g. the IVF test vectors in
//! `crates/engine/media-native/tests/vectors`, rewrapped this way).
#![no_main]

use libfuzzer_sys::fuzz_target;
use rustomium_media_native::video::Picture;
use rustomium_media_native::vpx::{VpxCodec, VpxDecoder};

/// Bounds the work per input.
const MAX_FRAMES: usize = 32;

fn frames(mut data: &[u8]) -> impl Iterator<Item = &[u8]> {
    std::iter::from_fn(move || {
        if data.len() < 2 {
            return None;
        }
        let n = usize::from(u16::from_le_bytes([data[0], data[1]])).min(data.len() - 2);
        let (frame, rest) = data[2..].split_at(n);
        data = rest;
        Some(frame)
    })
    .take(MAX_FRAMES)
}

fn check(p: &Picture) {
    assert!(p.width > 0 && p.height > 0 && p.width <= 8192 && p.height <= 8192);
    assert!(matches!(p.bit_depth, 8 | 10 | 12));
    for i in 0..3 {
        let (w, _) = p.plane_size(i);
        assert_eq!(p.planes[i].1, w as usize * p.bytes_per_sample());
        let _ = p.plane(i);
    }
}

fuzz_target!(|data: &[u8]| {
    let Some((&selector, rest)) = data.split_first() else {
        return;
    };
    let codec = if selector & 1 == 0 {
        VpxCodec::Vp8
    } else {
        VpxCodec::Vp9
    };
    let threads = 1 + u32::from((selector >> 1) & 3);
    let mut decoder = VpxDecoder::new(codec, threads).expect("decoder");
    for (pts, frame) in frames(rest).enumerate() {
        if let Ok(pictures) = decoder.decode(frame, pts as i64) {
            for p in &pictures {
                assert_eq!(p.pts, pts as i64);
                check(p);
            }
        }
    }
});
