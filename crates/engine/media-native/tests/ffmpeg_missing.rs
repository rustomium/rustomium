//! A Linux system without FFmpeg (simulated with `RUSTOMIUM_NO_FFMPEG`):
//! the OS decoders report it honestly instead of failing later. One test
//! only, since the variable must be set before the first load.

#![cfg(all(target_os = "linux", target_pointer_width = "64"))]

use rustomium_media_native::os::{OsAudioDecoder, OsVideoDecoder};
use rustomium_media_native::{OsCodec, ProbeStage, preload_os_decoders, probe_os_decoder};

#[test]
fn without_ffmpeg_the_os_codecs_are_unsupported() {
    // SAFETY: the only test of this binary, before anything reads the
    // environment on another thread.
    unsafe { std::env::set_var("RUSTOMIUM_NO_FFMPEG", "1") };
    for c in [OsCodec::H264, OsCodec::Hevc, OsCodec::Aac] {
        let e = probe_os_decoder(c).expect_err("FFmpeg is turned off");
        assert_eq!(e.stage, ProbeStage::LoadLibrary);
    }
    assert_eq!(
        probe_os_decoder(OsCodec::Vp9).unwrap_err().stage,
        ProbeStage::Unsupported
    );
    assert!(matches!(preload_os_decoders(), Some(Err(_))));
    assert!(OsVideoDecoder::new(OsCodec::H264, 0, 0).is_err());
    assert!(OsVideoDecoder::new_low_latency(OsCodec::H264).is_err());
    assert!(OsAudioDecoder::new_aac(&[0x12, 0x10], 44_100, 2).is_err());
}
