//! A minimal SDP model (RFC 8866): a session part and media sections, each
//! a list of lines kept in order, with typed accessors for the attributes
//! JSEP needs (RFC 9429). Parsing is strict about the line structure and
//! sizes (descriptions come from pages) and lenient about attributes it
//! does not know (kept as they are).

use std::fmt::Write as _;

use crate::error::{Error, ErrorKind};

/// Largest description accepted (Chrome has no fixed limit; signalling
/// payloads are a few KiB, a description with hundreds of candidates and
/// codecs stays well below this).
pub const MAX_SDP_LEN: usize = 256 * 1024;
/// Most media sections in a description.
pub const MAX_MEDIA_SECTIONS: usize = 256;

/// One `x=value` line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Line {
    /// The type letter.
    pub kind: char,
    /// Everything after `=`.
    pub value: String,
}

impl Line {
    /// An `a=` line's name and value (`a=name:value` / `a=flag`).
    pub fn attribute(&self) -> Option<(&str, Option<&str>)> {
        if self.kind != 'a' {
            return None;
        }
        Some(match self.value.split_once(':') {
            Some((n, v)) => (n, Some(v)),
            None => (self.value.as_str(), None),
        })
    }
}

/// An `m=` line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MediaLine {
    /// `audio`, `video`, `application`, …
    pub kind: String,
    /// The port (0: rejected).
    pub port: u16,
    /// The transport protocol (`UDP/TLS/RTP/SAVPF`, `UDP/DTLS/SCTP`, …).
    pub proto: String,
    /// The formats (payload types, or `webrtc-datachannel`).
    pub formats: Vec<String>,
}

/// A media section.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Media {
    /// The `m=` line.
    pub line: MediaLine,
    /// The lines after it, up to the next `m=`.
    pub lines: Vec<Line>,
}

/// A parsed description.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Sdp {
    /// The session part (from `v=` to the first `m=`).
    pub session: Vec<Line>,
    /// The media sections.
    pub media: Vec<Media>,
}

fn parse_error(detail: impl std::fmt::Display) -> Error {
    Error::new(
        ErrorKind::Operation,
        format!("Failed to parse SessionDescription. {detail}"),
    )
}

fn attrs<'a>(lines: &'a [Line]) -> impl Iterator<Item = (&'a str, Option<&'a str>)> + 'a {
    lines.iter().filter_map(Line::attribute)
}

impl Sdp {
    /// Parses `text` (lines end with CRLF or LF).
    pub fn parse(text: &str) -> Result<Sdp, Error> {
        if text.len() > MAX_SDP_LEN {
            return Err(parse_error("The description is too long."));
        }
        let mut sdp = Sdp::default();
        let mut first = true;
        for raw in text.split('\n') {
            let raw = raw.strip_suffix('\r').unwrap_or(raw);
            if raw.is_empty() {
                continue;
            }
            if first && raw != "v=0" {
                return Err(parse_error(format!("{raw} Expect line: v=")));
            }
            let mut chars = raw.chars();
            let kind = chars.next().unwrap_or(' ');
            if !kind.is_ascii_lowercase() || chars.next() != Some('=') {
                return Err(parse_error(format!("{raw} Invalid SDP line.")));
            }
            let value = raw[2..].to_owned();
            if first {
                if kind != 'v' || value != "0" {
                    return Err(parse_error(format!("{raw} Expect line: v=")));
                }
                first = false;
            }
            if kind == 'm' {
                if sdp.media.len() >= MAX_MEDIA_SECTIONS {
                    return Err(parse_error("Too many media sections."));
                }
                sdp.media.push(Media {
                    line: parse_media_line(&value)
                        .ok_or_else(|| parse_error(format!("Invalid SDP line. {raw}")))?,
                    lines: Vec::new(),
                });
                continue;
            }
            let line = Line { kind, value };
            match sdp.media.last_mut() {
                Some(m) => m.lines.push(line),
                None => sdp.session.push(line),
            }
        }
        if first {
            return Err(parse_error(" Expect line: v="));
        }
        if !sdp.session.iter().any(|l| l.kind == 'o') {
            return Err(parse_error("Expect line: o="));
        }
        Ok(sdp)
    }

    /// The text (CRLF line ends, as browsers write it).
    pub fn to_text(&self) -> String {
        let mut out = String::new();
        for l in &self.session {
            let _ = write!(out, "{}={}\r\n", l.kind, l.value);
        }
        for m in &self.media {
            let _ = write!(
                out,
                "m={} {} {} {}\r\n",
                m.line.kind,
                m.line.port,
                m.line.proto,
                m.line.formats.join(" ")
            );
            for l in &m.lines {
                let _ = write!(out, "{}={}\r\n", l.kind, l.value);
            }
        }
        out
    }

    /// A session-level attribute's value (`Some("")` for a flag).
    pub fn session_attr(&self, name: &str) -> Option<&str> {
        attrs(&self.session)
            .find(|(n, _)| *n == name)
            .map(|(_, v)| v.unwrap_or(""))
    }

