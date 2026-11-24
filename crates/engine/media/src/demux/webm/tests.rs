use std::io::Cursor;

use super::*;
use crate::demux::testmux::{
    InterruptOnce, Lacing, WebmWriter, cat, el, el_uint, id_bytes, opus_head, size_vint,
};
use crate::demux::{Demuxer, open};
use crate::ring::video::{ColorInfo, ColorRange, Matrix, Primaries, Transfer};

fn vp9_track() -> TrackInfo {
    let mut v = TrackInfo::video(1, VideoCodec::Vp9, 640, 360);
    v.display_width = 480;
    v.display_height = 360;
    v.color = ColorInfo {
        matrix: Matrix::Bt709,
        range: ColorRange::Full,
        transfer: Transfer::Bt709,
        primaries: Primaries::Bt709,
    };
    v
}

fn opus_track() -> TrackInfo {
    let mut a = TrackInfo::audio(2, TrackCodec::Opus, 48_000, 2, opus_head(2, 312));
    a.codec_delay_us = 6500;
    a.seek_preroll_us = 80_000;
    a.default = false;
    a
}

/// Expected packets: (track, pts µs, keyframe, data).
type Expected = Vec<(u64, i64, bool, Vec<u8>)>;

/// 3 s of 25 fps VP9 (a keyframe every second) and 20 ms Opus packets,
/// interleaved by time.
fn av_packets() -> Expected {
    let mut out = Vec::new();
    for i in 0..75i64 {
        let pts = i * 40_000;
        out.push((
            1,
            pts,
            i % 25 == 0,
            format!("video {i} ")
                .repeat(1 + (i % 7) as usize)
                .into_bytes(),
        ));
        for j in 0..2 {
            let apts = pts + j * 20_000;
            out.push((2, apts, true, format!("audio {apts}").into_bytes()));
        }
    }
    out
}

fn av_file(configure: impl FnOnce(&mut WebmWriter)) -> (Vec<u8>, Expected) {
    let mut w = WebmWriter::new(&[vp9_track(), opus_track()], 1_000_000);
    configure(&mut w);
    let packets = av_packets();
    for (t, pts, key, data) in &packets {
        w.push(*t, *pts, *key, data);
    }
    (w.finish(), packets)
}

fn read_all(d: &mut dyn Demuxer) -> Expected {
    let mut out = Vec::new();
    while let Some(p) = d.next_packet().unwrap() {
        assert!(d.tracks().iter().any(|t| t.id == p.track));
        out.push((p.track, p.pts_us, p.keyframe, p.data));
    }
    out
}

fn open_bytes(b: Vec<u8>) -> Result<Box<dyn Demuxer>, DemuxError> {
    open(Box::new(Cursor::new(b)))
}

#[test]
fn reads_vp9_and_opus() {
    let (file, expected) = av_file(|_| {});
    let mut d = open_bytes(file).unwrap();
    let tracks = d.tracks().to_vec();
    assert_eq!(tracks.len(), 2);
    assert_eq!(tracks[0], vp9_track());
    assert_eq!(tracks[1], opus_track());
    assert_eq!(d.duration_us(), Some(2_980_000));
    assert_eq!(read_all(&mut *d), expected);
    assert_eq!(d.next_packet().unwrap(), None);
}

#[test]
fn reads_unknown_sizes_and_no_cues() {
    for (unknown, cues, seek_head) in [
        (true, true, true),
        (true, false, false),
        (false, false, true),
    ] {
        let (file, expected) = av_file(|w| {
            w.unknown_sizes = unknown;
            w.cues = cues;
            w.seek_head = seek_head;
        });
        let mut d = open_bytes(file).unwrap();
        assert_eq!(read_all(&mut *d), expected, "unknown {unknown} cues {cues}");
    }
}

