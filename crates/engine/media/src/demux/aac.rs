//! AAC decoder configuration: the MP4 `esds` box (ISO/IEC 14496-1
//! `ES_Descriptor` → `DecoderConfigDescriptor` → `DecoderSpecificInfo`)
//! and the `AudioSpecificConfig` inside it (ISO/IEC 14496-3 §1.6.2.1),
//! which the OS decoders take as their setup data (Media Foundation:
//! after `HEAACWAVEINFO`'s fields in `MF_MT_USER_DATA`).

use super::DemuxError;
use super::corrupt;
use super::mp4::Bytes;

/// What an `esds` box describes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EsdsCodec {
    /// MPEG-4 or MPEG-2 AAC, with its `AudioSpecificConfig`.
    Aac(Vec<u8>),
    /// MPEG-1/2 Layer III (MP3 in MP4).
    Mp3,
    /// Something else: the object type indication.
    Other(u8),
}

/// Reads an expandable descriptor size (up to four 7-bit groups).
fn descriptor_size(b: &mut Bytes<'_>) -> Result<usize, DemuxError> {
    let mut size = 0usize;
    for _ in 0..4 {
        let byte = b.u8()?;
        size = (size << 7) | usize::from(byte & 0x7F);
        if byte & 0x80 == 0 {
            return Ok(size);
        }
    }
    Err(corrupt("descriptor size too long"))
}

/// A descriptor of `tag` at the start of `b`: its payload.
fn descriptor<'a>(b: &mut Bytes<'a>, tag: u8) -> Result<&'a [u8], DemuxError> {
    if b.u8()? != tag {
        return Err(corrupt("unexpected descriptor"));
    }
    let size = descriptor_size(b)?;
    // Some muxers write a size running past the box: take what is there.
    let size = size.min(b.rest().len());
    b.take(size)
}

/// Parses an `esds` box payload (after the box header).
pub fn parse_esds(data: &[u8]) -> Result<EsdsCodec, DemuxError> {
    let mut b = Bytes::new(data);
    b.version()?;
    let es = descriptor(&mut b, 0x03)?;
    let mut e = Bytes::new(es);
    e.skip(2)?; // ES_ID
    let flags = e.u8()?;
    if flags & 0x80 != 0 {
        e.skip(2)?; // dependsOn_ES_ID
    }
    if flags & 0x40 != 0 {
        let len = e.u8()?;
        e.skip(usize::from(len))?; // URL
    }
    if flags & 0x20 != 0 {
        e.skip(2)?; // OCR_ES_Id
    }
    let config = descriptor(&mut e, 0x04)?;
    let mut c = Bytes::new(config);
    let object_type = c.u8()?;
    // streamType/upStream (1), bufferSizeDB (3), max and average bitrate.
    c.skip(12)?;
    let specific = if c.rest().first() == Some(&0x05) {
        descriptor(&mut c, 0x05)?.to_vec()
    } else {
        Vec::new()
    };
    Ok(match object_type {
        // MPEG-4 audio, MPEG-2 AAC Main/LC/SSR.
        0x40 | 0x66..=0x68 => EsdsCodec::Aac(specific),
        // MPEG-2 (13818-3) and MPEG-1 (11172-3) audio.
        0x69 | 0x6B => EsdsCodec::Mp3,
        other => EsdsCodec::Other(other),
    })
}

/// A parsed `AudioSpecificConfig`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AudioSpecificConfig {
    /// The core audio object type (2 = AAC-LC, 1 = Main, 3 = SSR, 4 = LTP,
    /// 23 = ER AAC-LD, ...); for explicitly signalled HE-AAC, the type
    /// under SBR (normally 2).
    pub object_type: u8,
    /// The core sampling rate.
    pub sample_rate: u32,
    /// The output rate with SBR (explicit signalling), else `sample_rate`.
    pub output_rate: u32,
    /// The channel configuration (1..=7, 0 = in a program config element).
    pub channel_config: u8,
    /// Explicit SBR (HE-AAC v1) or PS (HE-AAC v2) signalling.
    pub sbr: bool,
    /// Explicit parametric stereo (HE-AAC v2).
    pub ps: bool,
}

