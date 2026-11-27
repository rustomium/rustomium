//! H.264 (AVC) and H.265 (HEVC) decoder configuration (ISO/IEC 14496-15):
//! the `avcC`/`hvcC` records MP4 and WebM carry, and the conversion of
//! length-prefixed samples to the Annex B byte stream (start codes) that
//! the OS decoders take.
//!
//! In MP4 (and WebM `V_MPEG4/ISO/AVC`) every sample is a sequence of NAL
//! units, each preceded by its length in `nal_length_size` bytes, and the
//! parameter sets (SPS, PPS; HEVC also VPS) are in the configuration
//! record (`avc1`/`hvc1`) or in the samples themselves (`avc3`/`hev1`).
//! Media Foundation's decoders read Annex B: each NAL unit after a
//! `00 00 00 01` start code, the parameter sets in band before the first
//! key frame. [`NalConfig::to_annex_b`] does that, inserting the record's
//! parameter sets before every key frame that does not carry its own (a
//! decoder may be flushed and restarted at any key frame after a seek).
//!
//! Everything here is untrusted input: lengths are checked against the
//! bytes present and the output never grows beyond the input plus the
//! parameter sets plus 4 bytes per NAL unit.

use super::DemuxError;
use super::corrupt;

/// The Annex B start code written before each NAL unit.
const START_CODE: [u8; 4] = [0, 0, 0, 1];

/// Most parameter sets kept from one record (the format allows 31 SPS +
/// 255 PPS; real streams have one or two of each).
const MAX_PARAMETER_SETS: usize = 64;

/// The codec of a [`NalConfig`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum NalCodec {
    /// H.264 / AVC.
    H264,
    /// H.265 / HEVC.
    Hevc,
}

/// A parsed `avcC` or `hvcC` record.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NalConfig {
    /// Which codec.
    pub codec: NalCodec,
    /// H.264: `AVCProfileIndication` (66 Baseline, 77 Main, 100 High,
    /// 110 High 10, ...). HEVC: `general_profile_idc` (1 Main, 2 Main 10).
    pub profile: u8,
    /// H.264: `AVCLevelIndication` (level × 10). HEVC:
    /// `general_level_idc` (level × 30).
    pub level: u8,
    /// Bytes of each NAL unit's length prefix in samples: 1, 2 or 4.
    pub nal_length_size: u8,
    /// The parameter sets, in the record's order (HEVC: VPS, SPS, PPS),
    /// without start codes.
    pub parameter_sets: Vec<Vec<u8>>,
}

fn take<'a>(data: &'a [u8], pos: &mut usize, n: usize) -> Result<&'a [u8], DemuxError> {
    let end = pos
        .checked_add(n)
        .filter(|&e| e <= data.len())
        .ok_or_else(|| corrupt("truncated decoder configuration"))?;
    let s = &data[*pos..end];
    *pos = end;
    Ok(s)
}

fn u8_at(data: &[u8], pos: &mut usize) -> Result<u8, DemuxError> {
    Ok(take(data, pos, 1)?[0])
}

fn u16_at(data: &[u8], pos: &mut usize) -> Result<u16, DemuxError> {
    let b = take(data, pos, 2)?;
    Ok(u16::from_be_bytes([b[0], b[1]]))
}

fn length_size(minus_one: u8) -> Result<u8, DemuxError> {
    match minus_one & 3 {
        0 => Ok(1),
        1 => Ok(2),
        3 => Ok(4),
        _ => Err(corrupt("invalid NAL length size")),
    }
}

