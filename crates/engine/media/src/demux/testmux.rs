//! Minimal WebM and MP4 *writers* for tests (this crate's and other
//! crates' end-to-end tests): build small files from [`TrackInfo`]s and
//! packets (fake payload bytes are fine for demux tests). Not a general
//! muxer: everything is kept in memory and written by `finish`.
//!
//! ```
//! use rustomium_media::demux::testmux::WebmWriter;
//! use rustomium_media::demux::{TrackInfo, VideoCodec};
//! let mut w = WebmWriter::new(&[TrackInfo::video(1, VideoCodec::Vp9, 64, 48)], 1_000_000);
//! w.push(1, 0, true, b"key");
//! w.push(1, 33_000, false, b"delta");
//! let file: Vec<u8> = w.finish();
//! # assert!(rustomium_media::demux::open(Box::new(std::io::Cursor::new(file))).is_ok());
//! ```

use super::ebml::ID_EBML;
use super::webm::*;
use super::{TrackCodec, TrackInfo, TrackKind, VideoCodec, color_cicp};
use crate::ring::video::{ColorInfo, ColorRange};

// ---------------------------------------------------------------------------
// EBML writing.

pub(crate) fn id_bytes(id: u32) -> Vec<u8> {
    let b = id.to_be_bytes();
    let skip = b.iter().take_while(|&&x| x == 0).count().min(3);
    b[skip..].to_vec()
}

/// A size vint of the smallest length (all-ones values excluded).
pub(crate) fn size_vint(v: u64) -> Vec<u8> {
    let len = (1..=8).find(|&l| v < (1u64 << (7 * l)) - 1).unwrap_or(8);
    vint_of_len(v, len)
}

fn vint_of_len(v: u64, len: usize) -> Vec<u8> {
    let marked = v | (1u64 << (7 * len));
    marked.to_be_bytes()[8 - len..].to_vec()
}

/// The 8-byte "unknown" size.
pub(crate) const UNKNOWN_SIZE: [u8; 8] = [0x01, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF];

pub(crate) fn el(id: u32, payload: &[u8]) -> Vec<u8> {
    let mut out = id_bytes(id);
    out.extend(size_vint(payload.len() as u64));
    out.extend_from_slice(payload);
    out
}

pub(crate) fn el_uint(id: u32, v: u64) -> Vec<u8> {
    let b = v.to_be_bytes();
    let skip = b.iter().take_while(|&&x| x == 0).count().min(7);
    el(id, &b[skip..])
}

/// An unsigned element of fixed 8-byte width (SeekHead positions, whose
/// size must not depend on their value).
fn el_uint8(id: u32, v: u64) -> Vec<u8> {
    el(id, &v.to_be_bytes())
}

pub(crate) fn el_int(id: u32, v: i64) -> Vec<u8> {
    let b = v.to_be_bytes();
    // Drop redundant sign bytes.
    let mut skip = 0;
    while skip < 7
        && ((b[skip] == 0 && b[skip + 1] < 0x80) || (b[skip] == 0xFF && b[skip + 1] >= 0x80))
    {
        skip += 1;
    }
    el(id, &b[skip..])
}

pub(crate) fn el_float(id: u32, v: f64) -> Vec<u8> {
    el(id, &v.to_be_bytes())
}

pub(crate) fn cat(parts: &[Vec<u8>]) -> Vec<u8> {
    parts.concat()
}

/// How a block's frames are laced.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Lacing {
    /// Xiph lacing (255-runs).
    Xiph,
    /// Fixed-size lacing (frames must be equal).
    Fixed,
    /// EBML lacing (size differences).
    Ebml,
}

/// A cluster being written: its timestamp (ticks), its blocks' bytes and
/// its cue (time, track).
type WCluster = (i64, Vec<u8>, Option<(i64, u64)>);

#[derive(Debug, Clone)]
struct WBlock {
    track: u64,
    pts_us: i64,
    keyframe: bool,
    frames: Vec<Vec<u8>>,
    lacing: Option<Lacing>,
    /// Written as a BlockGroup: (BlockDuration µs, DiscardPadding µs).
    group: Option<(Option<i64>, i64)>,
}

/// A WebM writer. Clusters start at video keyframes and at least every
/// `cluster_ms`; Cues point at each cluster's first video keyframe (or
/// first block without video).
#[derive(Debug, Clone)]
pub struct WebmWriter {
    tracks: Vec<TrackInfo>,
    scale_ns: u64,
    blocks: Vec<WBlock>,
    /// Write the Segment and Clusters with unknown sizes (live streams).
    pub unknown_sizes: bool,
    /// Write Cues (after the Clusters, found through the SeekHead).
    pub cues: bool,
    /// Write a SeekHead.
    pub seek_head: bool,
    /// Write Info's Duration.
    pub duration: bool,
    /// Longest cluster, ms.
    pub cluster_ms: i64,
}

impl WebmWriter {
    /// A writer for `tracks` with `timestamp_scale` ns ticks (1,000,000 is
    /// the usual 1 ms).
    pub fn new(tracks: &[TrackInfo], timestamp_scale: u64) -> Self {
        WebmWriter {
            tracks: tracks.to_vec(),
            scale_ns: timestamp_scale.max(1),
            blocks: Vec::new(),
            unknown_sizes: false,
            cues: true,
            seek_head: true,
            duration: true,
            cluster_ms: 1000,
        }
    }

    /// Adds a SimpleBlock (blocks are written in push order).
    pub fn push(&mut self, track: u64, pts_us: i64, keyframe: bool, data: &[u8]) {
        self.blocks.push(WBlock {
            track,
            pts_us,
            keyframe,
            frames: vec![data.to_vec()],
            lacing: None,
            group: None,
        });
    }

