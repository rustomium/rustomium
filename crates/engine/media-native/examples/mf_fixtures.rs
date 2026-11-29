//! Makes the H.264/AAC test fixtures (`crates/engine/media/tests/fixtures/
//! h264-aac.mp4` and friends) with the Media Foundation encoders that ship
//! with Windows: a synthetic picture and a sine tone, so no third-party
//! content or license is involved.
//!
//! ```text
//! cargo run -p rustomium-media-native --example mf_fixtures -- <out dir>
//! ```
//!
//! The picture is 176x100 (not a multiple of 16, so the stream has a
//! cropping rectangle), 30 fps, 2 s, a key frame every 30 frames, High
//! profile with B-frames (out-of-order presentation, `ctts`). Its luma is
//! a horizontal ramp, and a white 16x16 square moves right by 2 pixels per
//! frame along rows 40..56 (`square_x`), so a test can tell frames apart.
//! The sound is a 440 Hz sine, amplitude 0.25, 44.1 kHz stereo.
//!
//! Written to `<out dir>`:
//!
//! - `h264-aac.mp4`: both tracks, AAC-LC 96 kbit/s.
//! - `he-aac.m4a`: the tone only, HE-AAC v1 48 kbit/s (when the encoder
//!   offers HE-AAC).
//! - `hevc-aac.mp4`: like `h264-aac.mp4` with HEVC Main video, no
//!   B-frames (when an HEVC encoder is installed: the Store's HEVC Video
//!   Extensions; not checked in, a local check only).
//!
//! This is a developer tool, not part of the browser: it links Media
//! Foundation statically, which the browser's executables must not do.

#[cfg(not(windows))]
fn main() {
    eprintln!("mf_fixtures needs Windows (Media Foundation encoders)");
    std::process::exit(1);
}

#[cfg(windows)]
fn main() {
    let out = std::env::args().nth(1).unwrap_or_else(|| ".".into());
    let out = std::path::PathBuf::from(out);
    std::fs::create_dir_all(&out).expect("output directory");
    // SAFETY: COM and Media Foundation start once for this tool's main
    // thread and stay up until it exits.
    unsafe {
        windows::Win32::System::Com::CoInitializeEx(
            None,
            windows::Win32::System::Com::COINIT_MULTITHREADED,
        )
        .ok()
        .expect("COM");
        windows::Win32::Media::MediaFoundation::MFStartup(
            windows::Win32::Media::MediaFoundation::MF_VERSION,
            windows::Win32::Media::MediaFoundation::MFSTARTUP_FULL,
        )
        .expect("MFStartup");
    }
    use write::Video;
    write::file(&out.join("h264-aac.mp4"), Video::H264, 0x29, 12_000).expect("h264-aac.mp4");
    println!("wrote h264-aac.mp4");
    match write::file(&out.join("he-aac.m4a"), Video::None, 0x2C, 6_000) {
        Ok(()) => println!("wrote he-aac.m4a"),
        Err(e) => println!("no HE-AAC encoder ({e}); he-aac.m4a not written"),
    }
    match write::file(&out.join("hevc-aac.mp4"), Video::Hevc, 0x29, 12_000) {
        Ok(()) => println!("wrote hevc-aac.mp4"),
        Err(e) => println!("no HEVC encoder ({e}); hevc-aac.mp4 not written"),
    }
}

/// Where the moving square starts in frame `n`.
#[cfg(windows)]
fn square_x(n: u32) -> u32 {
    (n * 2) % (WIDTH - 16)
}

/// Picture size.
#[cfg(windows)]
const WIDTH: u32 = 176;
/// Picture size.
#[cfg(windows)]
const HEIGHT: u32 = 100;

#[cfg(windows)]
mod write {
    use std::path::Path;

    use windows::Win32::Media::MediaFoundation::*;
    use windows::core::{HSTRING, Result};

    use super::{HEIGHT, WIDTH, square_x};

    const FPS: u32 = 30;
    const FRAMES: u32 = 60;
    const RATE: u32 = 44_100;
    const CHANNELS: u32 = 2;
    /// 100 ns units per second.
    const HNS: i64 = 10_000_000;

    fn nv12(n: u32) -> Vec<u8> {
        let (w, h) = (WIDTH as usize, HEIGHT as usize);
        let mut data = vec![0u8; w * h * 3 / 2];
        let sx = square_x(n) as usize;
        for y in 0..h {
            for x in 0..w {
                let ramp = 32 + (x * 160 / w) as u8;
                let inside = (40..56).contains(&y) && (sx..sx + 16).contains(&x);
                data[y * w + x] = if inside { 235 } else { ramp };
            }
        }
        // Neutral chroma, a little blue on the left.
        for y in 0..h / 2 {
            for x in 0..w / 2 {
                let i = w * h + y * w + 2 * x;
                data[i] = if x < w / 8 { 160 } else { 128 };
                data[i + 1] = 128;
            }
        }
        data
    }

    fn tone(first: u64, frames: usize) -> Vec<u8> {
        let mut out = Vec::with_capacity(frames * 4);
        for i in 0..frames as u64 {
            let t = (first + i) as f64 / f64::from(RATE);
            let s = (0.25 * (2.0 * std::f64::consts::PI * 440.0 * t).sin() * 32767.0) as i16;
            for _ in 0..CHANNELS {
                out.extend_from_slice(&s.to_le_bytes());
            }
        }
        out
    }

