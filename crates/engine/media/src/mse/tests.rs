//! MSE byte-stream parsing, coded frame processing, removal, eviction and
//! the demuxer's reads, on segments built with the test muxers
//! ([`crate::demux::testmux`]): WebM files split at their clusters and
//! fragmented MP4 written by `Mp4Writer::finish_fragmented`. Payloads are
//! fake (the parsers do not decode), except Opus TOC bytes, which give
//! WebM audio frames their duration.

use super::buffer::{AUDIO_QUOTA, SourceBuffer};
use super::stream::{StreamEvent, parser_for};
use super::*;
use crate::demux::testmux::{Mp4Writer, WebmWriter, opus_head, split_webm};
use crate::demux::{TrackCodec, VideoCodec};
use crate::protocol::AppendMode;

const FRAME: i64 = 40_000;
/// An Opus packet: CELT 20 ms, one frame.
const OPUS: &[u8] = &[0xF8, 1, 2, 3];

fn video_track(id: u64) -> TrackInfo {
    TrackInfo::video(id, VideoCodec::Vp9, 64, 48)
}

fn audio_track(id: u64) -> TrackInfo {
    TrackInfo::audio(id, TrackCodec::Opus, 48_000, 2, opus_head(2, 312))
}

/// A WebM stream of `seconds` of 25 fps video (keyframe every 25 frames)
/// and Opus audio: (init, clusters).
fn webm_av(seconds: i64) -> (Vec<u8>, Vec<Vec<u8>>) {
    let mut w = WebmWriter::new(&[video_track(1), audio_track(2)], 1_000_000);
    let frames = seconds * 1_000_000 / FRAME;
    let mut audio = 0;
    for i in 0..frames {
        let t = i * FRAME;
        w.push(1, t, i % 25 == 0, &[i as u8; 100]);
        while audio < t + FRAME {
            w.push(2, audio, true, OPUS);
            audio += 20_000;
        }
    }
    split_webm(&w.finish())
}

fn webm_video(seconds: i64, key_every: i64) -> (Vec<u8>, Vec<Vec<u8>>) {
    let mut w = WebmWriter::new(&[video_track(1)], 1_000_000);
    for i in 0..seconds * 1_000_000 / FRAME {
        w.push(1, i * FRAME, i % key_every == 0, &[i as u8; 1000]);
    }
    split_webm(&w.finish())
}

/// A fragmented MP4 of 25 fps AV1 video, one segment per second.
fn fmp4_video(seconds: i64) -> (Vec<u8>, Vec<Vec<u8>>) {
    let mut t = TrackInfo::video(1, VideoCodec::Av1, 64, 48);
    t.codec_private = vec![0x81, 0, 0, 0];
    let mut w = Mp4Writer::new(&[t], 90_000);
    for i in 0..seconds * 25 {
        w.push(1, i * FRAME, i % 25 == 0, &[i as u8; 200]);
    }
    w.finish_fragmented(1_000_000)
}

fn parse_all(container: Container, data: &[u8], chunk: usize) -> Vec<StreamEvent> {
    let mut p = parser_for(container);
    let mut out = Vec::new();
    for c in data.chunks(chunk.max(1)) {
        p.push(c, &mut out).unwrap();
    }
    p.reset(&mut out);
    out
}

fn frames(events: &[StreamEvent]) -> Vec<(u64, i64, i64, bool, usize)> {
    events
        .iter()
        .filter_map(|e| match e {
            StreamEvent::Frame(f) => Some((f.track, f.pts, f.duration, f.keyframe, f.data.len())),
            StreamEvent::Init(_) => None,
        })
        .collect()
}

#[test]
fn webm_stream_splits_anywhere() {
    let (init, clusters) = webm_av(2);
    assert!(clusters.len() >= 2);
    let mut all = init.clone();
    for c in &clusters {
        all.extend_from_slice(c);
    }
    let whole = parse_all(Container::WebM, &all, all.len());
    let inits = whole
        .iter()
        .filter(|e| matches!(e, StreamEvent::Init(_)))
        .count();
    assert_eq!(inits, 1);
    let f = frames(&whole);
    assert_eq!(f.iter().filter(|x| x.0 == 1).count(), 50);
    assert!(f.iter().filter(|x| x.0 == 2).all(|x| x.2 == 20_000 && x.3));
    // Video durations come from the next frame (no DefaultDuration).
    assert!(f.iter().filter(|x| x.0 == 1).all(|x| x.2 == FRAME), "{f:?}");
    // Every split point gives the same frames.
    for chunk in [1, 2, 3, 7, 13, 64, 1000] {
        assert_eq!(
            frames(&parse_all(Container::WebM, &all, chunk)),
            f,
            "chunk {chunk}"
        );
    }
}