    /// Adds a laced keyframe SimpleBlock.
    pub fn push_laced(&mut self, track: u64, pts_us: i64, lacing: Lacing, frames: &[&[u8]]) {
        self.blocks.push(WBlock {
            track,
            pts_us,
            keyframe: true,
            frames: frames.iter().map(|f| f.to_vec()).collect(),
            lacing: Some(lacing),
            group: None,
        });
    }

    /// Adds a BlockGroup (non-keyframes get a ReferenceBlock).
    pub fn push_group(
        &mut self,
        track: u64,
        pts_us: i64,
        keyframe: bool,
        data: &[u8],
        duration_us: Option<i64>,
        discard_padding_us: i64,
    ) {
        self.blocks.push(WBlock {
            track,
            pts_us,
            keyframe,
            frames: vec![data.to_vec()],
            lacing: None,
            group: Some((duration_us, discard_padding_us)),
        });
    }

    fn ticks(&self, us: i64) -> i64 {
        (i128::from(us) * 1000 / i128::from(self.scale_ns)) as i64
    }

    fn is_video(&self, track: u64) -> bool {
        self.tracks
            .iter()
            .any(|t| t.id == track && t.kind == TrackKind::Video)
    }

    fn track_entry(t: &TrackInfo) -> Vec<u8> {
        let codec_id = match &t.codec {
            TrackCodec::Video(VideoCodec::Vp8) => "V_VP8",
            TrackCodec::Video(VideoCodec::Vp9) => "V_VP9",
            TrackCodec::Video(VideoCodec::Av1) => "V_AV1",
            TrackCodec::Video(VideoCodec::H264) => "V_MPEG4/ISO/AVC",
            TrackCodec::Video(VideoCodec::Hevc) => "V_MPEGH/ISO/HEVC",
            TrackCodec::Opus => "A_OPUS",
            TrackCodec::Vorbis => "A_VORBIS",
            TrackCodec::Aac => "A_AAC",
            TrackCodec::Mp3 => "A_MPEG/L3",
            TrackCodec::Unsupported(s) => s.as_str(),
        };
        let mut parts = vec![
            el_uint(ID_TRACK_NUMBER, t.id),
            el_uint(0x73C5, t.id),
            el_uint(
                ID_TRACK_TYPE,
                match t.kind {
                    TrackKind::Video => 1,
                    TrackKind::Audio => 2,
                    TrackKind::Other => 0x11,
                },
            ),
            el_uint(ID_FLAG_DEFAULT, u64::from(t.default)),
            el(ID_CODEC_ID, codec_id.as_bytes()),
        ];
        if !t.codec_private.is_empty() {
            parts.push(el(ID_CODEC_PRIVATE, &t.codec_private));
        }
        if t.codec_delay_us > 0 {
            parts.push(el_uint(ID_CODEC_DELAY, t.codec_delay_us as u64 * 1000));
        }
        if t.seek_preroll_us > 0 {
            parts.push(el_uint(ID_SEEK_PRE_ROLL, t.seek_preroll_us as u64 * 1000));
        }
        match t.kind {
            TrackKind::Video => {
                let mut v = vec![
                    el_uint(ID_PIXEL_WIDTH, u64::from(t.width)),
                    el_uint(ID_PIXEL_HEIGHT, u64::from(t.height)),
                ];
                if (t.display_width, t.display_height) != (t.width, t.height) {
                    v.push(el_uint(ID_DISPLAY_WIDTH, u64::from(t.display_width)));
                    v.push(el_uint(ID_DISPLAY_HEIGHT, u64::from(t.display_height)));
                }
                if t.color != ColorInfo::default() {
                    let (p, tr, m) = color_cicp(&t.color);
                    let range = if t.color.range == ColorRange::Full {
                        2
                    } else {
                        1
                    };
                    v.push(el(
                        ID_COLOUR,
                        &cat(&[
                            el_uint(ID_MATRIX, u64::from(m)),
                            el_uint(ID_RANGE, range),
                            el_uint(ID_TRANSFER, u64::from(tr)),
                            el_uint(ID_PRIMARIES, u64::from(p)),
                        ]),
                    ));
                }
                parts.push(el(ID_VIDEO, &cat(&v)));
            }
            TrackKind::Audio => parts.push(el(
                ID_AUDIO,
                &cat(&[
                    el_float(ID_SAMPLING_FREQUENCY, f64::from(t.sample_rate)),
                    el_uint(ID_CHANNELS, u64::from(t.channels)),
                ]),
            )),
            TrackKind::Other => {}
        }
        el(ID_TRACK_ENTRY, &cat(&parts))
    }

    /// A Block's bytes (track, relative timecode, flags, lacing, frames).
    fn block_body(b: &WBlock, rel: i16, simple: bool) -> Vec<u8> {
        let mut out = if b.track < 127 {
            vint_of_len(b.track, 1)
        } else {
            size_vint(b.track)
        };
        out.extend_from_slice(&rel.to_be_bytes());
        let mut flags = if simple && b.keyframe { 0x80 } else { 0 };
        flags |= match b.lacing {
            None => 0,
            Some(Lacing::Xiph) => 0x02,
            Some(Lacing::Fixed) => 0x04,
            Some(Lacing::Ebml) => 0x06,
        };
        out.push(flags);
        if let Some(lacing) = b.lacing {
            out.push((b.frames.len() - 1) as u8);
            let sizes: Vec<usize> = b.frames[..b.frames.len() - 1]
                .iter()
                .map(Vec::len)
                .collect();
            match lacing {
                Lacing::Xiph => {
                    for mut s in sizes {
                        while s >= 255 {
                            out.push(255);
                            s -= 255;
                        }
                        out.push(s as u8);
                    }
                }
                Lacing::Fixed => {}
                Lacing::Ebml => {
                    if let Some((&first, rest)) = sizes.split_first() {
                        out.extend(size_vint(first as u64));
                        let mut prev = first as i64;
                        for &s in rest {
                            let diff = s as i64 - prev;
                            prev = s as i64;
                            let len = (1..=8)
                                .find(|&l| {
                                    let bias = (1i64 << (7 * l - 1)) - 1;
                                    diff + bias >= 0 && diff + bias < (1i64 << (7 * l)) - 1
                                })
                                .unwrap_or(8);
                            let bias = (1i64 << (7 * len - 1)) - 1;
                            out.extend(vint_of_len((diff + bias) as u64, len));
                        }
                    }
                }
            }
        }
        for f in &b.frames {
            out.extend_from_slice(f);
        }
        out
    }

