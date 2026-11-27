use std::io::Cursor;

use super::*;
use crate::demux::testmux::{InterruptOnce, Mp4Writer, cat, full_box, mp4_box, opus_head};
use crate::demux::{Demuxer, open};
use crate::ring::video::{ColorInfo, ColorRange, Matrix, Primaries, Transfer};

fn vp9_track() -> TrackInfo {
    let mut v = TrackInfo::video(1, VideoCodec::Vp9, 640, 360);
    v.display_width = 720;
    v.color = ColorInfo {
        matrix: Matrix::Bt2020Ncl,
        range: ColorRange::Limited,
        transfer: Transfer::Pq,
        primaries: Primaries::Bt2020,
    };
    v
}

fn opus_track() -> TrackInfo {
    // Family 1, 6 channels: dOps has the stream count and mapping too.
    let mut a = TrackInfo::audio(2, TrackCodec::Opus, 48_000, 6, opus_head(6, 312));
    a.default = true;
    a
}

/// Expected packets: (track, pts µs, keyframe, data).
type Expected = Vec<(u64, i64, bool, Vec<u8>)>;

/// 3 s of 25 fps VP9 (a keyframe every second) and 20 ms Opus packets, in
/// the writer's timescale of 1000.
fn av_file(configure: impl FnOnce(&mut Mp4Writer)) -> (Vec<u8>, Expected) {
    let mut w = Mp4Writer::new(&[vp9_track(), opus_track()], 1000);
    configure(&mut w);
    let mut expected = Vec::new();
    for i in 0..75i64 {
        let pts = i * 40_000;
        let data = format!("video {i} ")
            .repeat(1 + (i % 5) as usize)
            .into_bytes();
        w.push(1, pts, i % 25 == 0, &data);
        expected.push((1, pts, i % 25 == 0, data));
        for j in 0..2 {
            let apts = pts + j * 20_000;
            let data = format!("audio {apts:08}").into_bytes();
            w.push(2, apts, true, &data);
            expected.push((2, apts, true, data));
        }
    }
    (w.finish(), expected)
}

fn read_all(d: &mut dyn Demuxer) -> Expected {
    let mut out = Vec::new();
    while let Some(p) = d.next_packet().unwrap() {
        out.push((p.track, p.pts_us, p.keyframe, p.data));
    }
    out
}

fn open_bytes(b: Vec<u8>) -> Result<Box<dyn Demuxer>, DemuxError> {
    open(Box::new(Cursor::new(b)))
}

#[test]
fn reads_vp9_and_opus() {
    for (moov_at_end, co64) in [(false, false), (true, false), (true, true)] {
        let (file, expected) = av_file(|w| {
            w.moov_at_end = moov_at_end;
            w.co64 = co64;
        });
        let mut d = open_bytes(file).unwrap();
        let tracks = d.tracks().to_vec();
        let v = &tracks[0];
        assert_eq!(
            (v.id, v.kind, &v.codec),
            (1, TrackKind::Video, &TrackCodec::Video(VideoCodec::Vp9))
        );
        assert_eq!(
            (v.width, v.height, v.display_width, v.display_height),
            (640, 360, 720, 360)
        );
        assert_eq!(v.color, vp9_track().color);
        // The synthesized vpcC payload (version 1).
        assert_eq!(v.codec_private[0], 1);
        assert!(v.default);
        // dOps came back as the same OpusHead.
        assert_eq!(tracks[1], opus_track());
        assert_eq!(d.duration_us(), Some(3_000_000));
        let got = read_all(&mut *d);
        assert_eq!(got, expected, "moov at end {moov_at_end}");
        // Durations follow the decode times.
        d.seek(0).unwrap();
        let p = d.next_packet().unwrap().unwrap();
        assert_eq!(p.duration_us, Some(40_000));
    }
}

