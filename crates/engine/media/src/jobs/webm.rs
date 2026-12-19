//! A live WebM (Matroska) writer for `MediaRecorder`: the header first,
//! then clusters as they close, so the bytes can be handed out in chunks
//! while recording (the segment has an unknown size, as live WebM does;
//! no cues).

use crate::demux::ebml::ID_EBML;
use crate::demux::testmux::{UNKNOWN_SIZE, cat, el, el_float, el_uint, id_bytes, size_vint};
use crate::demux::webm::*;

/// A track of the file.
#[derive(Debug, Clone, PartialEq)]
pub enum WebmTrack {
    /// A video track.
    Video {
        /// `V_VP8`, `V_VP9`, ...
        codec_id: &'static str,
        /// Width in pixels.
        width: u32,
        /// Height in pixels.
        height: u32,
    },
    /// An audio track.
    Audio {
        /// `A_OPUS`, `A_PCM/FLOAT/IEEE`, ...
        codec_id: &'static str,
        /// The codec private data (`OpusHead`).
        private: Vec<u8>,
        /// Sample rate.
        rate: u32,
        /// Channels.
        channels: u32,
        /// Bits per sample (PCM).
        bit_depth: Option<u32>,
        /// Codec delay (ns).
        delay_ns: u64,
    },
}

/// Clusters are cut at a video key frame, and at least this often (ms).
const MAX_CLUSTER_MS: i64 = 5_000;
/// Clusters are cut when they grow past this many bytes.
const MAX_CLUSTER_BYTES: usize = 4 << 20;

/// The writer.
#[derive(Debug)]
pub struct LiveWebm {
    header: Option<Vec<u8>>,
    has_video: bool,
    /// The open cluster: its time (ms) and blocks.
    cluster: Option<(i64, Vec<u8>)>,
    /// Bytes ready to hand out, and the time of their first block.
    out: Vec<u8>,
    out_time: Option<i64>,
    last_ms: i64,
}

impl LiveWebm {
    /// A file with `tracks` (numbered from 1 in order); `matroska`: the
    /// Matroska doc type, else WebM.
    pub fn new(tracks: &[WebmTrack], matroska: bool) -> LiveWebm {
        let doc_type: &[u8] = if matroska { b"matroska" } else { b"webm" };
        let ebml = el(
            ID_EBML,
            &cat(&[
                el_uint(0x4286, 1),
                el_uint(0x42F7, 1),
                el_uint(0x42F2, 4),
                el_uint(0x42F3, 8),
                el(0x4282, doc_type),
                el_uint(0x4287, 4),
                el_uint(0x4285, 2),
            ]),
        );
        let info = el(
            ID_INFO,
            &cat(&[
                el_uint(ID_TIMESTAMP_SCALE, 1_000_000),
                el(0x4D80, b"rustomium"),
                el(0x5741, b"rustomium"),
            ]),
        );
        let entries: Vec<Vec<u8>> = tracks
            .iter()
            .enumerate()
            .map(|(i, t)| track_entry(i as u64 + 1, t))
            .collect();
        let mut header = ebml;
        header.extend(id_bytes(ID_SEGMENT));
        header.extend_from_slice(&UNKNOWN_SIZE);
        header.extend(info);
        header.extend(el(ID_TRACKS, &entries.concat()));
        LiveWebm {
            header: Some(header),
            has_video: tracks.iter().any(|t| matches!(t, WebmTrack::Video { .. })),
            cluster: None,
            out: Vec::new(),
            out_time: None,
            last_ms: 0,
        }
    }

    /// Whether a frame (or the header) was written.
    pub fn started(&self) -> bool {
        self.header.is_none()
    }

    fn take_header(&mut self) {
        if let Some(h) = self.header.take() {
            self.out.extend(h);
        }
    }

    /// Adds a frame of track `track` (1-based) at `ms`.
    pub fn push(&mut self, track: u64, ms: i64, keyframe: bool, data: &[u8]) {
        self.take_header();
        let ms = ms.max(0);
        self.last_ms = self.last_ms.max(ms);
        let cut = match &self.cluster {
            None => false,
            Some((start, blocks)) => {
                let video_key = self.has_video && keyframe && track_is_video(track, self);
                (video_key && !blocks.is_empty())
                    || ms - start >= MAX_CLUSTER_MS
                    || ms < *start
                    || blocks.len() >= MAX_CLUSTER_BYTES
            }
        };
        if cut {
            self.close_cluster();
        }
        let (start, blocks) = self.cluster.get_or_insert_with(|| (ms, Vec::new()));
        let rel = (ms - *start).clamp(0, i64::from(i16::MAX)) as i16;
        let mut body = size_vint_track(track);
        body.extend_from_slice(&rel.to_be_bytes());
        body.push(if keyframe { 0x80 } else { 0 });
        body.extend_from_slice(data);
        blocks.extend(el(ID_SIMPLE_BLOCK, &body));
        if self.out_time.is_none() {
            self.out_time = Some(ms);
        }
    }