    fn block_element(&self, b: &WBlock, rel: i16) -> Vec<u8> {
        match b.group {
            None => el(ID_SIMPLE_BLOCK, &Self::block_body(b, rel, true)),
            Some((duration, discard)) => {
                let mut parts = vec![el(ID_BLOCK, &Self::block_body(b, rel, false))];
                if let Some(d) = duration {
                    parts.push(el_uint(ID_BLOCK_DURATION, self.ticks(d) as u64));
                }
                if !b.keyframe {
                    parts.push(el_int(ID_REFERENCE_BLOCK, -1));
                }
                if discard != 0 {
                    parts.push(el_int(ID_DISCARD_PADDING, discard * 1000));
                }
                el(ID_BLOCK_GROUP, &cat(&parts))
            }
        }
    }

    /// The file.
    pub fn finish(self) -> Vec<u8> {
        let header = el(
            ID_EBML,
            &cat(&[
                el_uint(0x4286, 1),
                el_uint(0x42F7, 1),
                el_uint(0x42F2, 4),
                el_uint(0x42F3, 8),
                el(0x4282, b"webm"),
                el_uint(0x4287, 4),
                el_uint(0x4285, 2),
            ]),
        );
        let has_video = self.tracks.iter().any(|t| t.kind == TrackKind::Video);
        // Clusters: (ts, blocks), and the cue (time, track) of each.
        let mut clusters: Vec<WCluster> = Vec::new();
        for b in &self.blocks {
            let t = self.ticks(b.pts_us);
            let video_key = b.keyframe && self.is_video(b.track);
            let start_new = match clusters.last() {
                None => true,
                Some((ts, data, _)) => {
                    let rel = t - ts;
                    (video_key && !data.is_empty())
                        || rel * self.scale_ns as i64 >= self.cluster_ms * 1_000_000
                        || !(i64::from(i16::MIN)..=i64::from(i16::MAX)).contains(&rel)
                }
            };
            if start_new {
                clusters.push((t, Vec::new(), None));
            }
            let Some((ts, data, cue)) = clusters.last_mut() else {
                continue;
            };
            let rel = (t - *ts) as i16;
            if cue.is_none() && (video_key || (!has_video && b.keyframe)) {
                *cue = Some((t, b.track));
            }
            data.extend(self.block_element(b, rel));
        }
        let mut cluster_bytes = Vec::new();
        let mut cue_points = Vec::new();
        for (ts, data, cue) in &clusters {
            if let Some((time, track)) = cue {
                cue_points.push((*time, *track, cluster_bytes.len() as u64));
            }
            let body = cat(&[el_uint(ID_TIMESTAMP, *ts as u64), data.clone()]);
            if self.unknown_sizes {
                cluster_bytes.extend(id_bytes(ID_CLUSTER));
                cluster_bytes.extend(UNKNOWN_SIZE);
                cluster_bytes.extend(body);
            } else {
                cluster_bytes.extend(el(ID_CLUSTER, &body));
            }
        }
        let mut info = vec![
            el_uint(ID_TIMESTAMP_SCALE, self.scale_ns),
            el(0x4D80, b"rustomium testmux"),
            el(0x5741, b"rustomium testmux"),
        ];
        if self.duration {
            let end = self.blocks.iter().map(|b| b.pts_us).max().unwrap_or(0);
            info.push(el_float(ID_DURATION, self.ticks(end) as f64));
        }
        let info = el(ID_INFO, &cat(&info));
        let tracks = el(
            ID_TRACKS,
            &cat(&self
                .tracks
                .iter()
                .map(Self::track_entry)
                .collect::<Vec<_>>()),
        );
        let seek_head = |positions: &[(u32, u64)]| {
            el(
                ID_SEEK_HEAD,
                &cat(&positions
                    .iter()
                    .map(|&(id, pos)| {
                        el(
                            ID_SEEK,
                            &cat(&[
                                el(ID_SEEK_ID, &id_bytes(id)),
                                el_uint8(ID_SEEK_POSITION, pos),
                            ]),
                        )
                    })
                    .collect::<Vec<_>>()),
            )
        };
        let mut ids = vec![ID_INFO, ID_TRACKS];
        if self.cues {
            ids.push(ID_CUES);
        }
        let sh_len = if self.seek_head {
            seek_head(&ids.iter().map(|&i| (i, 0)).collect::<Vec<_>>()).len() as u64
        } else {
            0
        };
        let info_pos = sh_len;
        let tracks_pos = info_pos + info.len() as u64;
        let clusters_pos = tracks_pos + tracks.len() as u64;
        let cues_pos = clusters_pos + cluster_bytes.len() as u64;
        let cues = if self.cues {
            el(
                ID_CUES,
                &cat(&cue_points
                    .iter()
                    .map(|&(time, track, pos)| {
                        el(
                            ID_CUE_POINT,
                            &cat(&[
                                el_uint(ID_CUE_TIME, time as u64),
                                el(
                                    ID_CUE_TRACK_POSITIONS,
                                    &cat(&[
                                        el_uint(ID_CUE_TRACK, track),
                                        el_uint(ID_CUE_CLUSTER_POSITION, clusters_pos + pos),
                                    ]),
                                ),
                            ]),
                        )
                    })
                    .collect::<Vec<_>>()),
            )
        } else {
            Vec::new()
        };
        let mut segment = Vec::new();
        if self.seek_head {
            let positions = [
                (ID_INFO, info_pos),
                (ID_TRACKS, tracks_pos),
                (ID_CUES, cues_pos),
            ];
            segment.extend(seek_head(&positions[..ids.len()]));
        }
        segment.extend(info);
        segment.extend(tracks);
        segment.extend(cluster_bytes);
        segment.extend(cues);
        let mut out = header;
        if self.unknown_sizes {
            out.extend(id_bytes(ID_SEGMENT));
            out.extend(UNKNOWN_SIZE);
            out.extend(segment);
        } else {
            out.extend(el(ID_SEGMENT, &segment));
        }
        out
    }
}