/// The packets from a seek: the first one must be the video keyframe.
fn check_seek(d: &mut dyn Demuxer, target: i64, want: i64) {
    assert_eq!(d.seek(target).unwrap(), want, "seek to {target}");
    let p = d.next_packet().unwrap().unwrap();
    assert_eq!(
        (p.track, p.pts_us, p.keyframe),
        (1, want, true),
        "seek to {target}"
    );
    // Everything after comes in file order from there.
    let rest = read_all(d);
    assert!(rest.iter().all(|p| p.1 >= want - 40_000));
}

#[test]
fn seeks_with_and_without_cues() {
    for (unknown, cues) in [(false, true), (false, false), (true, true), (true, false)] {
        let (file, _) = av_file(|w| {
            w.unknown_sizes = unknown;
            w.cues = cues;
        });
        let mut d = open_bytes(file).unwrap();
        check_seek(&mut *d, 1_500_000, 1_000_000);
        check_seek(&mut *d, 0, 0);
        check_seek(&mut *d, 2_000_000, 2_000_000);
        check_seek(&mut *d, 1_999_999, 1_000_000);
        check_seek(&mut *d, 60_000_000, 2_000_000);
        check_seek(&mut *d, -5, 0);
    }
}

#[test]
fn seeks_audio_only() {
    let mut w = WebmWriter::new(&[opus_track()], 1_000_000);
    w.cluster_ms = 300;
    for i in 0..100 {
        w.push(2, i * 20_000, true, &[i as u8; 10]);
    }
    for cues in [true, false] {
        let mut w = w.clone();
        w.cues = cues;
        let mut d = open_bytes(w.finish()).unwrap();
        assert_eq!(d.seek(1_234_000).unwrap(), 1_220_000);
        assert_eq!(d.next_packet().unwrap().unwrap().pts_us, 1_220_000);
    }
}

#[test]
fn seek_finds_keyframes_in_earlier_clusters() {
    // Clusters cut every 200 ms, video keyframes only every 2 s.
    let mut w = WebmWriter::new(&[vp9_track()], 1_000_000);
    w.cluster_ms = 200;
    w.cues = false;
    for i in 0..100i64 {
        w.push(1, i * 40_000, i % 50 == 0, &[1, 2, 3]);
    }
    let mut d = open_bytes(w.finish()).unwrap();
    assert_eq!(d.seek(3_900_000).unwrap(), 2_000_000);
    let p = d.next_packet().unwrap().unwrap();
    assert_eq!((p.pts_us, p.keyframe), (2_000_000, true));
}

#[test]
fn reads_laced_blocks() {
    let audio = TrackInfo::audio(
        1,
        TrackCodec::Vorbis,
        44_100,
        1,
        vec![2, 1, 1, 0xAA, 0xBB, 0xCC],
    );
    let big = vec![7u8; 600];
    let frames: [&[u8]; 4] = [b"a", &big, b"", b"tail frame"];
    let equal: [&[u8]; 3] = [b"xyz", b"uvw", b"rst"];
    let mut w = WebmWriter::new(std::slice::from_ref(&audio), 1_000_000);
    w.push_laced(1, 0, Lacing::Xiph, &frames);
    w.push_laced(1, 10_000, Lacing::Ebml, &frames);
    w.push_laced(1, 20_000, Lacing::Fixed, &equal);
    w.push_laced(1, 30_000, Lacing::Ebml, &[b"only"]);
    let mut d = open_bytes(w.finish()).unwrap();
    assert_eq!(d.tracks()[0], audio);
    let got = read_all(&mut *d);
    let mut want = Vec::new();
    for (pts, f) in [
        (0, &frames[..]),
        (10_000, &frames[..]),
        (20_000, &equal[..]),
        (30_000, &[&b"only"[..]][..]),
    ] {
        want.extend(f.iter().map(|f| (1, pts, true, f.to_vec())));
    }
    assert_eq!(got, want);
}