    fn close_cluster(&mut self) {
        if let Some((start, blocks)) = self.cluster.take() {
            let mut payload = el_uint(ID_TIMESTAMP, start as u64);
            payload.extend(blocks);
            self.out.extend(el(ID_CLUSTER, &payload));
        }
    }

    /// The bytes written since the last call (the open cluster closes)
    /// and the time of their first frame (ms; the last frame's time when
    /// they hold no frame). The header comes with the first frame, or
    /// with the `last` data of a recording without frames.
    pub fn take(&mut self, last: bool) -> (Vec<u8>, i64) {
        if last {
            self.take_header();
        }
        self.close_cluster();
        let time = self.out_time.take().unwrap_or(self.last_ms);
        (std::mem::take(&mut self.out), time)
    }
}

fn track_is_video(track: u64, w: &LiveWebm) -> bool {
    // Video is always track 1 when there is one.
    w.has_video && track == 1
}

fn size_vint_track(track: u64) -> Vec<u8> {
    if track < 127 {
        vec![0x80 | track as u8]
    } else {
        size_vint(track)
    }
}

fn track_entry(number: u64, t: &WebmTrack) -> Vec<u8> {
    let mut parts = vec![el_uint(ID_TRACK_NUMBER, number), el_uint(0x73C5, number)];
    match t {
        WebmTrack::Video {
            codec_id,
            width,
            height,
        } => {
            parts.push(el_uint(ID_TRACK_TYPE, 1));
            parts.push(el(ID_CODEC_ID, codec_id.as_bytes()));
            parts.push(el(
                ID_VIDEO,
                &cat(&[
                    el_uint(ID_PIXEL_WIDTH, u64::from(*width)),
                    el_uint(ID_PIXEL_HEIGHT, u64::from(*height)),
                ]),
            ));
        }
        WebmTrack::Audio {
            codec_id,
            private,
            rate,
            channels,
            bit_depth,
            delay_ns,
        } => {
            parts.push(el_uint(ID_TRACK_TYPE, 2));
            parts.push(el(ID_CODEC_ID, codec_id.as_bytes()));
            if !private.is_empty() {
                parts.push(el(ID_CODEC_PRIVATE, private));
            }
            if *delay_ns > 0 {
                parts.push(el_uint(ID_CODEC_DELAY, *delay_ns));
                parts.push(el_uint(ID_SEEK_PRE_ROLL, 80_000_000));
            }
            let mut a = vec![
                el_float(ID_SAMPLING_FREQUENCY, f64::from(*rate)),
                el_uint(ID_CHANNELS, u64::from(*channels)),
            ];
            if let Some(b) = bit_depth {
                a.push(el_uint(0x6264, u64::from(*b)));
            }
            parts.push(el(ID_AUDIO, &cat(&a)));
        }
    }
    el(ID_TRACK_ENTRY, &cat(&parts))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn live_file_demuxes() {
        let mut w = LiveWebm::new(
            &[
                WebmTrack::Video {
                    codec_id: "V_VP8",
                    width: 64,
                    height: 48,
                },
                WebmTrack::Audio {
                    codec_id: "A_OPUS",
                    private: crate::demux::testmux::opus_head(1, 312),
                    rate: 48_000,
                    channels: 1,
                    bit_depth: None,
                    delay_ns: 6_500_000,
                },
            ],
            false,
        );
        // No data before the first frame; the header comes with it.
        let (none, _) = w.take(false);
        assert!(none.is_empty());
        w.push(1, 0, true, b"key");
        w.push(2, 0, true, b"opus");
        w.push(1, 33, false, b"delta");
        let (a, t) = w.take(false);
        assert!(a.len() > 40);
        assert_eq!(t, 0);
        w.push(1, 66, true, b"key2");
        let (b, t) = w.take(true);
        assert_eq!(t, 66);
        let file = [a, b].concat();
        let demuxed = crate::demux::open(Box::new(std::io::Cursor::new(file)));
        assert!(demuxed.is_ok());
    }
}