#[test]
fn seeks_to_keyframes() {
    let (file, _) = av_file(|_| {});
    let mut d = open_bytes(file).unwrap();
    for (target, want) in [
        (1_500_000, 1_000_000),
        (0, 0),
        (2_000_000, 2_000_000),
        (99_000_000, 2_000_000),
        (-1, 0),
    ] {
        assert_eq!(d.seek(target).unwrap(), want);
        let got = read_all(&mut *d);
        let first_video = got.iter().find(|p| p.0 == 1).unwrap();
        assert_eq!((first_video.1, first_video.2), (want, true));
        let first_audio = got.iter().find(|p| p.0 == 2).unwrap();
        assert!(first_audio.1 <= want && first_audio.1 > want - 40_000);
    }
}

#[test]
fn seeks_audio_only() {
    let mut w = Mp4Writer::new(&[opus_track()], 48_000);
    for i in 0..100 {
        w.push(2, i * 20_000, true, &[i as u8; 3]);
    }
    let mut d = open_bytes(w.finish()).unwrap();
    assert_eq!(d.seek(1_234_000).unwrap(), 1_220_000);
    assert_eq!(d.next_packet().unwrap().unwrap().pts_us, 1_220_000);
}

#[test]
fn applies_ctts_and_edit_lists() {
    // I P B B (decode order) with display order I B B P; timescale 30.
    let video = TrackInfo::video(1, VideoCodec::Av1, 64, 48);
    for (negative, media_time, empty_us) in [(false, 2, 0), (true, 0, 0), (false, 2, 500_000)] {
        let mut w = Mp4Writer::new(std::slice::from_ref(&video), 30);
        let offsets: [i32; 4] = if negative {
            [0, 2, -1, -1]
        } else {
            [2, 4, 1, 1]
        };
        for (i, off) in offsets.iter().enumerate() {
            w.push_sample(1, i as i64, *off, i == 0, &[i as u8]);
        }
        if media_time != 0 || empty_us != 0 {
            w.edit_list(1, empty_us, media_time);
        }
        let mut d = open_bytes(w.finish()).unwrap();
        let pts: Vec<i64> = read_all(&mut *d).iter().map(|p| p.1).collect();
        let want: Vec<i64> = [0, 3, 1, 2]
            .iter()
            .map(|&f| f * 1_000_000 / 30 + empty_us as i64)
            .collect();
        assert_eq!(
            pts, want,
            "negative {negative} media_time {media_time} empty {empty_us}"
        );
    }
}

#[test]
fn fragmented_and_unsupported() {
    let mut w = Mp4Writer::new(&[vp9_track()], 1000);
    w.mvex = true;
    assert_eq!(
        open_bytes(w.finish()).err(),
        Some(DemuxError::Unsupported("fragmented MP4".into()))
    );

    let avc = TrackInfo {
        codec: TrackCodec::Unsupported("mp4v".into()),
        ..TrackInfo::video(1, VideoCodec::Vp9, 64, 64)
    };
    let mut w = Mp4Writer::new(&[avc, opus_track()], 1000);
    w.push(1, 0, true, b"mpeg4");
    w.push(2, 0, true, b"opus");
    let mut d = open_bytes(w.finish()).unwrap();
    assert_eq!(d.tracks()[0].codec, TrackCodec::Unsupported("mp4v".into()));
    assert_eq!(read_all(&mut *d), vec![(2, 0, true, b"opus".to_vec())]);

    let enc = TrackInfo {
        codec: TrackCodec::Unsupported("encv".into()),
        ..vp9_track()
    };
    let mut w = Mp4Writer::new(&[enc], 1000);
    w.push(1, 0, true, b"x");
    let d = open_bytes(w.finish()).unwrap();
    assert_eq!(
        d.tracks()[0].codec,
        TrackCodec::Unsupported("encrypted".into())
    );
}

#[test]
fn converts_dops() {
    let head = opus_head(6, 3840);
    let dops = crate::demux::testmux::opus_head_to_dops(&head);
    assert_eq!(&dops[..4], &[0, 6, 0x0F, 0x00]);
    assert_eq!(dops_to_opus_head(&dops).unwrap(), head);
    let stereo = opus_head(2, 312);
    assert_eq!(
        dops_to_opus_head(&crate::demux::testmux::opus_head_to_dops(&stereo)).unwrap(),
        stereo
    );
    assert!(dops_to_opus_head(&[0, 6, 0, 0]).is_err());
    assert!(dops_to_opus_head(&[1, 2, 0, 0, 0, 0, 0, 0, 0, 0, 0]).is_err());
}