#[test]
fn parses_lacing_errors() {
    // Track 1, timecode 0, Xiph lacing with 3 frames whose sizes overrun.
    assert!(parse_block(&[0x81, 0, 0, 0x02, 2, 200, 200, 1, 2]).is_err());
    // Fixed lacing that does not divide.
    assert!(parse_block(&[0x81, 0, 0, 0x04, 1, 1, 2, 3]).is_err());
    // EBML lacing with a negative size.
    assert!(parse_block(&[0x81, 0, 0, 0x06, 2, 0x81, 0x80, 1, 2]).is_err());
    // Truncated headers.
    assert!(parse_block(&[0x81, 0]).is_err());
    assert!(parse_block(&[0x81, 0, 0, 0x02]).is_err());
    let b = parse_block(&[0x82, 0xFF, 0xFE, 0x80, 9, 9]).unwrap();
    assert_eq!((b.track, b.timecode, b.keyframe()), (2, -2, true));
    assert_eq!(b.frames.len(), 1);
    assert_eq!(b.frames[0], 4..6);
}

#[test]
fn reads_block_groups() {
    let mut w = WebmWriter::new(&[vp9_track(), opus_track()], 1_000_000);
    w.push_group(1, 0, true, b"key", Some(40_000), 0);
    w.push_group(2, 0, true, b"aud", Some(20_000), 0);
    w.push_group(1, 40_000, false, b"delta", None, 0);
    w.push_group(2, 20_000, true, b"last audio", Some(20_000), 13_000);
    let mut d = open_bytes(w.finish()).unwrap();
    let mut got = Vec::new();
    while let Some(p) = d.next_packet().unwrap() {
        got.push(p);
    }
    assert_eq!(got.len(), 4);
    assert_eq!(
        (got[0].keyframe, got[0].duration_us, &got[0].data[..]),
        (true, Some(40_000), &b"key"[..])
    );
    assert_eq!(
        (got[2].keyframe, got[2].duration_us, got[2].pts_us),
        (false, None, 40_000)
    );
    assert_eq!(
        (got[3].discard_padding_us, &got[3].data[..]),
        (13_000, &b"last audio"[..])
    );
    // Seeking scans BlockGroups' headers.
    assert_eq!(d.seek(30_000).unwrap(), 0);
    assert_eq!(d.next_packet().unwrap().unwrap().data, b"key");
}

#[test]
fn timestamp_scale_is_applied() {
    let mut w = WebmWriter::new(&[vp9_track()], 100_000);
    w.push(1, 0, true, b"a");
    w.push(1, 1_000_000, true, b"b");
    w.push(1, 2_500_000, true, b"c");
    let mut d = open_bytes(w.finish()).unwrap();
    assert_eq!(d.duration_us(), Some(2_500_000));
    let pts: Vec<i64> = read_all(&mut *d).into_iter().map(|p| p.1).collect();
    assert_eq!(pts, [0, 1_000_000, 2_500_000]);
    assert_eq!(d.seek(2_000_000).unwrap(), 1_000_000);
}

#[test]
fn unsupported_and_disabled_tracks() {
    let avc = TrackInfo {
        codec: TrackCodec::Unsupported("V_MPEG4/ISO/AVC".into()),
        ..TrackInfo::video(1, VideoCodec::Vp8, 320, 240)
    };
    let mut w = WebmWriter::new(&[avc.clone(), opus_track()], 1_000_000);
    w.push(1, 0, true, b"h264");
    w.push(2, 0, true, b"opus");
    let mut d = open_bytes(w.finish()).unwrap();
    assert_eq!(
        d.tracks()[0].codec,
        TrackCodec::Unsupported("V_MPEG4/ISO/AVC".into())
    );
    assert_eq!(read_all(&mut *d), vec![(2, 0, true, b"opus".to_vec())]);

    // ContentEncodings, a disabled track, and a codec in the wrong track type.
    let entry = |extra: Vec<u8>, codec: &str, kind: u64| {
        cat(&[
            el_uint(ID_TRACK_NUMBER, 3),
            el_uint(ID_TRACK_TYPE, kind),
            el(ID_CODEC_ID, codec.as_bytes()),
            extra,
        ])
    };
    let t = parse_track_entry(&entry(el(ID_CONTENT_ENCODINGS, &[]), "V_VP9", 1))
        .unwrap()
        .unwrap();
    assert_eq!(
        t.info.codec,
        TrackCodec::Unsupported("encrypted or compressed track".into())
    );
    assert!(
        parse_track_entry(&entry(el_uint(ID_FLAG_ENABLED, 0), "V_VP9", 1))
            .unwrap()
            .is_none()
    );
    let t = parse_track_entry(&entry(Vec::new(), "A_OPUS", 1))
        .unwrap()
        .unwrap();
    assert!(!t.info.codec.supported());
    // DisplayUnit 3: an aspect ratio.
    let video = el(
        ID_VIDEO,
        &cat(&[
            el_uint(ID_PIXEL_WIDTH, 720),
            el_uint(ID_PIXEL_HEIGHT, 576),
            el_uint(ID_DISPLAY_WIDTH, 16),
            el_uint(ID_DISPLAY_HEIGHT, 9),
            el_uint(ID_DISPLAY_UNIT, 3),
        ]),
    );
    let t = parse_track_entry(&entry(video, "V_VP8", 1))
        .unwrap()
        .unwrap();
    assert_eq!(
        (t.info.width, t.info.display_width, t.info.display_height),
        (720, 1024, 576)
    );
}

