//! `<video>` playback (milestone M2): WebM and MP4 with VP9/AV1 video and
//! Opus audio, built at test time with the test muxers from the decoders'
//! conformance vectors (`media-native/tests/vectors`: 8×8 VP9, 16×16 AV1,
//! repeated at 30 fps, each repetition starting with its keyframe) and the
//! Opus packets of `fixtures/tone.webm` (see `fixtures/README.md`).

use super::*;
use rustomium_media::demux::testmux::{Mp4Writer, WebmWriter};
use rustomium_media::demux::{self, Packet, TrackCodec, TrackInfo, TrackKind, VideoCodec};
use rustomium_media::protocol::GrabbedFrame;
use rustomium_media::ring::video::{PixelFormat, VideoFrame};

const FRAME_US: i64 = 33_333;

/// A packet to mux: (track, pts µs, keyframe, data).
type Mux = (u64, i64, bool, Vec<u8>);

/// The frames of a decoder conformance vector (IVF).
fn ivf(name: &str) -> Vec<Vec<u8>> {
    let path = format!(
        "{}/../media-native/tests/vectors/{name}",
        env!("CARGO_MANIFEST_DIR")
    );
    let bytes = std::fs::read(&path).unwrap_or_else(|e| panic!("{path}: {e}"));
    let mut frames = Vec::new();
    let mut i = usize::from(u16::from_le_bytes([bytes[6], bytes[7]]));
    while i + 12 <= bytes.len() {
        let size = u32::from_le_bytes(bytes[i..i + 4].try_into().unwrap()) as usize;
        i += 12;
        frames.push(bytes[i..i + size].to_vec());
        i += size;
    }
    frames
}

/// The Opus track and packets of `fixtures/tone.webm` (one second).
fn opus() -> (TrackInfo, Vec<Packet>) {
    let path = format!("{}/tests/fixtures/tone.webm", env!("CARGO_MANIFEST_DIR"));
    let mut d = demux::open(Box::new(std::io::Cursor::new(std::fs::read(path).unwrap())))
        .expect("tone.webm");
    let track = d.tracks()[0].clone();
    assert_eq!(track.codec, TrackCodec::Opus);
    let mut packets = Vec::new();
    while let Some(p) = d.next_packet().unwrap() {
        packets.push(p);
    }
    (track, packets)
}

/// A clip: `seconds` of 30 fps video cycling through the vector's frames,
/// with the tone (repeated) as audio if `audio`; packets in time order.
fn clip(
    codec: VideoCodec,
    vector: &str,
    size: (u32, u32),
    audio: bool,
    seconds: f64,
) -> (Vec<TrackInfo>, Vec<Mux>) {
    let frames = ivf(vector);
    let mut tracks = vec![TrackInfo::video(1, codec, size.0, size.1)];
    let mut packets = Vec::new();
    let n = (seconds * 30.0).round() as usize;
    for i in 0..n {
        let k = i % frames.len();
        packets.push((1, i as i64 * FRAME_US, k == 0, frames[k].clone()));
    }
    if audio {
        let (mut track, tone) = opus();
        track.id = 2;
        tracks.push(track);
        let end = (seconds * 1e6) as i64;
        let mut repeat = 0;
        'outer: loop {
            for p in &tone {
                let pts = p.pts_us + repeat * 1_000_000;
                if pts >= end {
                    break 'outer;
                }
                packets.push((2, pts, true, p.data.clone()));
            }
            repeat += 1;
        }
    }
    packets.sort_by_key(|p| (p.1, p.0));
    (tracks, packets)
}

fn webm(tracks: &[TrackInfo], packets: &[Mux]) -> Vec<u8> {
    let mut w = WebmWriter::new(tracks, 1_000_000);
    for (track, pts, key, data) in packets {
        w.push(*track, *pts, *key, data);
    }
    w.finish()
}

fn mp4(tracks: &[TrackInfo], packets: &[Mux]) -> Vec<u8> {
    let mut w = Mp4Writer::new(tracks, 48_000);
    for (track, pts, key, data) in packets {
        w.push(*track, *pts, *key, data);
    }
    w.finish()
}

