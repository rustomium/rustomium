//! Decoding a stylesheet's bytes.
//!
//! <https://www.w3.org/TR/css-syntax-3/#input-byte-stream>
//!
//! Only the encodings that matter in practice for CSS are implemented:
//! UTF-8, UTF-16LE/BE, windows-1252 (which the Encoding Standard also uses
//! for `latin1`/`iso-8859-1`/`ascii` labels), ISO-8859-2 and ISO-8859-5.
//! Labels of other encodings are treated as unknown (so decoding falls back
//! to the next step, ultimately UTF-8).

/// A supported character encoding.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Encoding {
    /// UTF-8.
    Utf8,
    /// UTF-16 little-endian.
    Utf16Le,
    /// UTF-16 big-endian.
    Utf16Be,
    /// windows-1252.
    Windows1252,
    /// ISO-8859-2.
    Iso8859_2,
    /// ISO-8859-5.
    Iso8859_5,
}

impl Encoding {
    /// The encoding's name as in the Encoding Standard (lowercase).
    pub fn name(self) -> &'static str {
        match self {
            Encoding::Utf8 => "utf-8",
            Encoding::Utf16Le => "utf-16le",
            Encoding::Utf16Be => "utf-16be",
            Encoding::Windows1252 => "windows-1252",
            Encoding::Iso8859_2 => "iso-8859-2",
            Encoding::Iso8859_5 => "iso-8859-5",
        }
    }

    /// "Get an encoding" from a label (ASCII whitespace trimmed, case-insensitive).
    ///
    /// <https://encoding.spec.whatwg.org/#concept-encoding-get>
    pub fn for_label(label: &str) -> Option<Encoding> {
        let label = label
            .trim_matches(|c: char| matches!(c, ' ' | '\t' | '\n' | '\x0C' | '\r'))
            .to_ascii_lowercase();
        Some(match label.as_str() {
            "unicode-1-1-utf-8" | "unicode11utf8" | "unicode20utf8" | "utf-8" | "utf8"
            | "x-unicode20utf8" => Encoding::Utf8,
            "csunicode" | "iso-10646-ucs-2" | "ucs-2" | "unicode" | "unicodefeff" | "utf-16"
            | "utf-16le" => Encoding::Utf16Le,
            "unicodefffe" | "utf-16be" => Encoding::Utf16Be,
            "ansi_x3.4-1968" | "ascii" | "cp1252" | "cp819" | "csisolatin1" | "ibm819"
            | "iso-8859-1" | "iso-ir-100" | "iso8859-1" | "iso88591" | "iso_8859-1"
            | "iso_8859-1:1987" | "l1" | "latin1" | "us-ascii" | "windows-1252" | "x-cp1252" => {
                Encoding::Windows1252
            }
            "csisolatin2" | "iso-8859-2" | "iso-ir-101" | "iso8859-2" | "iso88592"
            | "iso_8859-2" | "iso_8859-2:1987" | "l2" | "latin2" => Encoding::Iso8859_2,
            "csisolatincyrillic" | "cyrillic" | "iso-8859-5" | "iso-ir-144" | "iso8859-5"
            | "iso88595" | "iso_8859-5" | "iso_8859-5:1988" => Encoding::Iso8859_5,
            _ => return None,
        })
    }

    /// Decodes `bytes` (no BOM handling), replacing errors with U+FFFD.
    pub fn decode_without_bom(self, bytes: &[u8]) -> String {
        match self {
            Encoding::Utf8 => String::from_utf8_lossy(bytes).into_owned(),
            Encoding::Utf16Le | Encoding::Utf16Be => {
                let units = bytes.chunks(2).map(|c| {
                    if c.len() < 2 {
                        0xFFFD
                    } else if self == Encoding::Utf16Le {
                        u16::from_le_bytes([c[0], c[1]])
                    } else {
                        u16::from_be_bytes([c[0], c[1]])
                    }
                });
                char::decode_utf16(units)
                    .map(|r| r.unwrap_or('\u{FFFD}'))
                    .collect()
            }
            Encoding::Windows1252 => bytes
                .iter()
                .map(|&b| match b {
                    0x80..=0x9F => char::from_u32(u32::from(WINDOWS_1252[usize::from(b - 0x80)]))
                        .unwrap_or('\u{FFFD}'),
                    b => char::from(b),
                })
                .collect(),
            Encoding::Iso8859_2 => bytes
                .iter()
                .map(|&b| {
                    if b >= 0xA0 {
                        char::from_u32(u32::from(ISO_8859_2[usize::from(b - 0xA0)]))
                            .unwrap_or('\u{FFFD}')
                    } else {
                        char::from(b)
                    }
                })
                .collect(),
            Encoding::Iso8859_5 => bytes
                .iter()
                .map(|&b| {
                    let cp = match b {
                        0..=0xA0 | 0xAD => u32::from(b),
                        0xF0 => 0x2116,
                        0xFD => 0xA7,
                        b => u32::from(b) - 0xA0 + 0x400,
                    };
                    char::from_u32(cp).unwrap_or('\u{FFFD}')
                })
                .collect(),
        }
    }
}