// ---------------------------------------------------------------------------
// MP4 writing.

pub(crate) fn mp4_box(kind: &[u8; 4], payload: &[u8]) -> Vec<u8> {
    let mut out = ((payload.len() + 8) as u32).to_be_bytes().to_vec();
    out.extend_from_slice(kind);
    out.extend_from_slice(payload);
    out
}

pub(crate) fn full_box(kind: &[u8; 4], version: u8, flags: u32, payload: &[u8]) -> Vec<u8> {
    let mut p = vec![version];
    p.extend_from_slice(&flags.to_be_bytes()[1..]);
    p.extend_from_slice(payload);
    mp4_box(kind, &p)
}

fn be32(v: u32) -> [u8; 4] {
    v.to_be_bytes()
}

/// Converts an RFC 7845 `OpusHead` to an MP4 `dOps` payload.
pub fn opus_head_to_dops(head: &[u8]) -> Vec<u8> {
    if head.len() < 19 {
        return Vec::new();
    }
    let mut d = vec![0, head[9]];
    d.extend_from_slice(&u16::from_le_bytes([head[10], head[11]]).to_be_bytes());
    d.extend_from_slice(
        &u32::from_le_bytes([head[12], head[13], head[14], head[15]]).to_be_bytes(),
    );
    d.extend_from_slice(&u16::from_le_bytes([head[16], head[17]]).to_be_bytes());
    d.extend_from_slice(&head[18..]);
    d
}

/// A minimal RFC 7845 `OpusHead` (channel mapping family 0 for 1–2
/// channels, 1 otherwise with the Vorbis order).
pub fn opus_head(channels: u8, pre_skip: u16) -> Vec<u8> {
    let mut h = b"OpusHead".to_vec();
    h.push(1);
    h.push(channels);
    h.extend_from_slice(&pre_skip.to_le_bytes());
    h.extend_from_slice(&48_000u32.to_le_bytes());
    h.extend_from_slice(&0u16.to_le_bytes());
    if channels <= 2 {
        h.push(0);
    } else {
        let coupled = channels / 2;
        h.push(1);
        h.push(channels - coupled);
        h.push(coupled);
        h.extend(0..channels);
    }
    h
}

#[derive(Debug, Clone)]
struct WSample {
    track: usize,
    dts: i64,
    cts: i32,
    sync: bool,
    data: Vec<u8>,
}

/// An `esds` box: ES_Descriptor with a DecoderConfigDescriptor of object
/// type `oti` and, if not empty, `specific` as DecoderSpecificInfo.
pub fn esds(oti: u8, specific: &[u8]) -> Vec<u8> {
    let mut dsi = Vec::new();
    if !specific.is_empty() {
        dsi.push(0x05);
        dsi.push(specific.len() as u8);
        dsi.extend_from_slice(specific);
    }
    let mut dcd = vec![0x04, (13 + dsi.len()) as u8, oti, 0x15, 0, 0, 0];
    dcd.extend_from_slice(&[0; 8]);
    dcd.extend_from_slice(&dsi);
    let mut es = vec![0x03, (3 + dcd.len()) as u8, 0, 1, 0];
    es.extend_from_slice(&dcd);
    full_box(b"esds", 0, 0, &es)
}

/// A non-fragmented MP4 writer. Consecutive samples of a track form a
/// chunk; times are in `timescale` ticks (all tracks share it).
#[derive(Debug, Clone)]
pub struct Mp4Writer {
    tracks: Vec<TrackInfo>,
    timescale: u32,
    samples: Vec<WSample>,
    edits: Vec<(u64, u64, i64)>,
    /// Put `moov` after `mdat` (a file not prepared for streaming).
    pub moov_at_end: bool,
    /// Write 64-bit chunk offsets (`co64`).
    pub co64: bool,
    /// Add an `mvex` box (with no samples, an unsupported fragmented file).
    pub mvex: bool,
}

impl Mp4Writer {
    /// A writer for `tracks` with media timescale `timescale`.
    pub fn new(tracks: &[TrackInfo], timescale: u32) -> Self {
        Mp4Writer {
            tracks: tracks.to_vec(),
            timescale: timescale.max(1),
            samples: Vec::new(),
            edits: Vec::new(),
            moov_at_end: false,
            co64: false,
            mvex: false,
        }
    }