#[test]
fn webm_unknown_sizes_and_reinit() {
    let mut w = WebmWriter::new(&[video_track(1)], 1_000_000);
    w.unknown_sizes = true;
    w.cues = false;
    for i in 0..30 {
        w.push(1, i * FRAME, i % 10 == 0, &[1; 10]);
    }
    let file = w.finish();
    // Twice in a row: a new EBML header ends the unknown-size Segment.
    let mut both = file.clone();
    both.extend_from_slice(&file);
    let ev = parse_all(Container::WebM, &both, 5);
    assert_eq!(
        ev.iter()
            .filter(|e| matches!(e, StreamEvent::Init(_)))
            .count(),
        2
    );
    assert_eq!(frames(&ev).len(), 60);
}

#[test]
fn media_before_init_is_an_error() {
    let (_, clusters) = webm_av(1);
    let mut p = parser_for(Container::WebM);
    assert!(p.push(&clusters[0], &mut Vec::new()).is_err());
    let (_, segments) = fmp4_video(1);
    let mut p = parser_for(Container::Mp4);
    assert!(p.push(&segments[0], &mut Vec::new()).is_err());
}

#[test]
fn fmp4_stream_splits_anywhere() {
    let (init, segments) = fmp4_video(3);
    assert_eq!(segments.len(), 3);
    let mut all = init.clone();
    for s in &segments {
        all.extend_from_slice(s);
    }
    let whole = parse_all(Container::Mp4, &all, all.len());
    let f = frames(&whole);
    assert_eq!(f.len(), 75);
    assert_eq!(f[0], (1, 0, FRAME, true, 200));
    assert_eq!(f[1].1, FRAME);
    assert!(!f[1].3);
    assert!(f[25].3);
    for chunk in [1, 5, 17, 100, 4096] {
        assert_eq!(
            frames(&parse_all(Container::Mp4, &all, chunk)),
            f,
            "chunk {chunk}"
        );
    }
    // Emitted as the mdat arrives: half a segment gives about half the frames.
    let mut p = parser_for(Container::Mp4);
    let mut out = Vec::new();
    p.push(&init, &mut out).unwrap();
    p.push(&segments[0][..segments[0].len() / 2], &mut out)
        .unwrap();
    let n = frames(&out).len();
    assert!(n > 5 && n < 25, "{n}");
    assert!(p.in_media_segment());
}

fn engine() -> MediaSourceEngine {
    MediaSourceEngine::new()
}

fn add(e: &mut MediaSourceEngine, id: u32, mime: &str) {
    e.command(
        MseCommand::AddSourceBuffer {
            id,
            mime: mime.into(),
        },
        0,
    );
}

fn append(e: &mut MediaSourceEngine, id: u32, data: &[u8]) -> MseReport {
    static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    let seq = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    e.command(
        MseCommand::Append {
            id,
            seq,
            data: data.to_vec(),
            last: true,
        },
        0,
    )
    .unwrap()
}

fn ranges_of(r: &MseReport, id: u32) -> Vec<(f64, f64)> {
    r.buffers
        .iter()
        .find(|b| b.id == id)
        .unwrap()
        .ranges
        .clone()
}