    fn sample(bytes: &[u8], time: i64, duration: i64) -> Result<IMFSample> {
        // SAFETY: Media Foundation is started; the buffer is locked only
        // while `bytes` is copied into its `bytes.len()` bytes of capacity.
        unsafe {
            let buffer = MFCreateMemoryBuffer(bytes.len() as u32)?;
            let mut ptr = std::ptr::null_mut();
            buffer.Lock(&mut ptr, None, None)?;
            std::ptr::copy_nonoverlapping(bytes.as_ptr(), ptr, bytes.len());
            buffer.Unlock()?;
            buffer.SetCurrentLength(bytes.len() as u32)?;
            let s = MFCreateSample()?;
            s.AddBuffer(&buffer)?;
            s.SetSampleTime(time)?;
            s.SetSampleDuration(duration)?;
            Ok(s)
        }
    }

    /// The video track of a file.
    #[derive(Clone, Copy, PartialEq, Eq)]
    pub(super) enum Video {
        None,
        H264,
        Hevc,
    }

    /// Writes one file: `video` and AAC audio at `aac_level` (0x29
    /// AAC-LC, 0x2C HE-AAC) and `aac_bytes_per_second`.
    pub(super) fn file(
        path: &Path,
        video: Video,
        aac_level: u32,
        aac_bytes_per_second: u32,
    ) -> Result<()> {
        let _ = std::fs::remove_file(path);
        // SAFETY: plain Media Foundation calls with live objects and valid
        // pointers; the sink writer owns the file until `Finalize`.
        unsafe {
            let mut attrs = None;
            MFCreateAttributes(&mut attrs, 2)?;
            let attrs = attrs.expect("attributes");
            attrs.SetGUID(&MF_TRANSCODE_CONTAINERTYPE, &MFTranscodeContainerType_MPEG4)?;
            let writer = MFCreateSinkWriterFromURL(&HSTRING::from(path.as_os_str()), None, &attrs)?;

            let mut vstream = None;
            if video != Video::None {
                let out = MFCreateMediaType()?;
                out.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
                out.SetGUID(
                    &MF_MT_SUBTYPE,
                    if video == Video::Hevc {
                        &MFVideoFormat_HEVC
                    } else {
                        &MFVideoFormat_H264
                    },
                )?;
                out.SetUINT32(&MF_MT_AVG_BITRATE, 120_000)?;
                out.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
                out.SetUINT64(
                    &MF_MT_FRAME_SIZE,
                    (u64::from(WIDTH) << 32) | u64::from(HEIGHT),
                )?;
                out.SetUINT64(&MF_MT_FRAME_RATE, (u64::from(FPS) << 32) | 1)?;
                out.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, (1 << 32) | 1)?;
                if video == Video::H264 {
                    out.SetUINT32(&MF_MT_MPEG2_PROFILE, eAVEncH264VProfile_High.0 as u32)?;
                }
                let s = writer.AddStream(&out)?;
                let input = MFCreateMediaType()?;
                input.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
                input.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_NV12)?;
                input.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
                input.SetUINT64(
                    &MF_MT_FRAME_SIZE,
                    (u64::from(WIDTH) << 32) | u64::from(HEIGHT),
                )?;
                input.SetUINT64(&MF_MT_FRAME_RATE, (u64::from(FPS) << 32) | 1)?;
                input.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, (1 << 32) | 1)?;
                let mut params = None;
                MFCreateAttributes(&mut params, 2)?;
                let params = params.expect("attributes");
                params.SetUINT32(&CODECAPI_AVEncMPVGOPSize, 30)?;
                if video == Video::H264 {
                    params.SetUINT32(&CODECAPI_AVEncMPVDefaultBPictureCount, 2)?;
                }
                writer.SetInputMediaType(s, &input, &params)?;
                vstream = Some(s);
            }

            let out = MFCreateMediaType()?;
            out.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio)?;
            out.SetGUID(&MF_MT_SUBTYPE, &MFAudioFormat_AAC)?;
            out.SetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE, 16)?;
            out.SetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND, RATE)?;
            out.SetUINT32(&MF_MT_AUDIO_NUM_CHANNELS, CHANNELS)?;
            out.SetUINT32(&MF_MT_AUDIO_AVG_BYTES_PER_SECOND, aac_bytes_per_second)?;
            out.SetUINT32(&MF_MT_AAC_AUDIO_PROFILE_LEVEL_INDICATION, aac_level)?;
            let astream = writer.AddStream(&out)?;
            let input = MFCreateMediaType()?;
            input.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio)?;
            input.SetGUID(&MF_MT_SUBTYPE, &MFAudioFormat_PCM)?;
            input.SetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE, 16)?;
            input.SetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND, RATE)?;
            input.SetUINT32(&MF_MT_AUDIO_NUM_CHANNELS, CHANNELS)?;
            input.SetUINT32(&MF_MT_AUDIO_BLOCK_ALIGNMENT, 2 * CHANNELS)?;
            input.SetUINT32(&MF_MT_AUDIO_AVG_BYTES_PER_SECOND, 2 * CHANNELS * RATE)?;
            writer.SetInputMediaType(astream, &input, None)?;

            writer.BeginWriting()?;
            let frame = HNS / i64::from(FPS);
            // Audio in 1/30 s chunks, interleaved with the video frames.
            let chunk = (RATE / FPS) as usize;
            for n in 0..FRAMES {
                let t = i64::from(n) * frame;
                if let Some(s) = vstream {
                    writer.WriteSample(s, &sample(&nv12(n), t, frame)?)?;
                }
                let pcm = tone(u64::from(n) * chunk as u64, chunk);
                writer.WriteSample(astream, &sample(&pcm, t, frame)?)?;
            }
            writer.Finalize()?;
        }
        Ok(())
    }
}