    fn index(&self, track: u64) -> usize {
        self.tracks.iter().position(|t| t.id == track).unwrap_or(0)
    }

    /// Adds a sample with dts = pts.
    pub fn push(&mut self, track: u64, pts_us: i64, keyframe: bool, data: &[u8]) {
        let dts = (i128::from(pts_us) * i128::from(self.timescale) / 1_000_000) as i64;
        self.push_sample(track, dts, 0, keyframe, data);
    }

    /// Adds a sample with an explicit decode time and composition offset
    /// (ticks). Decode times must not decrease per track.
    pub fn push_sample(
        &mut self,
        track: u64,
        dts: i64,
        cts_offset: i32,
        keyframe: bool,
        data: &[u8],
    ) {
        self.samples.push(WSample {
            track: self.index(track),
            dts,
            cts: cts_offset,
            sync: keyframe,
            data: data.to_vec(),
        });
    }

    /// An edit list for `track`: a leading empty edit of `empty_us`, then
    /// the media from `media_time` ticks.
    pub fn edit_list(&mut self, track: u64, empty_us: u64, media_time: i64) {
        self.edits.push((track, empty_us, media_time));
    }

    fn sample_entry(t: &TrackInfo) -> Vec<u8> {
        let kind: [u8; 4] = match &t.codec {
            TrackCodec::Video(VideoCodec::Vp8) => *b"vp08",
            TrackCodec::Video(VideoCodec::Vp9) => *b"vp09",
            TrackCodec::Video(VideoCodec::Av1) => *b"av01",
            TrackCodec::Video(VideoCodec::H264) => *b"avc1",
            TrackCodec::Video(VideoCodec::Hevc) => *b"hvc1",
            TrackCodec::Opus => *b"Opus",
            TrackCodec::Vorbis => *b"vorb",
            TrackCodec::Aac | TrackCodec::Mp3 => *b"mp4a",
            TrackCodec::Unsupported(s) => {
                let mut k = *b"    ";
                for (d, s) in k.iter_mut().zip(s.bytes()) {
                    *d = s;
                }
                k
            }
        };
        let mut p = vec![0u8; 6];
        p.extend_from_slice(&1u16.to_be_bytes());
        match t.kind {
            TrackKind::Video => {
                p.extend_from_slice(&[0; 16]);
                p.extend_from_slice(&(t.width as u16).to_be_bytes());
                p.extend_from_slice(&(t.height as u16).to_be_bytes());
                p.extend_from_slice(&be32(0x0048_0000));
                p.extend_from_slice(&be32(0x0048_0000));
                p.extend_from_slice(&[0; 4]);
                p.extend_from_slice(&1u16.to_be_bytes());
                p.extend_from_slice(&[0; 32]);
                p.extend_from_slice(&0x18u16.to_be_bytes());
                p.extend_from_slice(&(-1i16).to_be_bytes());
                let (pr, tr, m) = color_cicp(&t.color);
                let full = t.color.range == ColorRange::Full;
                match &t.codec {
                    TrackCodec::Video(VideoCodec::Av1) => {
                        p.extend(mp4_box(b"av1C", &t.codec_private))
                    }
                    TrackCodec::Video(VideoCodec::H264) => {
                        p.extend(mp4_box(b"avcC", &t.codec_private))
                    }
                    TrackCodec::Video(VideoCodec::Hevc) => {
                        p.extend(mp4_box(b"hvcC", &t.codec_private))
                    }
                    TrackCodec::Video(_) if !t.codec_private.is_empty() => {
                        p.extend(mp4_box(b"vpcC", &t.codec_private));
                    }
                    TrackCodec::Video(_) => {
                        // vpcC v1: profile 0, level 10, 8-bit 4:2:0.
                        p.extend(full_box(
                            b"vpcC",
                            1,
                            0,
                            &[0, 10, 0x80 | 0x02 | u8::from(full), pr, tr, m, 0, 0],
                        ));
                    }
                    _ => {}
                }
                if t.color != ColorInfo::default() {
                    let mut c = b"nclx".to_vec();
                    for v in [pr, tr, m] {
                        c.extend_from_slice(&u16::from(v).to_be_bytes());
                    }
                    c.push(if full { 0x80 } else { 0 });
                    p.extend(mp4_box(b"colr", &c));
                }
                if t.display_width != t.width && t.width > 0 {
                    let mut c = be32(t.display_width).to_vec();
                    c.extend_from_slice(&be32(t.width));
                    p.extend(mp4_box(b"pasp", &c));
                }
            }
            TrackKind::Audio => {
                p.extend_from_slice(&[0; 8]);
                p.extend_from_slice(&(t.channels as u16).to_be_bytes());
                p.extend_from_slice(&16u16.to_be_bytes());
                p.extend_from_slice(&[0; 4]);
                p.extend_from_slice(&be32(t.sample_rate << 16));
                match t.codec {
                    TrackCodec::Opus => {
                        p.extend(mp4_box(b"dOps", &opus_head_to_dops(&t.codec_private)));
                    }
                    TrackCodec::Aac => p.extend(esds(0x40, &t.codec_private)),
                    TrackCodec::Mp3 => p.extend(esds(0x6B, &[])),
                    _ => {}
                }
            }
            TrackKind::Other => {}
        }
        mp4_box(&kind, &p)
    }

    /// Run-length entries `(count, value)`.
    fn runs<T: PartialEq + Copy>(values: impl Iterator<Item = T>) -> Vec<(u32, T)> {
        let mut out: Vec<(u32, T)> = Vec::new();
        for v in values {
            match out.last_mut() {
                Some((n, last)) if *last == v => *n += 1,
                _ => out.push((1, v)),
            }
        }
        out
    }