/// Reads all packets, retrying `Interrupted`.
fn read_retrying(d: &mut dyn Demuxer) -> Expected {
    let mut out = Vec::new();
    loop {
        match d.next_packet() {
            Ok(Some(p)) => out.push((p.track, p.pts_us, p.keyframe, p.data)),
            Ok(None) => return out,
            Err(DemuxError::Interrupted) => {}
            Err(e) => panic!("{e}"),
        }
    }
}

#[test]
fn restarts_after_interrupted_reads() {
    for unknown in [false, true] {
        let (file, expected) = av_file(|w| w.unknown_sizes = unknown);
        for n in 0..60 {
            // Opening may be interrupted too: the player retries.
            let mut d = match open(Box::new(InterruptOnce::new(file.clone(), n))) {
                Ok(d) => d,
                Err(DemuxError::Interrupted) => open(Box::new(Cursor::new(file.clone()))).unwrap(),
                Err(e) => panic!("{e}"),
            };
            assert_eq!(read_retrying(&mut *d), expected, "interrupted at read {n}");
        }
        // An interrupted seek leaves the demuxer usable; seeking again works.
        for n in 0..30 {
            let mut d =
                WebmDemuxer::open(Box::new(InterruptOnce::new(file.clone(), 20 + n))).unwrap();
            let mut got = d.seek(1_500_000);
            if got == Err(DemuxError::Interrupted) {
                got = d.seek(1_500_000);
            }
            assert_eq!(got, Ok(1_000_000));
            let rest = read_retrying(&mut d);
            assert_eq!(rest.first().map(|p| (p.0, p.1)), Some((1, 1_000_000)));
        }
    }
}

#[test]
fn truncated_files_play_up_to_the_cut() {
    let (file, expected) = av_file(|_| {});
    for cut in (0..file.len()).step_by(97) {
        let Ok(mut d) = open_bytes(file[..cut].to_vec()) else {
            continue;
        };
        let mut got = Vec::new();
        while let Ok(Some(p)) = d.next_packet() {
            got.push((p.track, p.pts_us, p.keyframe, p.data));
        }
        assert!(got.len() <= expected.len());
        assert_eq!(got[..], expected[..got.len()], "cut at {cut}");
        let _ = d.seek(1_000_000);
    }
    assert_eq!(
        open_bytes(file[..30].to_vec()).err(),
        Some(DemuxError::Unsupported("truncated".into()))
    );
}

/// An EBML header and a Segment with `body` (known size).
fn segment(body: &[u8]) -> Vec<u8> {
    cat(&[el(ID_EBML, &el(0x4282, b"webm")), el(ID_SEGMENT, body)])
}