const RATES: [u32; 13] = [
    96_000, 88_200, 64_000, 48_000, 44_100, 32_000, 24_000, 22_050, 16_000, 12_000, 11_025, 8_000,
    7_350,
];

/// MSB-first bit reader over a slice.
struct Bits<'a> {
    data: &'a [u8],
    pos: usize,
}

impl Bits<'_> {
    fn read(&mut self, n: u32) -> Result<u32, DemuxError> {
        let mut v = 0u32;
        for _ in 0..n {
            let byte = *self
                .data
                .get(self.pos / 8)
                .ok_or_else(|| corrupt("truncated AudioSpecificConfig"))?;
            let bit = (byte >> (7 - self.pos % 8)) & 1;
            v = (v << 1) | u32::from(bit);
            self.pos += 1;
        }
        Ok(v)
    }

    fn object_type(&mut self) -> Result<u8, DemuxError> {
        let t = self.read(5)?;
        let t = if t == 31 { 32 + self.read(6)? } else { t };
        Ok(t as u8)
    }

    fn rate(&mut self) -> Result<u32, DemuxError> {
        let index = self.read(4)?;
        if index == 15 {
            return self.read(24);
        }
        RATES
            .get(index as usize)
            .copied()
            .ok_or_else(|| corrupt("reserved AAC sampling frequency index"))
    }
}

impl AudioSpecificConfig {
    /// Parses the start of an `AudioSpecificConfig` (what follows the
    /// channel configuration and SBR header is left to the decoder).
    pub fn parse(data: &[u8]) -> Result<AudioSpecificConfig, DemuxError> {
        let mut b = Bits { data, pos: 0 };
        let mut object_type = b.object_type()?;
        let sample_rate = b.rate()?;
        let channel_config = b.read(4)? as u8;
        let (mut sbr, mut ps, mut output_rate) = (false, false, sample_rate);
        if object_type == 5 || object_type == 29 {
            sbr = true;
            ps = object_type == 29;
            output_rate = b.rate()?;
            object_type = b.object_type()?;
        }
        if sample_rate == 0 || output_rate == 0 {
            return Err(corrupt("AAC sampling rate 0"));
        }
        Ok(AudioSpecificConfig {
            object_type,
            sample_rate,
            output_rate,
            channel_config,
            sbr,
            ps,
        })
    }

    /// Output channels of the channel configuration (`None` for 0: given
    /// by a program config element; and for reserved values).
    pub fn channels(&self) -> Option<u32> {
        match self.channel_config {
            1..=6 => Some(u32::from(self.channel_config)),
            7 => Some(8),
            _ => None,
        }
    }
}

/// What an RFC 6381 `mp4a.OO[.A]` codec string names: `(object type
/// indication, audio object type)`; e.g. `mp4a.40.2` → `(0x40, Some(2))`
/// (AAC-LC), `mp4a.40.5` → HE-AAC, `mp4a.40.29` → HE-AAC v2, `mp4a.67` →
/// MPEG-2 AAC-LC, `mp4a.69`/`mp4a.6B`/`mp4a.40.34` → MP3.
pub fn parse_mp4a_codec(codec: &str) -> Option<(u8, Option<u8>)> {
    let lower = codec.trim().to_ascii_lowercase();
    let rest = lower.strip_prefix("mp4a.")?;
    let (oti, aot) = match rest.split_once('.') {
        Some((o, a)) => (o, Some(a)),
        None => (rest, None),
    };
    if oti.len() != 2 {
        return None;
    }
    let oti = u8::from_str_radix(oti, 16).ok()?;
    let aot = match aot {
        Some(a) if !a.is_empty() && a.len() <= 2 && a.chars().all(|c| c.is_ascii_digit()) => {
            Some(a.parse().ok()?)
        }
        Some(_) => return None,
        None => None,
    };
    Some((oti, aot))
}