    fn trak(&self, ti: usize, offsets: &[u64]) -> (Vec<u8>, i64) {
        let t = &self.tracks[ti];
        let idx: Vec<usize> = (0..self.samples.len())
            .filter(|&i| self.samples[i].track == ti)
            .collect();
        let samples: Vec<&WSample> = idx.iter().map(|&i| &self.samples[i]).collect();
        // Durations: to the next sample; the last repeats the previous.
        let mut deltas: Vec<u32> = samples
            .windows(2)
            .map(|w| (w[1].dts - w[0].dts) as u32)
            .collect();
        deltas.push(deltas.last().copied().unwrap_or(0));
        let duration =
            samples.last().map_or(0, |s| s.dts) + i64::from(*deltas.last().unwrap_or(&0));
        let mut stbl = vec![full_box(
            b"stsd",
            0,
            0,
            &cat(&[be32(1).to_vec(), Self::sample_entry(t)]),
        )];
        let stts = Self::runs(deltas.iter().copied());
        let mut p = be32(stts.len() as u32).to_vec();
        for (n, d) in stts {
            p.extend_from_slice(&be32(n));
            p.extend_from_slice(&be32(d));
        }
        stbl.push(full_box(b"stts", 0, 0, &p));
        if samples.iter().any(|s| s.cts != 0) {
            let v = u8::from(samples.iter().any(|s| s.cts < 0));
            let ctts = Self::runs(samples.iter().map(|s| s.cts));
            let mut p = be32(ctts.len() as u32).to_vec();
            for (n, c) in ctts {
                p.extend_from_slice(&be32(n));
                p.extend_from_slice(&c.to_be_bytes());
            }
            stbl.push(full_box(b"ctts", v, 0, &p));
        }
        // Chunks: runs of consecutive samples of this track.
        let mut chunks: Vec<(u64, u32)> = Vec::new();
        for (k, &i) in idx.iter().enumerate() {
            if k > 0 && idx[k - 1] + 1 == i {
                if let Some(c) = chunks.last_mut() {
                    c.1 += 1;
                }
            } else {
                chunks.push((offsets[i], 1));
            }
        }
        let mut stsc = Vec::new();
        for (ci, &(_, n)) in chunks.iter().enumerate() {
            if stsc.last().is_none_or(|&(_, last)| last != n) {
                stsc.push((ci as u32 + 1, n));
            }
        }
        let mut p = be32(stsc.len() as u32).to_vec();
        for (first, n) in stsc {
            p.extend_from_slice(&be32(first));
            p.extend_from_slice(&be32(n));
            p.extend_from_slice(&be32(1));
        }
        stbl.push(full_box(b"stsc", 0, 0, &p));
        let sizes: Vec<u32> = samples.iter().map(|s| s.data.len() as u32).collect();
        let mut p = Vec::new();
        if sizes.windows(2).all(|w| w[0] == w[1]) && !sizes.is_empty() {
            p.extend_from_slice(&be32(sizes[0]));
            p.extend_from_slice(&be32(sizes.len() as u32));
        } else {
            p.extend_from_slice(&be32(0));
            p.extend_from_slice(&be32(sizes.len() as u32));
            for s in &sizes {
                p.extend_from_slice(&be32(*s));
            }
        }
        stbl.push(full_box(b"stsz", 0, 0, &p));
        let mut p = be32(chunks.len() as u32).to_vec();
        for (o, _) in &chunks {
            if self.co64 {
                p.extend_from_slice(&o.to_be_bytes());
            } else {
                p.extend_from_slice(&be32(*o as u32));
            }
        }
        stbl.push(full_box(
            if self.co64 { b"co64" } else { b"stco" },
            0,
            0,
            &p,
        ));
        if samples.iter().any(|s| !s.sync) {
            let sync: Vec<u32> = (0..samples.len())
                .filter(|&k| samples[k].sync)
                .map(|k| k as u32 + 1)
                .collect();
            let mut p = be32(sync.len() as u32).to_vec();
            for n in sync {
                p.extend_from_slice(&be32(n));
            }
            stbl.push(full_box(b"stss", 0, 0, &p));
        }
        let (handler, media_header) = match t.kind {
            TrackKind::Video => (b"vide", full_box(b"vmhd", 0, 1, &[0; 8])),
            TrackKind::Audio => (b"soun", full_box(b"smhd", 0, 0, &[0; 4])),
            TrackKind::Other => (b"text", full_box(b"nmhd", 0, 0, &[])),
        };
        let dinf = mp4_box(
            b"dinf",
            &full_box(
                b"dref",
                0,
                0,
                &cat(&[be32(1).to_vec(), full_box(b"url ", 0, 1, &[])]),
            ),
        );
        let minf = mp4_box(
            b"minf",
            &cat(&[media_header, dinf, mp4_box(b"stbl", &cat(&stbl))]),
        );
        let mut mdhd = vec![0u8; 8];
        mdhd.extend_from_slice(&be32(self.timescale));
        mdhd.extend_from_slice(&be32(duration as u32));
        mdhd.extend_from_slice(&[0x55, 0xC4, 0, 0]);
        let mut hdlr = vec![0u8; 4];
        hdlr.extend_from_slice(handler);
        hdlr.extend_from_slice(&[0; 12]);
        hdlr.extend_from_slice(b"testmux\0");
        let mdia = mp4_box(
            b"mdia",
            &cat(&[
                full_box(b"mdhd", 0, 0, &mdhd),
                full_box(b"hdlr", 0, 0, &hdlr),
                minf,
            ]),
        );
        let duration_ms = duration * 1000 / i64::from(self.timescale);
        let mut tkhd = vec![0u8; 8];
        tkhd.extend_from_slice(&be32(t.id as u32));
        tkhd.extend_from_slice(&[0; 4]);
        tkhd.extend_from_slice(&be32(duration_ms as u32));
        tkhd.extend_from_slice(&[0; 16]);
        for v in [0x0001_0000u32, 0, 0, 0, 0x0001_0000, 0, 0, 0, 0x4000_0000] {
            tkhd.extend_from_slice(&be32(v));
        }
        tkhd.extend_from_slice(&be32(t.display_width << 16));
        tkhd.extend_from_slice(&be32(t.display_height << 16));
        let mut parts = vec![full_box(b"tkhd", 0, 3, &tkhd)];
        if let Some(&(_, empty_us, media_time)) = self.edits.iter().find(|e| e.0 == t.id) {
            let mut entries = Vec::new();
            if empty_us > 0 {
                entries.push(((empty_us / 1000) as u32, -1i32));
            }
            entries.push((duration_ms as u32, media_time as i32));
            let mut p = be32(entries.len() as u32).to_vec();
            for (d, m) in entries {
                p.extend_from_slice(&be32(d));
                p.extend_from_slice(&m.to_be_bytes());
                p.extend_from_slice(&be32(0x0001_0000));
            }
            parts.push(mp4_box(b"edts", &full_box(b"elst", 0, 0, &p)));
        }
        parts.push(mdia);
        (mp4_box(b"trak", &cat(&parts)), duration_ms)
    }