#[test]
fn restarts_after_interrupted_reads() {
    let (file, expected) = av_file(|w| w.moov_at_end = true);
    for n in 0..40 {
        let mut d = match open(Box::new(InterruptOnce::new(file.clone(), n))) {
            Ok(d) => d,
            Err(DemuxError::Interrupted) => open_bytes(file.clone()).unwrap(),
            Err(e) => panic!("{e}"),
        };
        let mut got = Vec::new();
        loop {
            match d.next_packet() {
                Ok(Some(p)) => got.push((p.track, p.pts_us, p.keyframe, p.data)),
                Ok(None) => break,
                Err(DemuxError::Interrupted) => {}
                Err(e) => panic!("{e}"),
            }
        }
        assert_eq!(got, expected, "interrupted at read {n}");
    }
}

#[test]
fn truncated_files_play_up_to_the_cut() {
    let (file, expected) = av_file(|_| {});
    for cut in (0..file.len()).step_by(61) {
        let Ok(mut d) = open_bytes(file[..cut].to_vec()) else {
            continue;
        };
        let got = read_all(&mut *d);
        assert_eq!(got[..], expected[..got.len()], "cut at {cut}");
    }
    let (file, _) = av_file(|w| w.moov_at_end = true);
    assert!(matches!(
        open_bytes(file[..file.len() - 10].to_vec()),
        Err(DemuxError::Unsupported(_))
    ));
}

fn stbl_track(stbl: &[Vec<u8>]) -> Vec<u8> {
    let mut tkhd = vec![0u8; 8];
    tkhd.extend_from_slice(&1u32.to_be_bytes());
    tkhd.extend_from_slice(&[0; 72]);
    let mut mdhd = vec![0u8; 8];
    mdhd.extend_from_slice(&1000u32.to_be_bytes());
    mdhd.extend_from_slice(&[0; 8]);
    let mut hdlr = vec![0u8; 4];
    hdlr.extend_from_slice(b"soun");
    hdlr.extend_from_slice(&[0; 13]);
    let mut entry = vec![0u8; 28];
    entry[7] = 1;
    let dops = mp4_box(b"dOps", &[0, 2, 1, 56, 0, 0, 187, 128, 0, 0, 0]);
    let stsd = full_box(
        b"stsd",
        0,
        0,
        &cat(&[
            1u32.to_be_bytes().to_vec(),
            mp4_box(b"Opus", &cat(&[entry, dops])),
        ]),
    );
    let stbl = mp4_box(b"stbl", &cat(&[vec![stsd], stbl.to_vec()].concat()));
    mp4_box(
        b"trak",
        &cat(&[
            full_box(b"tkhd", 0, 3, &tkhd),
            mp4_box(
                b"mdia",
                &cat(&[
                    full_box(b"mdhd", 0, 0, &mdhd),
                    full_box(b"hdlr", 0, 0, &hdlr),
                    mp4_box(b"minf", &stbl),
                ]),
            ),
        ]),
    )
}

fn table(kind: &[u8; 4], entries: &[u32]) -> Vec<u8> {
    let mut p = Vec::new();
    for e in entries {
        p.extend_from_slice(&e.to_be_bytes());
    }
    full_box(kind, 0, 0, &p)
}