impl Page {
    fn load_video(&self, key: PlayerKey, load: u64, url: &str, play: bool) {
        assert!(self.client.send(RendererToMedia::Load {
            key,
            load,
            url: url.into(),
            cors: CorsMode::NoCors,
            origin: "http://127.0.0.1".into(),
            referrer: None,
            preload: Preload::Auto,
            video: true,
            play,
            mse: false,
            csp: None,
        }));
    }

    /// Polls the frame ring until `want` accepts a frame.
    fn frame_until(
        &self,
        key: PlayerKey,
        what: &str,
        mut want: impl FnMut(&VideoFrame) -> bool,
    ) -> VideoFrame {
        let deadline = Instant::now() + WAIT;
        loop {
            if let Some(f) = self.host.newest_frame(key)
                && want(&f)
            {
                return f;
            }
            assert!(Instant::now() < deadline, "timed out waiting for {what}");
            std::thread::sleep(Duration::from_millis(5));
        }
    }
}

fn metadata_video(seen: &[PlayerEvent]) -> Option<(u32, u32)> {
    seen.iter().find_map(|e| match e {
        PlayerEvent::Metadata { video, .. } => *video,
        _ => None,
    })
}

#[test]
fn a_vp9_opus_webm_plays_frames_in_time_to_the_end() {
    let (tracks, packets) = clip(
        VideoCodec::Vp9,
        "vp90-2-02-size-08x08.ivf",
        (8, 8),
        true,
        1.0,
    );
    let (base, _) = server(vec![("/clip.webm", webm(&tracks, &packets))]);
    let mut p = page(911);
    let key = p.player();
    p.load_video(key, 1, &format!("{base}/clip.webm"), true);
    let seen = p.until(1, "metadata", |e| matches!(e, PlayerEvent::Metadata { .. }));
    assert_eq!(metadata_video(&seen), Some((8, 8)));
    // Frames reach the ring in order while the clock runs.
    let mut pts = Vec::new();
    let start = Instant::now();
    while pts.len() < 8 && start.elapsed() < WAIT {
        if let Some(f) = p.host.newest_frame(key) {
            assert_eq!((f.info.width, f.info.height), (8, 8));
            assert_eq!(f.info.format, PixelFormat::I420);
            pts.push(f.info.pts_us);
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(pts.len() >= 8, "{pts:?}");
    assert!(pts.windows(2).all(|w| w[1] > w[0]), "{pts:?}");
    let mut times = Vec::new();
    let mut quality = None;
    let seen = p.until(1, "the end", |e| {
        match e {
            PlayerEvent::Time {
                seconds,
                advancing: true,
            } => times.push(*seconds),
            PlayerEvent::Quality { total, dropped } => quality = Some((*total, *dropped)),
            _ => {}
        }
        *e == PlayerEvent::Ended
    });
    assert!(times.windows(2).all(|w| w[1] >= w[0]), "{times:?}");
    assert!(times.last().is_some_and(|&t| t > 0.3), "{times:?}");
    let (total, dropped) = quality.expect("quality reported");
    assert!(
        total >= 20 && dropped <= total / 2,
        "{total} {dropped}; {seen:?}"
    );
    p.host.shutdown();
}

#[test]
fn an_av1_video_without_audio_plays_ends_and_loops() {
    let (tracks, packets) = clip(
        VideoCodec::Av1,
        "av1-1-b8-01-size-16x16.ivf",
        (16, 16),
        false,
        0.6,
    );
    let (base, _) = server(vec![("/a.webm", webm(&tracks, &packets))]);
    let mut p = page(912);
    let key = p.player();
    p.load_video(key, 1, &format!("{base}/a.webm"), true);
    let start = Instant::now();
    let seen = p.until(1, "the end", |e| *e == PlayerEvent::Ended);
    let took = start.elapsed();
    assert!(
        took > Duration::from_millis(400) && took < Duration::from_secs(5),
        "0.6 s played in {took:?}"
    );
    assert_eq!(metadata_video(&seen), Some((16, 16)));
    assert!(seen.iter().any(|e| matches!(
        e,
        PlayerEvent::Time {
            advancing: true,
            ..
        }
    )));
    let last = p.frame_until(key, "a 16×16 frame", |f| {
        (f.info.width, f.info.height) == (16, 16)
    });
    assert!(last.info.pts_us >= 15 * FRAME_US, "{}", last.info.pts_us);
    // Looping: the wall clock wraps at the last frame's end.
    p.client
        .send(RendererToMedia::SetLoop { key, looping: true });
    p.load_video(key, 2, &format!("{base}/a.webm"), true);
    p.until(2, "a loop", |e| *e == PlayerEvent::Looped);
    p.until(2, "another loop", |e| *e == PlayerEvent::Looped);
    p.client.send(RendererToMedia::SetLoop {
        key,
        looping: false,
    });
    p.until(2, "the end", |e| *e == PlayerEvent::Ended);
    p.host.shutdown();
}

#[test]
fn an_mp4_with_av1_and_opus_plays_and_reports_the_decoded_size() {
    // The container claims 8×8: the decoded 16×16 frames win (`resize`).
    let (tracks, packets) = clip(
        VideoCodec::Av1,
        "av1-1-b8-01-size-16x16.ivf",
        (8, 8),
        true,
        0.6,
    );
    let (base, _) = server(vec![("/c.mp4", mp4(&tracks, &packets))]);
    let mut p = page(913);
    let key = p.player();
    p.load_video(key, 1, &format!("{base}/c.mp4"), true);
    let seen = p.until(1, "the end", |e| *e == PlayerEvent::Ended);
    assert_eq!(metadata_video(&seen), Some((8, 8)));
    assert!(
        seen.contains(&PlayerEvent::VideoSize {
            width: 16,
            height: 16
        }),
        "{seen:?}"
    );
    p.host.shutdown();
}

#[test]
fn a_paused_seek_shows_the_frame_at_the_target_and_grabs_work() {
    let (tracks, packets) = clip(
        VideoCodec::Vp9,
        "vp90-2-02-size-08x08.ivf",
        (8, 8),
        true,
        1.0,
    );
    let (base, _) = server(vec![("/s.webm", webm(&tracks, &packets))]);
    let mut p = page(914);
    let key = p.player();
    p.load_video(key, 1, &format!("{base}/s.webm"), false);
    // Paused after loading: the first frame is shown.
    p.until(
        1,
        "current data",
        |e| matches!(e, PlayerEvent::ReadyState(s) if *s >= ReadyState::CurrentData),
    );
    let first = p.frame_until(key, "the first frame", |_| true);
    assert_eq!(first.info.pts_us, 0);
    p.client
        .send(RendererToMedia::GrabFrame { key, request: 7 });
    let seen = p.until(1, "the grab", |e| {
        matches!(e, PlayerEvent::FrameGrab { .. })
    });
    let Some(PlayerEvent::FrameGrab {
        request: 7,
        frame:
            Some(GrabbedFrame {
                width: 8,
                height: 8,
                pts_us: 0,
                rgba,
            }),
    }) = seen.last()
    else {
        panic!("{:?}", seen.last());
    };
    assert_eq!(rgba.len(), 8 * 8 * 4);
    // A seek while paused decodes to the target and shows its frame.
    p.client.send(RendererToMedia::Seek { key, seconds: 0.5 });
    let seen = p.until(1, "seeked", |e| matches!(e, PlayerEvent::Seeked { .. }));
    assert_eq!(seen.last(), Some(&PlayerEvent::Seeked { seconds: 0.5 }));
    let f = p.host.newest_frame(key).expect("the target's frame");
    assert!(
        f.info.pts_us <= 500_000 && f.info.pts_us + FRAME_US > 500_000,
        "{}",
        f.info.pts_us
    );
    p.host.shutdown();
}

#[test]
fn hidden_players_stop_producing_frames_and_resume_when_shown() {
    let (tracks, packets) = clip(
        VideoCodec::Vp9,
        "vp90-2-02-size-08x08.ivf",
        (8, 8),
        true,
        3.0,
    );
    let (base, _) = server(vec![("/h.webm", webm(&tracks, &packets))]);
    let mut p = page(915);
    let key = p.player();
    p.load_video(key, 1, &format!("{base}/h.webm"), true);
    p.frame_until(key, "a frame while playing", |f| {
        f.info.pts_us > 3 * FRAME_US
    });
    p.client.send(RendererToMedia::SetVisible {
        key,
        visible: false,
    });
    std::thread::sleep(Duration::from_millis(100));
    let _ = p.host.newest_frame(key);
    std::thread::sleep(Duration::from_millis(400));
    assert_eq!(p.host.newest_frame(key).map(|f| f.info.pts_us), None);
    // The audio and the clock went on.
    let seen = p.until(
        1,
        "time while hidden",
        |e| matches!(e, PlayerEvent::Time { seconds, advancing: true } if *seconds > 0.6),
    );
    let Some(PlayerEvent::Time { seconds: now, .. }) = seen.last() else {
        unreachable!()
    };
    let now_us = (now * 1e6) as i64;
    p.client
        .send(RendererToMedia::SetVisible { key, visible: true });
    let f = p.frame_until(key, "a frame after showing", |_| true);
    assert!(
        f.info.pts_us + 2 * FRAME_US >= now_us,
        "{} < {now_us}",
        f.info.pts_us
    );
    p.host.shutdown();
}

#[test]
fn video_codecs_we_cannot_decode_are_not_supported() {
    let mut avc = TrackInfo::video(1, VideoCodec::Vp9, 16, 16);
    avc.codec = TrackCodec::Unsupported("mp4v".into());
    assert_eq!(avc.kind, TrackKind::Video);
    let mut w = Mp4Writer::new(&[avc], 30_000);
    for i in 0..10 {
        w.push(1, i * FRAME_US, i == 0, b"not mpeg-4 visual");
    }
    let (base, _) = server(vec![("/h264.mp4", w.finish())]);
    let mut p = page(916);
    let key = p.player();
    p.load_video(key, 1, &format!("{base}/h264.mp4"), false);
    let seen = p.until(1, "an error", |e| matches!(e, PlayerEvent::Error { .. }));
    assert!(
        matches!(
            seen.last(),
            Some(PlayerEvent::Error {
                code: MediaErrorCode::SrcNotSupported,
                ..
            })
        ),
        "{seen:?}"
    );
    p.host.shutdown();
}

#[test]
fn audio_and_video_loop_together() {
    let (tracks, packets) = clip(
        VideoCodec::Vp9,
        "vp90-2-02-size-08x08.ivf",
        (8, 8),
        true,
        0.6,
    );
    let (base, _) = server(vec![("/l.webm", webm(&tracks, &packets))]);
    let mut p = page(917);
    let key = p.player();
    p.client
        .send(RendererToMedia::SetLoop { key, looping: true });
    p.load_video(key, 1, &format!("{base}/l.webm"), true);
    p.frame_until(key, "the end of the first pass", |f| {
        f.info.pts_us >= 12 * FRAME_US
    });
    p.until(1, "a loop", |e| *e == PlayerEvent::Looped);
    // The video starts over with the audio.
    p.frame_until(key, "the second pass", |f| f.info.pts_us < 8 * FRAME_US);
    p.frame_until(key, "the second pass going on", |f| {
        f.info.pts_us >= 10 * FRAME_US
    });
    p.client.send(RendererToMedia::SetLoop {
        key,
        looping: false,
    });
    p.until(1, "the end", |e| *e == PlayerEvent::Ended);
    p.host.shutdown();
}

fn fixture(name: &str) -> Vec<u8> {
    let p = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures")
        .join(name);
    std::fs::read(&p).unwrap_or_else(|e| panic!("{}: {e}", p.display()))
}

/// The OS decoders (M4): `fixtures/h264-aac.mp4` (176x100 H.264 High with
/// B-frames, AAC-LC) plays through the media process to the end, with
/// frames in order and sound in the mixer; without OS decoders (Windows N,
/// other systems) it is "not supported".
#[test]
fn an_h264_aac_mp4_plays_with_the_os_decoders() {
    let os = rustomium_media::caps::os_codecs();
    let (base, _) = server(vec![("/h264.mp4", fixture("h264-aac.mp4"))]);
    let mut p = page(918);
    let key = p.player();
    p.load_video(key, 1, &format!("{base}/h264.mp4"), true);
    if !os.h264 {
        let seen = p.until(1, "an error", |e| matches!(e, PlayerEvent::Error { .. }));
        assert!(
            matches!(
                seen.last(),
                Some(PlayerEvent::Error {
                    code: MediaErrorCode::SrcNotSupported,
                    ..
                })
            ),
            "{seen:?}"
        );
        p.host.shutdown();
        return;
    }
    let seen = p.until(1, "metadata", |e| matches!(e, PlayerEvent::Metadata { .. }));
    assert_eq!(metadata_video(&seen), Some((176, 100)));
    let mixed_before = audio_service().stats().frames_mixed;
    let mut pts = Vec::new();
    let start = Instant::now();
    while pts.len() < 10 && start.elapsed() < WAIT {
        if let Some(f) = p.host.newest_frame(key)
            && pts.last() != Some(&f.info.pts_us)
        {
            assert_eq!((f.info.width, f.info.height), (176, 100));
            assert_eq!(f.info.format, PixelFormat::I420);
            pts.push(f.info.pts_us);
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(pts.len() >= 10, "{pts:?}");
    assert!(pts.windows(2).all(|w| w[1] > w[0]), "{pts:?}");
    let mut quality = None;
    let seen = p.until(1, "the end", |e| {
        if let PlayerEvent::Quality { total, dropped } = e {
            quality = Some((*total, *dropped));
        }
        *e == PlayerEvent::Ended
    });
    let (total, dropped) = quality.expect("quality reported");
    assert!(
        total >= 40 && dropped <= total / 4,
        "{total} {dropped}; {seen:?}"
    );
    if os.aac {
        assert!(
            audio_service().stats().frames_mixed > mixed_before,
            "the AAC track reached the mixer"
        );
    }
    p.host.shutdown();
}

/// An `.m4a` (HE-AAC, no video) plays through the A/V pipeline's audio
/// path (symphonia has no AAC: decision D5).
#[test]
fn an_he_aac_m4a_plays_as_audio() {
    let os = rustomium_media::caps::os_codecs();
    let (base, _) = server(vec![("/tone.m4a", fixture("he-aac.m4a"))]);
    let mut p = page(919);
    let key = p.player();
    p.load(key, 1, &format!("{base}/tone.m4a"), Preload::Auto, true);
    if !os.aac {
        let seen = p.until(1, "an error", |e| matches!(e, PlayerEvent::Error { .. }));
        assert!(
            matches!(seen.last(), Some(PlayerEvent::Error { .. })),
            "{seen:?}"
        );
        p.host.shutdown();
        return;
    }
    let seen = p.until(1, "metadata", |e| matches!(e, PlayerEvent::Metadata { .. }));
    let Some(PlayerEvent::Metadata {
        duration, video, ..
    }) = seen.last()
    else {
        unreachable!()
    };
    assert!((duration - 2.0).abs() < 0.1, "{duration}");
    assert_eq!(*video, None);
    let start = Instant::now();
    p.until(1, "the end", |e| *e == PlayerEvent::Ended);
    let took = start.elapsed();
    assert!(took > Duration::from_millis(1200), "played 2 s in {took:?}");
    p.host.shutdown();
}

#[test]
fn a_video_drawn_on_every_frame_plays_to_its_end() {
    for audio in [false, true] {
        let (tracks, packets) = clip(
            VideoCodec::Vp9,
            "vp90-2-02-size-08x08.ivf",
            (8, 8),
            audio,
            1.0,
        );
        let (base, _) = server(vec![("/s.webm", webm(&tracks, &packets))]);
        let mut p = page(933);
        let key = p.player();
        p.load_video(key, 1, &format!("{base}/s.webm"), true);
        let start = Instant::now();
        let mut ended = false;
        while !ended {
            assert!(start.elapsed() < WAIT, "the video stands still");
            // More often than the player's own timer.
            p.client
                .send(RendererToMedia::GrabFrame { key, request: 7 });
            while let Some(m) = p.client.recv_timeout(Duration::from_millis(5)) {
                ended |= m.event == PlayerEvent::Ended;
            }
        }
        p.host.shutdown();
    }
}