    fn moov(&self, offsets: &[u64]) -> Vec<u8> {
        let mut traks = Vec::new();
        let mut duration_ms = 0;
        for ti in 0..self.tracks.len() {
            let (trak, d) = self.trak(ti, offsets);
            traks.push(trak);
            duration_ms = duration_ms.max(d);
        }
        let mut mvhd = vec![0u8; 8];
        mvhd.extend_from_slice(&be32(1000));
        mvhd.extend_from_slice(&be32(duration_ms as u32));
        mvhd.extend_from_slice(&be32(0x0001_0000));
        mvhd.extend_from_slice(&[1, 0]);
        mvhd.extend_from_slice(&[0; 10]);
        for v in [0x0001_0000u32, 0, 0, 0, 0x0001_0000, 0, 0, 0, 0x4000_0000] {
            mvhd.extend_from_slice(&be32(v));
        }
        mvhd.extend_from_slice(&[0; 24]);
        mvhd.extend_from_slice(&be32(self.tracks.len() as u32 + 1));
        let mut parts = vec![full_box(b"mvhd", 0, 0, &mvhd)];
        parts.extend(traks);
        if self.mvex {
            let trex: Vec<u8> = self
                .tracks
                .iter()
                .flat_map(|t| {
                    let mut p = be32(t.id as u32).to_vec();
                    p.extend_from_slice(&[0, 0, 0, 1]);
                    p.extend_from_slice(&[0; 12]);
                    full_box(b"trex", 0, 0, &p)
                })
                .collect();
            parts.push(mp4_box(b"mvex", &trex));
        }
        mp4_box(b"moov", &cat(&parts))
    }

    /// The file: `ftyp`, then `moov` and `mdat` in the chosen order.
    pub fn finish(self) -> Vec<u8> {
        let ftyp = mp4_box(b"ftyp", b"isom\0\0\x02\0isomiso2mp41");
        let mut mdat_payload = Vec::new();
        let mut rel = Vec::new();
        for s in &self.samples {
            rel.push(mdat_payload.len() as u64);
            mdat_payload.extend_from_slice(&s.data);
        }
        let mdat = mp4_box(b"mdat", &mdat_payload);
        let base = if self.moov_at_end {
            ftyp.len() as u64 + 8
        } else {
            // The moov's size does not depend on the offsets' values.
            let probe = self.moov(&rel);
            (ftyp.len() + probe.len()) as u64 + 8
        };
        let offsets: Vec<u64> = rel.iter().map(|r| r + base).collect();
        let moov = self.moov(&offsets);
        if self.moov_at_end {
            cat(&[ftyp, mdat, moov])
        } else {
            cat(&[ftyp, moov, mdat])
        }
    }
}