const WINDOWS_1252: [u16; 32] = [
    0x20AC, 0x0081, 0x201A, 0x0192, 0x201E, 0x2026, 0x2020, 0x2021, 0x02C6, 0x2030, 0x0160, 0x2039,
    0x0152, 0x008D, 0x017D, 0x008F, 0x0090, 0x2018, 0x2019, 0x201C, 0x201D, 0x2022, 0x2013, 0x2014,
    0x02DC, 0x2122, 0x0161, 0x203A, 0x0153, 0x009D, 0x017E, 0x0178,
];

const ISO_8859_2: [u16; 96] = [
    0x00A0, 0x0104, 0x02D8, 0x0141, 0x00A4, 0x013D, 0x015A, 0x00A7, 0x00A8, 0x0160, 0x015E, 0x0164,
    0x0179, 0x00AD, 0x017D, 0x017B, 0x00B0, 0x0105, 0x02DB, 0x0142, 0x00B4, 0x013E, 0x015B, 0x02C7,
    0x00B8, 0x0161, 0x015F, 0x0165, 0x017A, 0x02DD, 0x017E, 0x017C, 0x0154, 0x00C1, 0x00C2, 0x0102,
    0x00C4, 0x0139, 0x0106, 0x00C7, 0x010C, 0x00C9, 0x0118, 0x00CB, 0x011A, 0x00CD, 0x00CE, 0x010E,
    0x0110, 0x0143, 0x0147, 0x00D3, 0x00D4, 0x0150, 0x00D6, 0x00D7, 0x0158, 0x016E, 0x00DA, 0x0170,
    0x00DC, 0x00DD, 0x0162, 0x00DF, 0x0155, 0x00E1, 0x00E2, 0x0103, 0x00E4, 0x013A, 0x0107, 0x00E7,
    0x010D, 0x00E9, 0x0119, 0x00EB, 0x011B, 0x00ED, 0x00EE, 0x010F, 0x0111, 0x0144, 0x0148, 0x00F3,
    0x00F4, 0x0151, 0x00F6, 0x00F7, 0x0159, 0x016F, 0x00FA, 0x0171, 0x00FC, 0x00FD, 0x0163, 0x02D9,
];

/// Decodes a stylesheet's bytes: BOM, then the protocol encoding (e.g. the
/// HTTP `charset`), then an `@charset "…";` rule, then the environment
/// encoding (e.g. the referring document's), then UTF-8.
/// Returns the text and the encoding used.
///
/// <https://www.w3.org/TR/css-syntax-3/#determine-the-fallback-encoding>
pub fn decode_stylesheet_bytes(
    bytes: &[u8],
    protocol_encoding: Option<&str>,
    environment_encoding: Option<&str>,
) -> (String, Encoding) {
    // BOM sniffing takes precedence over everything.
    // <https://encoding.spec.whatwg.org/#decode>
    if let Some(rest) = bytes.strip_prefix(b"\xEF\xBB\xBF") {
        return (Encoding::Utf8.decode_without_bom(rest), Encoding::Utf8);
    }
    if let Some(rest) = bytes.strip_prefix(b"\xFE\xFF") {
        return (
            Encoding::Utf16Be.decode_without_bom(rest),
            Encoding::Utf16Be,
        );
    }
    if let Some(rest) = bytes.strip_prefix(b"\xFF\xFE") {
        return (
            Encoding::Utf16Le.decode_without_bom(rest),
            Encoding::Utf16Le,
        );
    }
    let encoding = fallback_encoding(bytes, protocol_encoding, environment_encoding);
    (encoding.decode_without_bom(bytes), encoding)
}

fn fallback_encoding(
    bytes: &[u8],
    protocol_encoding: Option<&str>,
    environment_encoding: Option<&str>,
) -> Encoding {
    if let Some(e) = protocol_encoding.and_then(Encoding::for_label) {
        return e;
    }
    let head = &bytes[..bytes.len().min(1024)];
    if let Some(rest) = head.strip_prefix(b"@charset \"")
        && let Some(end) = rest.iter().position(|&b| b == b'"')
        && rest.get(end + 1) == Some(&b';')
    {
        let label = String::from_utf8_lossy(&rest[..end]);
        if let Some(e) = Encoding::for_label(&label) {
            return match e {
                Encoding::Utf16Be | Encoding::Utf16Le => Encoding::Utf8,
                e => e,
            };
        }
    }
    environment_encoding
        .and_then(Encoding::for_label)
        .unwrap_or(Encoding::Utf8)
}