#[test]
fn buffered_ranges_and_duration_follow_appends() {
    let mut e = engine();
    add(&mut e, 1, r#"video/webm; codecs="vp9,opus""#);
    let (init, clusters) = webm_av(3);
    let r = append(&mut e, 1, &init);
    assert!(r.error.is_none());
    assert!(e.initialized());
    // Info's Duration: the last block's time.
    assert!(r.duration > 2.9 && r.duration < 3.1, "{}", r.duration);
    assert!(ranges_of(&r, 1).is_empty());
    append(&mut e, 1, &clusters[0]);
    let r = append(&mut e, 1, &clusters[2]);
    let rs = ranges_of(&r, 1);
    assert_eq!(rs.len(), 2, "{rs:?}");
    assert_eq!(rs[0].0, 0.0);
    let r = append(&mut e, 1, &clusters[1]);
    let rs = ranges_of(&r, 1);
    assert_eq!(rs.len(), 1, "{rs:?}");
    assert!((rs[0].1 - 3.0).abs() < 0.05, "{rs:?}");
    // Re-appending the same media changes nothing.
    let before = r.buffers[0].bytes;
    let r = append(&mut e, 1, &clusters[1]);
    assert_eq!(r.buffers[0].bytes, before);
    assert_eq!(ranges_of(&r, 1), rs);
    assert_eq!(e.buffered(), rs);
}

#[test]
fn timestamp_offset_and_append_window() {
    let mut e = engine();
    add(&mut e, 1, "video/webm");
    let (init, clusters) = webm_video(2, 25);
    append(&mut e, 1, &init);
    e.command(
        MseCommand::SetTimestampOffset {
            id: 1,
            offset: 10.0,
        },
        0,
    );
    let r = append(&mut e, 1, &clusters[0]);
    let rs = ranges_of(&r, 1);
    assert!((rs[0].0 - 10.0).abs() < 1e-6, "{rs:?}");
    // A window cutting the second cluster's middle keeps its first part.
    e.command(MseCommand::SetTimestampOffset { id: 1, offset: 0.0 }, 0);
    e.command(
        MseCommand::SetAppendWindow {
            id: 1,
            start: 0.0,
            end: 1.5,
        },
        0,
    );
    let r = append(&mut e, 1, &clusters[1]);
    let rs = ranges_of(&r, 1);
    assert_eq!(rs.len(), 2, "{rs:?}");
    assert!(
        (rs[0].0 - 1.0).abs() < 1e-6 && rs[0].1 <= 1.5 + 1e-9,
        "{rs:?}"
    );
    // Frames before appendWindowStart are dropped up to the next keyframe.
    e.command(
        MseCommand::SetAppendWindow {
            id: 1,
            start: 0.5,
            end: f64::INFINITY,
        },
        0,
    );
    e.command(
        MseCommand::Remove {
            id: 1,
            seq: 9,
            start: 0.0,
            end: 100.0,
        },
        0,
    );
    let r = append(&mut e, 1, &clusters[0]);
    assert!(
        ranges_of(&r, 1).is_empty(),
        "no keyframe after 0.5 s in cluster 0"
    );
}

#[test]
fn sequence_mode_places_segments_back_to_back() {
    let mut e = engine();
    add(&mut e, 1, "video/webm");
    let (init, clusters) = webm_video(2, 25);
    append(&mut e, 1, &init);
    e.command(
        MseCommand::SetMode {
            id: 1,
            mode: AppendMode::Sequence,
        },
        0,
    );
    // The second second first, then the first: they follow each other.
    append(&mut e, 1, &clusters[1]);
    let r = append(&mut e, 1, &clusters[0]);
    let rs = ranges_of(&r, 1);
    assert_eq!(rs.len(), 1, "{rs:?}");
    assert!(
        (rs[0].0).abs() < 1e-6 && (rs[0].1 - 2.0).abs() < 1e-6,
        "{rs:?}"
    );
    // timestampOffset moved: the last segment started at 1 s, its media at 0 s.
    assert!((r.buffers[0].timestamp_offset - 1.0).abs() < 1e-6);
}

#[test]
fn overlapping_appends_replace_and_remove_extends_to_keyframes() {
    let mut e = engine();
    add(&mut e, 1, "video/mp4");
    let (init, segments) = fmp4_video(3);
    append(&mut e, 1, &init);
    for s in &segments {
        append(&mut e, 1, s);
    }
    let bytes = |e: &mut MediaSourceEngine| e.report(None, None, 0).buffers[0].bytes;
    let full = bytes(&mut e);
    assert_eq!(full, 75 * 200);
    // Replacing the middle segment keeps one copy.
    append(&mut e, 1, &segments[1]);
    assert_eq!(bytes(&mut e), full);
    // remove(0.5, 1.2): from 0.5 to the keyframe at 2.0 (the frames up to
    // the next keyframe after 1.2 depend on removed ones).
    let r = e
        .command(
            MseCommand::Remove {
                id: 1,
                seq: 3,
                start: 0.5,
                end: 1.2,
            },
            0,
        )
        .unwrap();
    assert_eq!(r.done, Some((1, 3)));
    let rs = ranges_of(&r, 1);
    assert_eq!(rs.len(), 2, "{rs:?}");
    assert!(
        (rs[0].1 - 0.52).abs() < 0.03 && (rs[1].0 - 2.0).abs() < 1e-6,
        "{rs:?}"
    );
}

#[test]
fn eviction_frees_old_media_and_reports_quota() {
    let mut e = engine();
    add(&mut e, 1, "audio/webm");
    let mut w = WebmWriter::new(&[audio_track(1)], 1_000_000);
    // 20 ms Opus frames of 4 KiB: 200 KiB per second.
    let big = {
        let mut b = vec![0u8; 4096];
        b[0] = 0xF8;
        b
    };
    for i in 0..100 * 50 {
        w.push(1, i * 20_000, true, &big);
    }
    let (init, clusters) = split_webm(&w.finish());
    append(&mut e, 1, &init);
    let mut last = None;
    for c in &clusters {
        last = Some(e.command(
            MseCommand::Append {
                id: 1,
                seq: 1,
                data: c.clone(),
                last: true,
            },
            90_000_000,
        ));
    }
    let r = last.flatten().unwrap();
    let b = &r.buffers[0];
    assert_eq!(b.quota, AUDIO_QUOTA as u64);
    // 100 s of 200 KiB/s is 20 MiB: the oldest media was evicted.
    assert!(b.bytes <= AUDIO_QUOTA as u64 + 300_000, "{}", b.bytes);
    assert!(b.ranges[0].0 > 10.0, "{:?}", b.ranges);
    assert!((b.ranges.last().unwrap().1 - 100.0).abs() < 0.1);
}

#[test]
fn change_type_switches_container_and_codec() {
    let mut e = engine();
    add(&mut e, 1, r#"video/webm; codecs="vp9""#);
    let (winit, wclusters) = webm_video(1, 25);
    append(&mut e, 1, &winit);
    append(&mut e, 1, &wclusters[0]);
    e.command(
        MseCommand::ChangeType {
            id: 1,
            mime: r#"video/mp4; codecs="av01.0.05M.08""#.into(),
        },
        0,
    );
    let (minit, msegments) = fmp4_video(2);
    let r = append(&mut e, 1, &minit);
    assert!(r.error.is_none(), "{:?}", r.error);
    let r = append(&mut e, 1, &msegments[1]);
    assert!(r.error.is_none());
    assert_eq!(ranges_of(&r, 1).len(), 1);
    // The reader sees the new configuration on the first AV1 frame.
    let ids: Vec<u64> = e.tracks().iter().map(|(t, _)| t.id).collect();
    let mut configs = Vec::new();
    while let Next::Packet(p) = e.next_packet(&ids) {
        if let Some(c) = p.config {
            configs.push((p.pts_us, c.codec.clone()));
        }
    }
    assert_eq!(
        configs,
        vec![(1_000_000, TrackCodec::Video(VideoCodec::Av1))]
    );
}

#[test]
fn append_errors_reset_the_parser() {
    let mut e = engine();
    add(&mut e, 1, "video/webm");
    let r = append(
        &mut e,
        1,
        b"\x1A\x45\xDF\xA3garbage that is not EBML at all",
    );
    assert!(r.error.is_some());
    let (init, _) = webm_video(1, 25);
    let r = append(&mut e, 1, &init);
    assert!(r.error.is_none(), "{:?}", r.error);
    // Chunks of a failed append are dropped quietly.
    let r = e.command(
        MseCommand::Append {
            id: 1,
            seq: 77,
            data: vec![0; 5],
            last: false,
        },
        0,
    );
    assert!(r.unwrap().error.is_some());
    assert!(
        e.command(
            MseCommand::Append {
                id: 1,
                seq: 77,
                data: vec![0; 10],
                last: true
            },
            0
        )
        .is_none()
    );
}

#[test]
fn reads_interleave_wait_for_gaps_and_seek_into_appended_data() {
    let mut e = engine();
    add(&mut e, 1, "video/webm");
    add(&mut e, 2, "audio/webm");
    let mut v = WebmWriter::new(&[video_track(1)], 1_000_000);
    let mut a = WebmWriter::new(&[audio_track(1)], 1_000_000);
    for i in 0..100 {
        v.push(1, i * FRAME, i % 25 == 0, &[1; 10]);
    }
    for i in 0..200 {
        a.push(1, i * 20_000, true, OPUS);
    }
    let (vinit, vc) = split_webm(&v.finish());
    let (ainit, ac) = split_webm(&a.finish());
    append(&mut e, 1, &vinit);
    assert!(!e.initialized());
    append(&mut e, 2, &ainit);
    assert!(e.initialized());
    let ids: Vec<u64> = e.tracks().iter().map(|(t, _)| t.id).collect();
    assert_eq!(ids.len(), 2);
    // Video only: the reader waits for audio.
    append(&mut e, 1, &vc[0]);
    assert!(matches!(e.next_packet(&ids), Next::Wait));
    append(&mut e, 2, &ac[0]);
    let mut last = i64::MIN;
    let mut count = 0;
    while let Next::Packet(p) = e.next_packet(&ids) {
        assert!(
            p.pts_us >= last.saturating_sub(FRAME),
            "decode order across tracks"
        );
        last = p.pts_us;
        count += 1;
    }
    assert!(count > 50, "{count}");
    // Seek to 3.3 s: not buffered yet.
    assert_eq!(e.seek(&ids, 3_300_000), None);
    append(&mut e, 1, &vc[3]);
    append(&mut e, 2, &ac[3]);
    // The video keyframe at 3 s.
    assert_eq!(e.seek(&ids, 3_300_000), Some(3_000_000));
    let Next::Packet(p) = e.next_packet(&ids) else {
        panic!("no packet after the seek")
    };
    assert_eq!(p.pts_us, 3_000_000);
    // End of stream: the readers end after the last frames.
    e.command(MseCommand::EndOfStream(None), 0);
    let mut n = 0;
    loop {
        match e.next_packet(&ids) {
            Next::Packet(_) => n += 1,
            Next::End => break,
            Next::Wait => panic!("waiting after the end of stream"),
        }
        assert!(n < 1000);
    }
    assert!((e.duration() - 4.0).abs() < 0.05, "{}", e.duration());
}

#[test]
fn source_buffer_rejects_unknown_types() {
    assert!(SourceBuffer::new(1, "video/x-flv").is_none());
    assert!(SourceBuffer::new(1, "audio/mp4; codecs=opus").is_some());
}

#[test]
fn reports_survive_validation() {
    use rustomium_ipc::Validate;
    let mut e = engine();
    add(&mut e, 1, "video/webm");
    let (init, clusters) = webm_video(1, 25);
    append(&mut e, 1, &init);
    let r = append(&mut e, 1, &clusters[0]);
    assert!(r.validate().is_ok());
    let r = e.report(None, Some("x".repeat(10_000)), 0);
    assert!(r.validate().is_ok(), "errors are truncated");
}

/// H.264 with B-frames (a pyramid of three): in decode order the P frame
/// is presented four frames after the frame read before it, which is not
/// a gap; the reader must not wait for data that is already there.
#[test]
fn b_frame_reordering_is_not_a_gap() {
    let mut e = engine();
    add(&mut e, 1, r#"video/mp4; codecs="avc1.64001f""#);
    let mut t = TrackInfo::video(1, VideoCodec::H264, 64, 48);
    t.codec_private = vec![1, 0x64, 0, 0x1F, 0xFF, 0xE0, 0];
    let mut w = Mp4Writer::new(&[t], 90_000);
    let tick = FRAME * 90_000 / 1_000_000;
    // Presentation order I0 B1 B2 B3 P4 ...; decode order I0 P4 B2 B1 B3
    // P8 B6 B5 B7 ...
    let mut order = vec![0i64];
    for g in 0..10 {
        order.extend([4, 2, 1, 3].map(|k| 4 * g + k));
    }
    let n = order.len();
    for (dts, &pts) in order.iter().enumerate() {
        let dts = dts as i64;
        w.push_sample(
            1,
            dts * tick,
            ((pts - dts) * tick) as i32,
            pts == 0,
            &[1; 10],
        );
    }
    let (init, segments) = w.finish_fragmented(10_000_000);
    append(&mut e, 1, &init);
    for s in &segments {
        append(&mut e, 1, s);
    }
    let ids: Vec<u64> = e.tracks().iter().map(|(t, _)| t.id).collect();
    let mut count = 0;
    while let Next::Packet(_) = e.next_packet(&ids) {
        count += 1;
    }
    assert_eq!(count, n, "every appended frame is read without waiting");
}