impl Mp4Writer {
    /// A fragmented MP4 for MSE: the initialization segment (`ftyp` and a
    /// `moov` with `mvex` and empty sample tables) and media segments
    /// (`moof` + `mdat`), a new one whenever a sample's decode time reaches
    /// the next multiple of `segment_us` (at a video keyframe if there is
    /// a video track). Each segment has one `traf` per track with a `tfdt`
    /// and a `trun` listing every sample's duration, size, flags and
    /// composition offset; data offsets are from the `moof`
    /// (`default-base-is-moof`).
    pub fn finish_fragmented(self, segment_us: i64) -> (Vec<u8>, Vec<Vec<u8>>) {
        let ftyp = mp4_box(b"ftyp", b"iso6\0\0\0\0iso6mp41");
        let mut init = self.clone();
        init.samples.clear();
        init.mvex = true;
        let init = cat(&[ftyp, init.moov(&[])]);
        let has_video = self.tracks.iter().any(|t| t.kind == TrackKind::Video);
        // Per-sample durations: to the track's next sample (the last
        // repeats the previous one).
        let mut durations = vec![0u32; self.samples.len()];
        for ti in 0..self.tracks.len() {
            let idx: Vec<usize> = (0..self.samples.len())
                .filter(|&i| self.samples[i].track == ti)
                .collect();
            for w in idx.windows(2) {
                durations[w[0]] = (self.samples[w[1]].dts - self.samples[w[0]].dts) as u32;
            }
            if let Some(&last) = idx.last() {
                durations[last] = if idx.len() > 1 {
                    durations[idx[idx.len() - 2]]
                } else {
                    self.timescale / 30
                };
            }
        }
        let seg_ticks =
            (i128::from(segment_us.max(1)) * i128::from(self.timescale) / 1_000_000) as i64;
        let mut groups: Vec<Vec<usize>> = Vec::new();
        let mut next_cut = seg_ticks;
        for (i, s) in self.samples.iter().enumerate() {
            let at_key = !has_video || (s.sync && self.tracks[s.track].kind == TrackKind::Video);
            if groups.is_empty() || (s.dts >= next_cut && at_key) {
                if !groups.is_empty() {
                    while next_cut <= s.dts {
                        next_cut += seg_ticks.max(1);
                    }
                }
                groups.push(Vec::new());
            }
            if let Some(g) = groups.last_mut() {
                g.push(i);
            }
        }
        let mut segments = Vec::new();
        for (seq, group) in groups.iter().enumerate() {
            let build = |data_start: u64| -> Vec<u8> {
                let mut trafs = Vec::new();
                let mut offset = data_start;
                for (ti, t) in self.tracks.iter().enumerate() {
                    let mine: Vec<usize> = group
                        .iter()
                        .copied()
                        .filter(|&i| self.samples[i].track == ti)
                        .collect();
                    let Some(&first) = mine.first() else { continue };
                    let tfhd = full_box(b"tfhd", 0, 0x2_0000, &be32(t.id as u32));
                    let tfdt = full_box(
                        b"tfdt",
                        1,
                        0,
                        &(self.samples[first].dts as u64).to_be_bytes(),
                    );
                    let mut p = be32(mine.len() as u32).to_vec();
                    p.extend_from_slice(&be32(offset as u32));
                    for &i in &mine {
                        let s = &self.samples[i];
                        p.extend_from_slice(&be32(durations[i]));
                        p.extend_from_slice(&be32(s.data.len() as u32));
                        p.extend_from_slice(&be32(if s.sync { 0x0200_0000 } else { 0x0101_0000 }));
                        p.extend_from_slice(&s.cts.to_be_bytes());
                        offset += s.data.len() as u64;
                    }
                    let trun = full_box(b"trun", 1, 0x1 | 0x100 | 0x200 | 0x400 | 0x800, &p);
                    trafs.push(mp4_box(b"traf", &cat(&[tfhd, tfdt, trun])));
                }
                let mfhd = full_box(b"mfhd", 0, 0, &be32(seq as u32 + 1));
                let mut parts = vec![mfhd];
                parts.extend(trafs);
                mp4_box(b"moof", &cat(&parts))
            };
            // Data offsets do not change the moof's size.
            let probe = build(0);
            let moof = build(probe.len() as u64 + 8);
            // Sample data in traf order (track by track).
            let mut payload = Vec::new();
            for ti in 0..self.tracks.len() {
                for &i in group.iter().filter(|&&i| self.samples[i].track == ti) {
                    payload.extend_from_slice(&self.samples[i].data);
                }
            }
            segments.push(cat(&[moof, mp4_box(b"mdat", &payload)]));
        }
        (init, segments)
    }
}

/// Splits a WebM file (as [`WebmWriter::finish`] writes it, known sizes)
/// into the MSE initialization segment (everything before the first
/// `Cluster`) and its `Cluster`s (Cues and other level-1 elements after the
/// clusters are dropped).
pub fn split_webm(file: &[u8]) -> (Vec<u8>, Vec<Vec<u8>>) {
    use super::ebml::element_header;
    let mut pos = 0;
    let mut init_end = None;
    let mut clusters = Vec::new();
    // EBML header.
    if let Ok(Some(h)) = element_header(file) {
        pos = h.header_len + h.size.unwrap_or(0) as usize;
    }
    // Segment header: step into it.
    if let Ok(Some(h)) = element_header(&file[pos..]) {
        pos += h.header_len;
    }
    while pos < file.len() {
        let Ok(Some(h)) = element_header(&file[pos..]) else {
            break;
        };
        let len = h.header_len + h.size.unwrap_or(0) as usize;
        if h.id == ID_CLUSTER {
            init_end.get_or_insert(pos);
            clusters.push(file[pos..pos + len].to_vec());
        }
        pos += len;
    }
    let init = file[..init_end.unwrap_or(file.len())].to_vec();
    (init, clusters)
}

/// A source that fails one read with `io::ErrorKind::Interrupted` (as the
/// player's `NetSource` does when a seek interrupts it), after
/// `after_reads` successful reads.
#[derive(Debug)]
pub struct InterruptOnce {
    inner: std::io::Cursor<Vec<u8>>,
    countdown: Option<usize>,
}

impl InterruptOnce {
    /// Serves `data`, failing read number `after_reads` (0-based).
    pub fn new(data: Vec<u8>, after_reads: usize) -> Self {
        InterruptOnce {
            inner: std::io::Cursor::new(data),
            countdown: Some(after_reads),
        }
    }

    /// Whether the failure happened already.
    pub fn fired(&self) -> bool {
        self.countdown.is_none()
    }
}

impl std::io::Read for InterruptOnce {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        match &mut self.countdown {
            Some(0) => {
                self.countdown = None;
                return Err(std::io::Error::new(
                    std::io::ErrorKind::Interrupted,
                    crate::decode::INTERRUPTED,
                ));
            }
            Some(n) => *n -= 1,
            None => {}
        }
        self.inner.read(buf)
    }
}

impl std::io::Seek for InterruptOnce {
    fn seek(&mut self, to: std::io::SeekFrom) -> std::io::Result<u64> {
        self.inner.seek(to)
    }
}