#[test]
fn hostile_sizes() {
    let tracks = el(ID_TRACKS, &vp8_entry());
    // A Tracks element claiming 60 MiB in a tiny file: truncated, and no
    // 60 MiB allocation.
    let mut huge_tracks = id_bytes(ID_TRACKS);
    huge_tracks.extend(size_vint(60 << 20));
    huge_tracks.extend_from_slice(&[0; 32]);
    assert_eq!(
        open_bytes(segment(&huge_tracks)).err(),
        Some(DemuxError::Unsupported("truncated".into()))
    );
    // Over the header cap.
    let mut over = id_bytes(ID_TRACKS);
    over.extend(size_vint(1 << 40));
    assert!(matches!(
        open_bytes(segment(&over)),
        Err(DemuxError::Corrupt(_))
    ));
    // A SimpleBlock of 1 GiB: Corrupt, then the stream goes on.
    let mut block = id_bytes(ID_SIMPLE_BLOCK);
    block.extend(size_vint(1 << 30));
    let cluster = cat(&[
        id_bytes(ID_CLUSTER),
        crate::demux::testmux::UNKNOWN_SIZE.to_vec(),
        el_uint(ID_TIMESTAMP, 0),
        block,
    ]);
    let mut d = open_bytes(segment(&cat(&[tracks.clone(), cluster]))).unwrap();
    assert!(matches!(d.next_packet(), Err(DemuxError::Corrupt(_))));
    assert_eq!(d.next_packet(), Ok(None));
    // A Segment size past the end of the file, a Cluster Timestamp of u64::MAX.
    let cluster = el(
        ID_CLUSTER,
        &cat(&[
            el(ID_TIMESTAMP, &[0xFF; 8]),
            el(ID_SIMPLE_BLOCK, &[0x81, 0, 0, 0x80, 1]),
        ]),
    );
    let mut file = cat(&[el(ID_EBML, &el(0x4282, b"webm")), id_bytes(ID_SEGMENT)]);
    file.extend(size_vint(1 << 50));
    file.extend(tracks);
    file.extend(cluster);
    let mut d = open_bytes(file).unwrap();
    assert!(matches!(d.next_packet(), Err(DemuxError::Corrupt(_))));
    let _ = d.seek(5);
    // Not WebM at all.
    assert!(matches!(
        open_bytes(cat(&[el(ID_EBML, &el(0x4282, b"mkvx"))])),
        Err(DemuxError::Unsupported(_))
    ));
    // No Tracks.
    assert!(matches!(
        open_bytes(segment(&el(ID_CLUSTER, &[]))),
        Err(DemuxError::Unsupported(_))
    ));
}

/// One VP8 track entry for hand-built files.
fn vp8_entry() -> Vec<u8> {
    el(
        ID_TRACK_ENTRY,
        &cat(&[
            el_uint(ID_TRACK_NUMBER, 1),
            el_uint(ID_TRACK_TYPE, 1),
            el(ID_CODEC_ID, b"V_VP8"),
        ]),
    )
}

/// Deterministic mutations of a valid file never panic, and packets stay
/// within their caps.
#[test]
fn mutated_files_do_not_panic() {
    let (file, _) = av_file(|w| w.cluster_ms = 400);
    let mut seed = 0x2545_F491_4F6C_DD1Du64;
    let mut next = move || {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        seed
    };
    for _ in 0..300 {
        let mut f = file.clone();
        for _ in 0..(1 + next() % 8) {
            let i = (next() as usize) % f.len();
            f[i] = next() as u8;
        }
        if next() % 4 == 0 {
            f.truncate((next() as usize) % f.len());
        }
        let Ok(mut d) = open_bytes(f) else { continue };
        for i in 0..400 {
            match d.next_packet() {
                Ok(Some(p)) => {
                    assert!(d.tracks().iter().any(|t| t.id == p.track));
                    assert!(p.data.len() <= crate::demux::MAX_PACKET_BYTES);
                }
                Ok(None) => break,
                Err(_) if i % 2 == 0 => break,
                Err(_) => {}
            }
            if i == 50 {
                let _ = d.seek((next() % 4_000_000) as i64);
            }
        }
    }
}
