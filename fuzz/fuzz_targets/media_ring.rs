//! The untrusted inputs of the media plumbing (docs/design-media.md §10):
//! shared-memory ring headers and contents written by a (possibly
//! compromised) media process, and the media protocol messages a renderer
//! or a media process sends to a more privileged process. Parsing and
//! reading must never panic, and whatever the readers return must be
//! within their documented bounds.
#![no_main]

use libfuzzer_sys::fuzz_target;
use rustomium_ipc::Validate;
use rustomium_ipc::wire::{decode, encode};
use rustomium_media::protocol::{FromMedia, MediaRequest, MediaToRenderer, RendererToMedia};
use rustomium_media::ring::pcm::{self, PcmFormat, PcmLayout};
use rustomium_media::ring::video::{self, FrameInfo, PixelFormat, VideoLayout};

fn round_trip<T: serde::Serialize + serde::de::DeserializeOwned + Validate>(data: &[u8]) {
    if let Ok(msg) = decode::<T>(data) {
        let _ = msg.validate();
        let bytes = encode(&msg).expect("decoded message re-encodes");
        let again: T = decode(&bytes).expect("re-encoded message decodes");
        assert_eq!(encode(&again).expect("encodes"), bytes);
    }
}

fuzz_target!(|data: &[u8]| {
    let Some((&selector, rest)) = data.split_first() else {
        return;
    };
    match selector % 4 {
        // Header parsers.
        0 => {
            let len = rest.len().saturating_mul(1 << (selector >> 4));
            let _ = PcmLayout::parse(rest, len);
            let _ = VideoLayout::parse(rest, len);
            if let Ok(info) = FrameInfo::parse(rest, len as u64) {
                assert!(info.validate(len as u64).is_ok());
            }
        }
        // Protocol messages.
        1 => {
            round_trip::<RendererToMedia>(rest);
            round_trip::<FromMedia>(rest);
            round_trip::<MediaRequest>(rest);
            round_trip::<MediaToRenderer>(rest);
        }
        // A PCM ring whose producer wrote arbitrary bytes (positions too).
        2 => {
            let layout = PcmLayout::new(
                PcmFormat {
                    sample_rate: 48_000,
                    channels: 1 + u32::from(selector >> 6),
                },
                64,
            )
            .expect("layout");
            let (shm, mut reader) = pcm::create(layout).expect("ring");
            let n = rest.len().min(shm.len().saturating_sub(16));
            shm.write(16, &rest[..n]).expect("in bounds");
            let mut out = [0f32; 300];
            for _ in 0..4 {
                let frames = reader.read(&mut out);
                assert!(frames <= 64);
                assert!(
                    out.iter()
                        .all(|v| v.is_finite() && (-1.0..=1.0).contains(v))
                );
            }
        }
        // A frame ring with arbitrary slot contents.
        _ => {
            let layout = VideoLayout::for_frames(2, 16, 8, PixelFormat::I420P10).expect("layout");
            let (shm, mut reader) = video::create(layout).expect("ring");
            let n = rest.len().min(shm.len().saturating_sub(video::HEADER_SIZE));
            shm.write(video::HEADER_SIZE, &rest[..n])
                .expect("in bounds");
            for slot in 0..2 {
                if let Ok(Some(frame)) = reader.read_slot(slot) {
                    for p in 0..frame.info.format.planes() {
                        assert!(frame.plane(p).is_some());
                    }
                }
            }
            if let Some(frame) = reader.newest() {
                assert_eq!(frame.data.len(), frame.info.data_len as usize);
            }
        }
    }
});