    /// The mids of the `a=group:BUNDLE` line.
    pub fn bundle(&self) -> Vec<String> {
        attrs(&self.session)
            .filter(|(n, _)| *n == "group")
            .filter_map(|(_, v)| v)
            .filter_map(|v| v.strip_prefix("BUNDLE"))
            .flat_map(|v| v.split_ascii_whitespace().map(str::to_owned))
            .collect()
    }
}

fn parse_media_line(value: &str) -> Option<MediaLine> {
    let mut parts = value.split_ascii_whitespace();
    let kind = parts.next()?.to_owned();
    let port = parts.next()?;
    // `port/count` is allowed by RFC 8866 (not used by WebRTC).
    let port = port.split('/').next()?.parse().ok()?;
    let proto = parts.next()?.to_owned();
    let formats: Vec<String> = parts.map(str::to_owned).collect();
    Some(MediaLine {
        kind,
        port,
        proto,
        formats,
    })
}

impl Media {
    /// An attribute's value (`Some("")` for a flag).
    pub fn attr(&self, name: &str) -> Option<&str> {
        attrs(&self.lines)
            .find(|(n, _)| *n == name)
            .map(|(_, v)| v.unwrap_or(""))
    }

    /// Every value of an attribute.
    pub fn attrs<'a>(&'a self, name: &'a str) -> impl Iterator<Item = &'a str> + 'a {
        attrs(&self.lines)
            .filter(move |(n, _)| *n == name)
            .map(|(_, v)| v.unwrap_or(""))
    }

    /// The `a=mid`.
    pub fn mid(&self) -> Option<&str> {
        self.attr("mid")
    }

    /// Whether this is a data channel section.
    pub fn is_data(&self) -> bool {
        self.line.kind == "application"
    }

    /// The direction attribute (`sendrecv` when absent).
    pub fn direction(&self) -> Direction {
        for (n, _) in attrs(&self.lines) {
            if let Some(d) = Direction::parse(n) {
                return d;
            }
        }
        Direction::SendRecv
    }

    /// Whether the section is rejected (port 0 without `bundle-only`).
    pub fn rejected(&self) -> bool {
        self.line.port == 0 && self.attr("bundle-only").is_none()
    }

    /// Adds an `a=` line.
    pub fn push_attr(&mut self, name: &str, value: Option<&str>) {
        self.lines.push(attr_line(name, value));
    }
}

/// An `a=` line.
pub fn attr_line(name: &str, value: Option<&str>) -> Line {
    Line {
        kind: 'a',
        value: match value {
            Some(v) => format!("{name}:{v}"),
            None => name.to_owned(),
        },
    }
}

/// A media direction (RFC 8866 §6.7).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Direction {
    /// `sendrecv`.
    SendRecv,
    /// `sendonly`.
    SendOnly,
    /// `recvonly`.
    RecvOnly,
    /// `inactive`.
    Inactive,
}

impl Direction {
    /// Parses an attribute name.
    pub fn parse(s: &str) -> Option<Direction> {
        Some(match s {
            "sendrecv" => Direction::SendRecv,
            "sendonly" => Direction::SendOnly,
            "recvonly" => Direction::RecvOnly,
            "inactive" => Direction::Inactive,
            _ => return None,
        })
    }

    /// The attribute name (and the `RTCRtpTransceiverDirection` value).
    pub fn as_str(self) -> &'static str {
        match self {
            Direction::SendRecv => "sendrecv",
            Direction::SendOnly => "sendonly",
            Direction::RecvOnly => "recvonly",
            Direction::Inactive => "inactive",
        }
    }

    /// Whether it sends.
    pub fn sends(self) -> bool {
        matches!(self, Direction::SendRecv | Direction::SendOnly)
    }

    /// Whether it receives.
    pub fn receives(self) -> bool {
        matches!(self, Direction::SendRecv | Direction::RecvOnly)
    }

    /// From send and receive flags.
    pub fn from_flags(send: bool, recv: bool) -> Direction {
        match (send, recv) {
            (true, true) => Direction::SendRecv,
            (true, false) => Direction::SendOnly,
            (false, true) => Direction::RecvOnly,
            (false, false) => Direction::Inactive,
        }
    }

    /// The direction seen from the other side.
    pub fn reverse(self) -> Direction {
        Direction::from_flags(self.receives(), self.sends())
    }
}

/// A DTLS fingerprint (`a=fingerprint:sha-256 AB:CD:…`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Fingerprint {
    /// The hash function, lower case (`sha-256`).
    pub algorithm: String,
    /// The digest bytes.
    pub value: Vec<u8>,
}

impl Fingerprint {
    /// Parses an attribute value.
    pub fn parse(s: &str) -> Option<Fingerprint> {
        let (alg, hex) = s.trim().split_once(' ')?;
        let algorithm = alg.to_ascii_lowercase();
        if !matches!(
            algorithm.as_str(),
            "sha-1" | "sha-224" | "sha-256" | "sha-384" | "sha-512"
        ) {
            return None;
        }
        let value: Option<Vec<u8>> = hex
            .trim()
            .split(':')
            .map(|b| {
                if b.len() == 2 {
                    u8::from_str_radix(b, 16).ok()
                } else {
                    None
                }
            })
            .collect();
        let value = value?;
        if value.is_empty() || value.len() > 64 {
            return None;
        }
        Some(Fingerprint { algorithm, value })
    }