impl NalConfig {
    /// Parses an `AVCDecoderConfigurationRecord` (the `avcC` box payload,
    /// or WebM's `V_MPEG4/ISO/AVC` CodecPrivate).
    pub fn parse_avcc(data: &[u8]) -> Result<NalConfig, DemuxError> {
        let mut pos = 0;
        if u8_at(data, &mut pos)? != 1 {
            return Err(DemuxError::Unsupported("avcC version".into()));
        }
        let profile = u8_at(data, &mut pos)?;
        let _compatibility = u8_at(data, &mut pos)?;
        let level = u8_at(data, &mut pos)?;
        let nal_length_size = length_size(u8_at(data, &mut pos)?)?;
        let mut parameter_sets = Vec::new();
        let sps = u8_at(data, &mut pos)? & 0x1F;
        for _ in 0..sps {
            let len = usize::from(u16_at(data, &mut pos)?);
            let nal = take(data, &mut pos, len)?;
            if !nal.is_empty() && parameter_sets.len() < MAX_PARAMETER_SETS {
                parameter_sets.push(nal.to_vec());
            }
        }
        // Some muxers end the record after the SPS list.
        if pos < data.len() {
            let pps = u8_at(data, &mut pos)?;
            for _ in 0..pps {
                let len = usize::from(u16_at(data, &mut pos)?);
                let nal = take(data, &mut pos, len)?;
                if !nal.is_empty() && parameter_sets.len() < MAX_PARAMETER_SETS {
                    parameter_sets.push(nal.to_vec());
                }
            }
        }
        // The High-profile extension (chroma format, bit depths) follows;
        // the decoder reads those from the SPS.
        Ok(NalConfig {
            codec: NalCodec::H264,
            profile,
            level,
            nal_length_size,
            parameter_sets,
        })
    }

    /// Parses an `HEVCDecoderConfigurationRecord` (the `hvcC` box payload).
    pub fn parse_hvcc(data: &[u8]) -> Result<NalConfig, DemuxError> {
        let mut pos = 0;
        if u8_at(data, &mut pos)? != 1 {
            return Err(DemuxError::Unsupported("hvcC version".into()));
        }
        let profile = u8_at(data, &mut pos)? & 0x1F;
        // Compatibility flags (4), constraint flags (6).
        take(data, &mut pos, 10)?;
        let level = u8_at(data, &mut pos)?;
        // Segmentation, parallelism, chroma, bit depths, frame rate.
        take(data, &mut pos, 8)?;
        let nal_length_size = length_size(u8_at(data, &mut pos)?)?;
        let arrays = u8_at(data, &mut pos)?;
        let mut parameter_sets = Vec::new();
        for _ in 0..arrays {
            let _kind = u8_at(data, &mut pos)? & 0x3F;
            let count = u16_at(data, &mut pos)?;
            for _ in 0..count {
                let len = usize::from(u16_at(data, &mut pos)?);
                let nal = take(data, &mut pos, len)?;
                if !nal.is_empty() && parameter_sets.len() < MAX_PARAMETER_SETS {
                    parameter_sets.push(nal.to_vec());
                }
            }
        }
        Ok(NalConfig {
            codec: NalCodec::Hevc,
            profile,
            level,
            nal_length_size,
            parameter_sets,
        })
    }

    /// The NAL unit type of `nal` (its first header byte or two).
    fn nal_type(&self, nal: &[u8]) -> u8 {
        match (self.codec, nal.first()) {
            (NalCodec::H264, Some(b)) => b & 0x1F,
            (NalCodec::Hevc, Some(b)) => (b >> 1) & 0x3F,
            (_, None) => 0xFF,
        }
    }

    /// Whether `nal` is a sequence parameter set.
    fn is_sps(&self, nal: &[u8]) -> bool {
        let t = self.nal_type(nal);
        match self.codec {
            NalCodec::H264 => t == 7,
            NalCodec::Hevc => t == 33,
        }
    }

    /// Whether `nal` is an access unit delimiter (dropped: the decoder
    /// does not need it, and parameter sets must not precede it).
    fn is_delimiter(&self, nal: &[u8]) -> bool {
        let t = self.nal_type(nal);
        match self.codec {
            NalCodec::H264 => t == 9,
            NalCodec::Hevc => t == 35,
        }
    }

    /// Converts one length-prefixed sample to Annex B into `out`
    /// (replacing its contents). With `keyframe`, the record's parameter
    /// sets go first unless the sample has its own SPS.
    pub fn to_annex_b(
        &self,
        sample: &[u8],
        keyframe: bool,
        out: &mut Vec<u8>,
    ) -> Result<(), DemuxError> {
        out.clear();
        let n = usize::from(self.nal_length_size);
        // First pass: validate and look for in-band parameter sets.
        let mut nals = Vec::new();
        let mut pos = 0;
        while pos < sample.len() {
            let len_bytes = sample
                .get(pos..pos + n)
                .ok_or_else(|| corrupt("truncated NAL length"))?;
            let len = len_bytes
                .iter()
                .fold(0usize, |acc, &b| (acc << 8) | usize::from(b));
            pos += n;
            let end = pos
                .checked_add(len)
                .filter(|&e| e <= sample.len())
                .ok_or_else(|| corrupt("NAL unit larger than its sample"))?;
            if len > 0 {
                nals.push(&sample[pos..end]);
            }
            pos = end;
        }
        let in_band = nals.iter().any(|nal| self.is_sps(nal));
        let params: usize = self
            .parameter_sets
            .iter()
            .map(|p| p.len() + START_CODE.len())
            .sum();
        out.reserve(sample.len() + nals.len() * START_CODE.len() + params);
        if keyframe && !in_band {
            for p in &self.parameter_sets {
                out.extend_from_slice(&START_CODE);
                out.extend_from_slice(p);
            }
        }
        for nal in nals {
            if self.is_delimiter(nal) {
                continue;
            }
            out.extend_from_slice(&START_CODE);
            out.extend_from_slice(nal);
        }
        Ok(())
    }

