//! Web fonts (`@font-face`, requirement ENG-066): WOFF/WOFF2 decoding and
//! the face descriptors the embedder registers with
//! [`FontContext::register_web_font`](crate::FontContext::register_web_font).
//!
//! WOFF 1.0 (zlib) and WOFF 2.0 (Brotli plus the `glyf`/`loca`/`hmtx`
//! transforms) are decoded with the `wuff` crate (MIT, pure safe Rust, a
//! port of Google's reference decoder). Inputs are hostile: the declared
//! decoded size is capped before decoding, a panic inside the decoder is
//! caught, and the result must still parse as an OpenType font before it is
//! registered.

use std::fmt;

/// Largest decoded font accepted (declared `totalSfntSize`).
pub const MAX_DECODED_FONT: usize = 32 * 1024 * 1024;

/// The container format of font data, from its first bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FontFormat {
    /// WOFF 1.0 (`wOFF`).
    Woff,
    /// WOFF 2.0 (`wOF2`).
    Woff2,
    /// TrueType / OpenType (`0x00010000`, `OTTO`, `true`, `typ1`) or a
    /// collection (`ttcf`).
    Sfnt,
}

impl FontFormat {
    /// Sniffs the format of `data`.
    pub fn sniff(data: &[u8]) -> Option<FontFormat> {
        match data.get(..4)? {
            b"wOFF" => Some(FontFormat::Woff),
            b"wOF2" => Some(FontFormat::Woff2),
            [0, 1, 0, 0] | b"OTTO" | b"true" | b"typ1" | b"ttcf" => Some(FontFormat::Sfnt),
            _ => None,
        }
    }

    /// Whether a CSS `format()` hint names a format that can be loaded
    /// (unknown hints are skipped, as browsers do).
    pub fn supported_hint(hint: &str) -> bool {
        let h = hint.trim().to_ascii_lowercase();
        let base = h.split_whitespace().next().unwrap_or("");
        matches!(
            base,
            "woff"
                | "woff2"
                | "truetype"
                | "opentype"
                | "collection"
                | "woff-variations"
                | "woff2-variations"
                | "truetype-variations"
                | "opentype-variations"
        )
    }
}

/// Why web font data could not be decoded.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WebFontError {
    /// Not a WOFF, WOFF2 or OpenType file.
    UnknownFormat,
    /// The declared decoded size exceeds [`MAX_DECODED_FONT`].
    TooLarge,
    /// The WOFF/WOFF2 data is malformed.
    Malformed(String),
}

impl fmt::Display for WebFontError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnknownFormat => f.write_str("not a WOFF, WOFF2 or OpenType font"),
            Self::TooLarge => f.write_str("the decoded font would be too large"),
            Self::Malformed(e) => write!(f, "malformed web font: {e}"),
        }
    }
}

impl std::error::Error for WebFontError {}

/// Decodes web font data to an OpenType (sfnt) font. OpenType input is
/// returned unchanged.
///
/// # Errors
///
/// Returns [`WebFontError`] for unknown, oversized or malformed data.
pub fn decode_web_font(data: &[u8]) -> Result<Vec<u8>, WebFontError> {
    let format = FontFormat::sniff(data).ok_or(WebFontError::UnknownFormat)?;
    if format == FontFormat::Sfnt {
        return Ok(data.to_vec());
    }
    // Both headers store `totalSfntSize` at offset 16.
    let declared = data
        .get(16..20)
        .map(|b| u32::from_be_bytes([b[0], b[1], b[2], b[3]]) as usize)
        .ok_or_else(|| WebFontError::Malformed("truncated header".into()))?;
    if declared > MAX_DECODED_FONT {
        return Err(WebFontError::TooLarge);
    }
    let decoded = std::panic::catch_unwind(|| match format {
        FontFormat::Woff => wuff::decompress_woff1(data),
        _ => wuff::decompress_woff2(data),
    })
    .map_err(|_| WebFontError::Malformed("decoder failure".into()))?
    .map_err(|e| WebFontError::Malformed(format!("{e:?}")))?;
    if decoded.len() > MAX_DECODED_FONT {
        return Err(WebFontError::TooLarge);
    }
    Ok(decoded)
}