#[test]
fn hostile_tables() {
    let file = |trak: Vec<u8>| cat(&[mp4_box(b"ftyp", b"isom"), mp4_box(b"moov", &trak)]);
    // A constant-size stsz claiming 4M samples, but only one chunk of 3.
    let trak = stbl_track(&[
        table(b"stsz", &[10, 4_000_000]),
        table(b"stsc", &[1, 1, 3, 1]),
        table(b"stco", &[1, 0]),
        table(b"stts", &[1, u32::MAX, 1]),
    ]);
    let mut d = open_bytes(file(trak)).unwrap();
    // Offsets point into the file's start: three 10-byte samples.
    for _ in 0..3 {
        assert_eq!(d.next_packet().unwrap().unwrap().data.len(), 10);
    }
    assert_eq!(d.next_packet().unwrap(), None);
    // Too many samples.
    let trak = stbl_track(&[table(b"stsz", &[10, 5_000_000])]);
    assert!(matches!(
        open_bytes(file(trak)),
        Err(DemuxError::Unsupported(_))
    ));
    // Tables whose counts exceed their boxes.
    for t in [
        table(b"stsz", &[0, 1000, 1]),
        table(b"stco", &[1_000_000]),
        table(b"stts", &[u32::MAX, 1, 1]),
        table(b"stsc", &[3]),
    ] {
        // The bad table comes last (it replaces the good one).
        let trak = stbl_track(&[
            table(b"stsz", &[0, 0]),
            table(b"stco", &[0]),
            table(b"stsc", &[0]),
            table(b"stts", &[0]),
            t,
        ]);
        assert!(matches!(
            open_bytes(file(trak)),
            Err(DemuxError::Corrupt(_))
        ));
    }
    // A sample larger than the cap: Corrupt, then the next one.
    let trak = stbl_track(&[
        table(b"stsz", &[0, 2, 20_000_000, 4]),
        table(b"stsc", &[1, 1, 1, 1]),
        table(b"stco", &[2, 0, 0]),
        table(b"stts", &[1, 2, 1]),
    ]);
    let mut d = open_bytes(file(trak)).unwrap();
    assert!(matches!(d.next_packet(), Err(DemuxError::Corrupt(_))));
    assert_eq!(d.next_packet().unwrap().unwrap().data.len(), 4);
    // A moov over the cap, and one claiming more than the file has.
    let mut big = ((MAX_HEADER_BYTES + 100) as u32).to_be_bytes().to_vec();
    big.extend_from_slice(b"moov");
    assert!(matches!(
        open_bytes(cat(&[mp4_box(b"ftyp", b"isom"), big])),
        Err(DemuxError::Corrupt(_))
    ));
    let mut short = (32u32 << 20).to_be_bytes().to_vec();
    short.extend_from_slice(b"moov");
    short.extend_from_slice(&[0; 64]);
    assert_eq!(
        open_bytes(cat(&[mp4_box(b"ftyp", b"isom"), short])).err(),
        Some(DemuxError::Unsupported("truncated".into()))
    );
    // A 64-bit mdat size past the end, then nothing.
    let mut mdat = 1u32.to_be_bytes().to_vec();
    mdat.extend_from_slice(b"mdat");
    mdat.extend_from_slice(&(1u64 << 62).to_be_bytes());
    assert!(matches!(
        open_bytes(cat(&[mp4_box(b"ftyp", b"isom"), mdat])),
        Err(DemuxError::Unsupported(_))
    ));
    // A box smaller than its header.
    assert!(box_header(&[0, 0, 0, 4, b'f', b'r', b'e', b'e']).is_err());
}

#[test]
fn mutated_files_do_not_panic() {
    let (file, _) = av_file(|_| {});
    let mut seed = 0x9E37_79B9_7F4A_7C15u64;
    let mut next = move || {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        seed
    };
    for _ in 0..300 {
        let mut f = file.clone();
        for _ in 0..(1 + next() % 8) {
            // Mostly the moov (the first ~2 KB).
            let i = (next() as usize) % f.len().min(3000);
            f[i] = next() as u8;
        }
        let Ok(mut d) = open_bytes(f) else { continue };
        for i in 0..400 {
            match d.next_packet() {
                Ok(Some(p)) => {
                    assert!(d.tracks().iter().any(|t| t.id == p.track));
                    assert!(p.data.len() <= crate::demux::MAX_PACKET_BYTES);
                }
                Ok(None) | Err(_) => break,
            }
            if i == 50 {
                let _ = d.seek((next() % 4_000_000) as i64);
            }
        }
    }
}