    /// The parameter sets as an Annex B sequence header (each after a start
    /// code), as Media Foundation's `MF_MT_MPEG_SEQUENCE_HEADER` takes it.
    pub fn sequence_header(&self) -> Vec<u8> {
        let mut out = Vec::new();
        for p in &self.parameter_sets {
            out.extend_from_slice(&START_CODE);
            out.extend_from_slice(p);
        }
        out
    }
}

/// What an RFC 6381 `avc1.PPCCLL` codec string names: `(profile_idc,
/// constraint flags, level_idc)`. Also accepts the legacy decimal form
/// `avc1.PROFILE.LEVEL` (`avc1.66.30`) some sites still use. `avc3` is the
/// same with in-band parameter sets.
pub fn parse_avc_codec(codec: &str) -> Option<(u8, u8, u8)> {
    let lower = codec.trim().to_ascii_lowercase();
    let rest = lower
        .strip_prefix("avc1.")
        .or_else(|| lower.strip_prefix("avc3."))?;
    if let Some((p, l)) = rest.split_once('.') {
        let profile: u8 = p.parse().ok()?;
        let level: u8 = l.parse().ok()?;
        return Some((profile, 0, level));
    }
    if rest.len() != 6 || !rest.chars().all(|c| c.is_ascii_hexdigit()) {
        return None;
    }
    let byte = |i: usize| u8::from_str_radix(&rest[i..i + 2], 16).ok();
    Some((byte(0)?, byte(2)?, byte(4)?))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// An avcC with one SPS and one PPS, 4-byte lengths (as x264 and the
    /// Media Foundation encoder write it).
    fn avcc() -> Vec<u8> {
        let sps = [0x67, 0x64, 0x00, 0x1F, 0xAC];
        let pps = [0x68, 0xEE, 0x3C, 0x80];
        let mut r = vec![1, 0x64, 0x00, 0x1F, 0xFF, 0xE1];
        r.extend_from_slice(&(sps.len() as u16).to_be_bytes());
        r.extend_from_slice(&sps);
        r.push(1);
        r.extend_from_slice(&(pps.len() as u16).to_be_bytes());
        r.extend_from_slice(&pps);
        r
    }

    #[test]
    fn parses_avcc() {
        let c = NalConfig::parse_avcc(&avcc()).unwrap();
        assert_eq!(c.codec, NalCodec::H264);
        assert_eq!((c.profile, c.level, c.nal_length_size), (100, 31, 4));
        assert_eq!(c.parameter_sets.len(), 2);
        assert_eq!(
            c.sequence_header(),
            [
                0, 0, 0, 1, 0x67, 0x64, 0, 0x1F, 0xAC, 0, 0, 0, 1, 0x68, 0xEE, 0x3C, 0x80
            ]
        );
        // Truncated anywhere: corrupt, never a panic.
        let full = avcc();
        for n in 0..full.len() {
            if n == 13 {
                // Ends right after the SPS list: accepted.
                continue;
            }
            assert!(NalConfig::parse_avcc(&full[..n]).is_err(), "{n}");
        }
        let mut bad = full.clone();
        bad[4] = 0xFE; // length size 3
        assert!(NalConfig::parse_avcc(&bad).is_err());
        bad = full;
        bad[0] = 2;
        assert!(matches!(
            NalConfig::parse_avcc(&bad),
            Err(DemuxError::Unsupported(_))
        ));
    }

    #[test]
    fn converts_samples_to_annex_b() {
        let c = NalConfig::parse_avcc(&avcc()).unwrap();
        // AUD, IDR slice, SEI.
        let mut sample = vec![0, 0, 0, 2, 0x09, 0xF0];
        sample.extend_from_slice(&[0, 0, 0, 3, 0x65, 0x88, 0x84]);
        sample.extend_from_slice(&[0, 0, 0, 2, 0x06, 0x05]);
        let mut out = Vec::new();
        c.to_annex_b(&sample, true, &mut out).unwrap();
        let mut want = c.sequence_header();
        want.extend_from_slice(&[0, 0, 0, 1, 0x65, 0x88, 0x84, 0, 0, 0, 1, 0x06, 0x05]);
        assert_eq!(out, want);
        // Not a keyframe: no parameter sets.
        c.to_annex_b(&sample, false, &mut out).unwrap();
        assert_eq!(out, [0, 0, 0, 1, 0x65, 0x88, 0x84, 0, 0, 0, 1, 0x06, 0x05]);
        // In-band SPS (avc3): not duplicated.
        let mut inband = vec![0, 0, 0, 2, 0x67, 0x42];
        inband.extend_from_slice(&[0, 0, 0, 2, 0x65, 0x88]);
        c.to_annex_b(&inband, true, &mut out).unwrap();
        assert_eq!(out, [0, 0, 0, 1, 0x67, 0x42, 0, 0, 0, 1, 0x65, 0x88]);
        // Lengths running past the sample.
        assert!(c.to_annex_b(&[0, 0, 0, 9, 0x65], false, &mut out).is_err());
        assert!(c.to_annex_b(&[0, 0, 1], false, &mut out).is_err());
        assert!(
            c.to_annex_b(&[0xFF, 0xFF, 0xFF, 0xFF], false, &mut out)
                .is_err()
        );
        // Two-byte lengths.
        let mut two = c.clone();
        two.nal_length_size = 2;
        two.to_annex_b(&[0, 2, 0x41, 0x9A], false, &mut out)
            .unwrap();
        assert_eq!(out, [0, 0, 0, 1, 0x41, 0x9A]);
    }

    #[test]
    fn parses_hvcc() {
        let mut r = vec![1, 0x01, 0x60, 0, 0, 0, 0x90, 0, 0, 0, 0, 0, 93];
        r.extend_from_slice(&[0xF0, 0, 0xFC, 0xFD, 0xF8, 0xF8, 0, 0, 0x0F]);
        r.push(2); // arrays
        r.extend_from_slice(&[0x20, 0, 1, 0, 2, 0x40, 0x01]); // VPS
        r.extend_from_slice(&[0x21, 0, 1, 0, 2, 0x42, 0x01]); // SPS
        let c = NalConfig::parse_hvcc(&r).unwrap();
        assert_eq!((c.codec, c.profile, c.level), (NalCodec::Hevc, 1, 93));
        assert_eq!(c.nal_length_size, 4);
        assert_eq!(c.parameter_sets, [vec![0x40, 0x01], vec![0x42, 0x01]]);
        let mut out = Vec::new();
        // An IDR slice (type 19) as a keyframe gets VPS + SPS.
        c.to_annex_b(&[0, 0, 0, 2, 0x26, 0x01], true, &mut out)
            .unwrap();
        assert_eq!(
            out,
            [
                0, 0, 0, 1, 0x40, 1, 0, 0, 0, 1, 0x42, 1, 0, 0, 0, 1, 0x26, 1
            ]
        );
        for n in 0..r.len() {
            assert!(NalConfig::parse_hvcc(&r[..n]).is_err(), "{n}");
        }
    }

    #[test]
    fn avc_codec_strings() {
        assert_eq!(parse_avc_codec("avc1.42E01E"), Some((0x42, 0xE0, 0x1E)));
        assert_eq!(parse_avc_codec("avc1.64001f"), Some((100, 0, 31)));
        assert_eq!(parse_avc_codec(" AVC3.4D401E"), Some((77, 0x40, 30)));
        assert_eq!(parse_avc_codec("avc1.66.30"), Some((66, 0, 30)));
        for bad in [
            "avc1",
            "avc1.",
            "avc1.42E0",
            "avc1.42E01Z",
            "avc2.42E01E",
            "avc1.x.y",
        ] {
            assert_eq!(parse_avc_codec(bad), None, "{bad}");
        }
    }
}