    /// The upper-case colon-separated digest.
    pub fn hex(&self) -> String {
        let mut s = String::with_capacity(self.value.len() * 3);
        for (i, b) in self.value.iter().enumerate() {
            if i > 0 {
                s.push(':');
            }
            let _ = write!(s, "{b:02X}");
        }
        s
    }

    /// The attribute value.
    pub fn to_attr(&self) -> String {
        format!("{} {}", self.algorithm, self.hex())
    }
}

/// `a=setup` (RFC 4145 / 8842).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Setup {
    /// `actpass`: either.
    ActPass,
    /// `active`: DTLS client.
    Active,
    /// `passive`: DTLS server.
    Passive,
}

impl Setup {
    /// Parses an attribute value.
    pub fn parse(s: &str) -> Option<Setup> {
        Some(match s.trim() {
            "actpass" => Setup::ActPass,
            "active" => Setup::Active,
            "passive" => Setup::Passive,
            _ => return None,
        })
    }

    /// The attribute value.
    pub fn as_str(self) -> &'static str {
        match self {
            Setup::ActPass => "actpass",
            Setup::Active => "active",
            Setup::Passive => "passive",
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const CHROME_DC: &str = "v=0\r\no=- 3271953612535869776 2 IN IP4 127.0.0.1\r\ns=-\r\nt=0 0\r\na=group:BUNDLE 0\r\na=extmap-allow-mixed\r\na=msid-semantic: WMS\r\nm=application 9 UDP/DTLS/SCTP webrtc-datachannel\r\nc=IN IP4 0.0.0.0\r\na=ice-ufrag:akQk\r\na=ice-pwd:wFJQYbo5IAuZfcXlQfuBLlP/\r\na=ice-options:trickle\r\na=fingerprint:sha-256 4B:1D:9A:6C:3D:61:94:C9:BB:23:02:48:31:66:C3:E5:DE:39:CC:2D:5F:83:2D:DC:5F:1B:EA:43:E9:A2:97:4A\r\na=setup:actpass\r\na=mid:0\r\na=sctp-port:5000\r\na=max-message-size:262144\r\n";

    #[test]
    fn chrome_offer_round_trips() {
        let sdp = Sdp::parse(CHROME_DC).unwrap();
        assert_eq!(sdp.media.len(), 1);
        assert_eq!(sdp.bundle(), vec!["0".to_owned()]);
        let m = &sdp.media[0];
        assert!(m.is_data());
        assert_eq!(m.mid(), Some("0"));
        assert_eq!(m.attr("sctp-port"), Some("5000"));
        assert_eq!(m.attr("ice-options"), Some("trickle"));
        assert_eq!(m.attr("extmap-allow-mixed"), None);
        assert_eq!(sdp.session_attr("extmap-allow-mixed"), Some(""));
        let fp = Fingerprint::parse(m.attr("fingerprint").unwrap()).unwrap();
        assert_eq!(fp.value.len(), 32);
        assert_eq!(fp.to_attr(), m.attr("fingerprint").unwrap());
        assert_eq!(sdp.to_text(), CHROME_DC);
        // LF-only input parses the same.
        assert_eq!(Sdp::parse(&CHROME_DC.replace("\r\n", "\n")).unwrap(), sdp);
    }

    #[test]
    fn malformed_descriptions_fail() {
        assert!(Sdp::parse("").is_err());
        assert!(Sdp::parse("hello").is_err());
        assert!(Sdp::parse("v=1\r\no=- 1 1 IN IP4 0.0.0.0\r\n").is_err());
        assert!(Sdp::parse("v=0\r\ns=-\r\n").is_err());
        assert!(Sdp::parse("v=0\r\no=- 1 1 IN IP4 0.0.0.0\r\nm=audio x RTP 0\r\n").is_err());
        assert!(Sdp::parse("v=0\r\no=- 1 1 IN IP4 0.0.0.0\r\nbad line\r\n").is_err());
        let huge = format!(
            "v=0\r\no=- 1 1 IN IP4 0.0.0.0\r\n{}",
            "a=x\r\n".repeat(60_000)
        );
        assert!(Sdp::parse(&huge).is_err());
    }

    #[test]
    fn fingerprints_and_directions() {
        assert!(Fingerprint::parse("sha-256 zz").is_none());
        assert!(Fingerprint::parse("md5 AA:BB").is_none());
        let f = Fingerprint::parse("SHA-1 0a:0B").unwrap();
        assert_eq!(f.to_attr(), "sha-1 0A:0B");
        assert_eq!(Direction::SendOnly.reverse(), Direction::RecvOnly);
        assert_eq!(Direction::Inactive.reverse(), Direction::Inactive);
        assert_eq!(Setup::parse("active"), Some(Setup::Active));
    }
}