/// The descriptors of one `@font-face` rule that affect matching.
#[derive(Debug, Clone, PartialEq)]
pub struct WebFontFace {
    /// `font-family`.
    pub family: String,
    /// `font-weight`: a single weight or a range (variable fonts).
    pub weight: Option<(f32, f32)>,
    /// `font-style`: italic or oblique.
    pub italic: Option<bool>,
    /// `font-stretch` as a percentage.
    pub stretch: Option<f32>,
    /// `unicode-range` (inclusive); empty means all code points.
    pub unicode_range: Vec<(u32, u32)>,
    /// `font-feature-settings`: features applied to text in this face
    /// before the element's own (CSS Fonts 4 §7.2).
    pub features: Vec<crate::FontFeature>,
    /// `font-variation-settings`: axis values of the face, before the
    /// element's own.
    pub variations: Vec<crate::FontVariation>,
}

impl WebFontFace {
    /// A face for `family` with default descriptors.
    pub fn new(family: impl Into<String>) -> WebFontFace {
        WebFontFace {
            family: family.into(),
            weight: None,
            italic: None,
            stretch: None,
            unicode_range: Vec::new(),
            features: Vec::new(),
            variations: Vec::new(),
        }
    }

    /// Whether the face's `unicode-range` includes `c`.
    pub fn covers(&self, c: char) -> bool {
        range_covers(&self.unicode_range, c)
    }
}

pub(crate) fn range_covers(ranges: &[(u32, u32)], c: char) -> bool {
    let c = c as u32;
    ranges.is_empty() || ranges.iter().any(|&(a, b)| a <= c && c <= b)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sniffing_and_hints() {
        assert_eq!(FontFormat::sniff(b"wOF2...."), Some(FontFormat::Woff2));
        assert_eq!(FontFormat::sniff(b"wOFF...."), Some(FontFormat::Woff));
        assert_eq!(FontFormat::sniff(&[0, 1, 0, 0, 9]), Some(FontFormat::Sfnt));
        assert_eq!(FontFormat::sniff(b"<htm"), None);
        assert_eq!(FontFormat::sniff(b"wO"), None);
        assert!(FontFormat::supported_hint("WOFF2"));
        assert!(FontFormat::supported_hint("woff2 supports variations"));
        assert!(!FontFormat::supported_hint("embedded-opentype"));
        assert!(!FontFormat::supported_hint("svg"));
    }

    #[test]
    fn hostile_input_is_rejected() {
        assert_eq!(decode_web_font(b""), Err(WebFontError::UnknownFormat));
        assert!(matches!(
            decode_web_font(b"wOF2\0\0\0\0"),
            Err(WebFontError::Malformed(_))
        ));
        let mut big = b"wOF2".to_vec();
        big.extend_from_slice(&[0; 12]);
        big.extend_from_slice(&u32::MAX.to_be_bytes());
        big.extend_from_slice(&[0; 32]);
        assert_eq!(decode_web_font(&big), Err(WebFontError::TooLarge));
        // Garbage after a valid-looking header.
        for len in [20usize, 44, 48, 64, 200] {
            let mut d = b"wOF2".to_vec();
            d.extend((0..len).map(|i| (i * 37 % 251) as u8));
            d[16..20].copy_from_slice(&1000u32.to_be_bytes());
            assert!(decode_web_font(&d).is_err());
            d[..4].copy_from_slice(b"wOFF");
            assert!(decode_web_font(&d).is_err());
        }
    }

    #[test]
    fn unicode_ranges() {
        let mut f = WebFontFace::new("X");
        assert!(f.covers('a'));
        f.unicode_range = vec![(0x41, 0x5a)];
        assert!(f.covers('A'));
        assert!(!f.covers('a'));
    }
}