/// Whether an `mp4a` codec string is an AAC profile the OS decoders play:
/// AAC-LC (also MPEG-2 LC), HE-AAC v1 and v2, and `mp4a.40` alone.
pub fn mp4a_is_aac(codec: &str) -> bool {
    matches!(
        parse_mp4a_codec(codec),
        Some((0x40, None | Some(2 | 5 | 29)) | (0x67, None))
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The esds the Media Foundation encoder writes for AAC-LC 44.1 kHz
    /// stereo (ASC 12 10).
    fn esds(asc: &[u8]) -> Vec<u8> {
        let mut dsi = vec![0x05, asc.len() as u8];
        dsi.extend_from_slice(asc);
        let mut dcd = vec![0x04, (13 + dsi.len()) as u8, 0x40, 0x15, 0, 0, 0];
        dcd.extend_from_slice(&[0, 1, 0xF4, 0, 0, 1, 0xF4, 0]);
        dcd.extend_from_slice(&dsi);
        let mut es = vec![0x03, 0x80, 0x80, 0x80, (3 + dcd.len()) as u8, 0, 1, 0];
        es.extend_from_slice(&dcd);
        let mut out = vec![0, 0, 0, 0];
        out.extend_from_slice(&es);
        out
    }

    #[test]
    fn parses_esds() {
        assert_eq!(
            parse_esds(&esds(&[0x12, 0x10])).unwrap(),
            EsdsCodec::Aac(vec![0x12, 0x10])
        );
        let mut mp3 = esds(&[]);
        mp3[14] = 0x6B;
        assert_eq!(parse_esds(&mp3).unwrap(), EsdsCodec::Mp3);
        let full = esds(&[0x12, 0x10]);
        // Cut before the end of the DecoderConfigDescriptor's fixed fields.
        for n in 0..27 {
            assert!(parse_esds(&full[..n]).is_err(), "{n}");
        }
    }

    #[test]
    fn parses_audio_specific_configs() {
        // AAC-LC, 44.1 kHz, stereo.
        let c = AudioSpecificConfig::parse(&[0x12, 0x10]).unwrap();
        assert_eq!(
            (c.object_type, c.sample_rate, c.output_rate),
            (2, 44_100, 44_100)
        );
        assert_eq!((c.channels(), c.sbr, c.ps), (Some(2), false, false));
        // HE-AAC v1 explicit: SBR, 24 kHz core → 48 kHz, stereo, LC under it.
        let c = AudioSpecificConfig::parse(&[0x2B, 0x11, 0x88, 0x00]).unwrap();
        assert_eq!(
            (c.object_type, c.sample_rate, c.output_rate),
            (2, 24_000, 48_000)
        );
        assert!(c.sbr && !c.ps);
        // HE-AAC v2 (PS): mono core.
        let c = AudioSpecificConfig::parse(&[0xEB, 0x09, 0x88, 0x00]).unwrap();
        assert!(c.sbr && c.ps);
        assert_eq!(c.channels(), Some(1));
        // Escaped explicit rate.
        let c = AudioSpecificConfig::parse(&[0x17, 0x80, 0x01, 0xF4, 0x08]).unwrap();
        assert_eq!(c.sample_rate, 1000);
        // 5.1 and 7.1.
        assert_eq!(
            AudioSpecificConfig::parse(&[0x11, 0xB0])
                .unwrap()
                .channels(),
            Some(6)
        );
        assert_eq!(
            AudioSpecificConfig::parse(&[0x11, 0xB8])
                .unwrap()
                .channels(),
            Some(8)
        );
        assert!(AudioSpecificConfig::parse(&[]).is_err());
        assert!(AudioSpecificConfig::parse(&[0x12]).is_err());
        // Reserved frequency index 13.
        assert!(AudioSpecificConfig::parse(&[0x16, 0x90]).is_err());
    }

    #[test]
    fn mp4a_codec_strings() {
        assert_eq!(parse_mp4a_codec("mp4a.40.2"), Some((0x40, Some(2))));
        assert_eq!(parse_mp4a_codec("MP4A.40.29"), Some((0x40, Some(29))));
        assert_eq!(parse_mp4a_codec("mp4a.6B"), Some((0x6B, None)));
        for yes in ["mp4a.40.2", "mp4a.40.5", "mp4a.40.29", "mp4a.40", "mp4a.67"] {
            assert!(mp4a_is_aac(yes), "{yes}");
        }
        for no in [
            "mp4a.40.34",
            "mp4a.69",
            "mp4a.6b",
            "mp4a.40.1",
            "mp4a",
            "mp4a.4",
            "mp4a.40.x",
            "ac-3",
        ] {
            assert!(!mp4a_is_aac(no), "{no}");
        }
    }
}
