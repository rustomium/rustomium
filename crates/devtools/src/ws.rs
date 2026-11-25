//! A minimal RFC 6455 WebSocket implementation: frame encoding and
//! decoding, the opening handshake's accept key, and a small blocking
//! client (tests and tools). No extensions (no compression), text and
//! binary messages, fragmentation, ping/pong and close.

use std::io::{ErrorKind, Read, Write};
use std::net::TcpStream;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// Text message opcode.
pub const OP_TEXT: u8 = 1;
/// Binary message opcode.
pub const OP_BINARY: u8 = 2;
/// Continuation frame opcode.
pub const OP_CONTINUATION: u8 = 0;
/// Close opcode.
pub const OP_CLOSE: u8 = 8;
/// Ping opcode.
pub const OP_PING: u8 = 9;
/// Pong opcode.
pub const OP_PONG: u8 = 10;

/// The GUID of the opening handshake (RFC 6455 §1.3).
const GUID: &str = "258EAFA5-E914-47DA-95CA-C5AB0DC85B11";

/// `Sec-WebSocket-Accept` for a client's `Sec-WebSocket-Key`.
pub fn accept_key(key: &str) -> String {
    let digest = ring::digest::digest(
        &ring::digest::SHA1_FOR_LEGACY_USE_ONLY,
        format!("{}{GUID}", key.trim()).as_bytes(),
    );
    crate::base64::encode(digest.as_ref())
}

/// A decoded frame.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Frame {
    /// Final fragment.
    pub fin: bool,
    /// Opcode.
    pub opcode: u8,
    /// Whether the frame was masked (client frames must be).
    pub masked: bool,
    /// Unmasked payload.
    pub payload: Vec<u8>,
}

/// Encodes one frame; clients must mask (`mask = Some(key)`), servers must not.
pub fn encode_frame(opcode: u8, payload: &[u8], mask: Option<[u8; 4]>) -> Vec<u8> {
    encode_frame_fin(true, opcode, payload, mask)
}

fn encode_frame_fin(fin: bool, opcode: u8, payload: &[u8], mask: Option<[u8; 4]>) -> Vec<u8> {
    let mut out = Vec::with_capacity(payload.len() + 14);
    out.push(if fin { 0x80 } else { 0 } | (opcode & 0x0f));
    let mask_bit = if mask.is_some() { 0x80 } else { 0 };
    match payload.len() {
        n if n < 126 => out.push(mask_bit | n as u8),
        n if n <= 0xffff => {
            out.push(mask_bit | 126);
            out.extend_from_slice(&(n as u16).to_be_bytes());
        }
        n => {
            out.push(mask_bit | 127);
            out.extend_from_slice(&(n as u64).to_be_bytes());
        }
    }
    match mask {
        Some(key) => {
            out.extend_from_slice(&key);
            out.extend(payload.iter().enumerate().map(|(i, b)| b ^ key[i % 4]));
        }
        None => out.extend_from_slice(payload),
    }
    out
}

/// Parses one frame at the start of `buf`: `Ok(None)` if more bytes are
/// needed, else the frame and the bytes it used. Frames longer than
/// `max_payload` are an error.
pub fn parse_frame(buf: &[u8], max_payload: usize) -> Result<Option<(Frame, usize)>, String> {
    if buf.len() < 2 {
        return Ok(None);
    }
    let fin = buf[0] & 0x80 != 0;
    if buf[0] & 0x70 != 0 {
        return Err("reserved WebSocket bits set (no extension was negotiated)".into());
    }
    let opcode = buf[0] & 0x0f;
    if !matches!(
        opcode,
        OP_CONTINUATION | OP_TEXT | OP_BINARY | OP_CLOSE | OP_PING | OP_PONG
    ) {
        return Err(format!("unknown WebSocket opcode {opcode}"));
    }
    let masked = buf[1] & 0x80 != 0;
    let (len, mut pos) = match buf[1] & 0x7f {
        126 => {
            if buf.len() < 4 {
                return Ok(None);
            }
            (u64::from(u16::from_be_bytes([buf[2], buf[3]])), 4)
        }
        127 => {
            if buf.len() < 10 {
                return Ok(None);
            }
            let mut b = [0u8; 8];
            b.copy_from_slice(&buf[2..10]);
            (u64::from_be_bytes(b), 10)
        }
        n => (u64::from(n), 2),
    };
    if opcode >= OP_CLOSE && (len > 125 || !fin) {
        return Err("invalid WebSocket control frame".into());
    }
    if len > max_payload as u64 {
        return Err(format!("WebSocket frame too large ({len} bytes)"));
    }
    let mut key = [0u8; 4];
    if masked {
        if buf.len() < pos + 4 {
            return Ok(None);
        }
        key.copy_from_slice(&buf[pos..pos + 4]);
        pos += 4;
    }
    let end = pos + len as usize;
    if buf.len() < end {
        return Ok(None);
    }
    let mut payload = buf[pos..end].to_vec();
    if masked {
        for (i, b) in payload.iter_mut().enumerate() {
            *b ^= key[i % 4];
        }
    }
    Ok(Some((
        Frame {
            fin,
            opcode,
            masked,
            payload,
        },
        end,
    )))
}

/// Reassembles messages from frames.
#[derive(Debug, Default)]
pub struct Assembler {
    message: Vec<u8>,
    opcode: Option<u8>,
}

/// What one frame meant.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Received {
    /// Nothing complete yet.
    Partial,
    /// A complete text message.
    Text(String),
    /// A complete binary message.
    Binary(Vec<u8>),
    /// A ping with this payload (answer with a pong).
    Ping(Vec<u8>),
    /// A pong.
    Pong,
    /// The peer closes.
    Close,
}

impl Assembler {
    /// Adds a frame; `max_message` bounds a reassembled message.
    pub fn push(&mut self, frame: Frame, max_message: usize) -> Result<Received, String> {
        match frame.opcode {
            OP_PING => return Ok(Received::Ping(frame.payload)),
            OP_PONG => return Ok(Received::Pong),
            OP_CLOSE => return Ok(Received::Close),
            OP_CONTINUATION => {
                if self.opcode.is_none() {
                    return Err("continuation frame without a message".into());
                }
            }
            op => {
                if self.opcode.is_some() {
                    return Err("new message before the previous one ended".into());
                }
                self.opcode = Some(op);
            }
        }
        if self.message.len() + frame.payload.len() > max_message {
            return Err("WebSocket message too large".into());
        }
        self.message.extend_from_slice(&frame.payload);
        if !frame.fin {
            return Ok(Received::Partial);
        }
        let data = std::mem::take(&mut self.message);
        match self.opcode.take() {
            Some(OP_TEXT) => String::from_utf8(data)
                .map(Received::Text)
                .map_err(|_| "text message is not UTF-8".into()),
            _ => Ok(Received::Binary(data)),
        }
    }
}

/// A blocking WebSocket client over a `TcpStream` (`ws://` only).
#[derive(Debug)]
pub struct Client {
    stream: TcpStream,
    buf: Vec<u8>,
    seed: u64,
    assembler: Assembler,
}

fn next_rand(state: &mut u64) -> u64 {
    // xorshift64*: masking keys need not be cryptographic.
    *state ^= *state >> 12;
    *state ^= *state << 25;
    *state ^= *state >> 27;
    state.wrapping_mul(0x2545_f491_4f6c_dd1d)
}

impl Client {
    /// Connects to `ws://host:port/path`, sending `extra_headers` (such as
    /// `Origin: …`) with the handshake. The error of a refused handshake
    /// starts with the HTTP status line.
    pub fn connect(url: &str, extra_headers: &[(&str, &str)]) -> Result<Client, String> {
        let rest = url
            .strip_prefix("ws://")
            .ok_or_else(|| format!("not a ws:// URL: {url}"))?;
        let (authority, path) = rest.split_at(rest.find('/').unwrap_or(rest.len()));
        let path = if path.is_empty() { "/" } else { path };
        let mut stream = TcpStream::connect(authority)
            .map_err(|e| format!("cannot connect to {authority}: {e}"))?;
        let _ = stream.set_nodelay(true);
        let mut seed = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0x1234_5678, |d| d.as_nanos() as u64)
            | 1;
        let key: Vec<u8> = (0..16).map(|_| next_rand(&mut seed) as u8).collect();
        let key = crate::base64::encode(&key);
        let mut request = format!(
            "GET {path} HTTP/1.1\r\nHost: {authority}\r\nUpgrade: websocket\r\n\
             Connection: Upgrade\r\nSec-WebSocket-Key: {key}\r\nSec-WebSocket-Version: 13\r\n"
        );
        for (name, value) in extra_headers {
            request.push_str(&format!("{name}: {value}\r\n"));
        }
        request.push_str("\r\n");
        stream
            .write_all(request.as_bytes())
            .map_err(|e| format!("WebSocket handshake: {e}"))?;
        stream
            .set_read_timeout(Some(Duration::from_secs(30)))
            .map_err(|e| e.to_string())?;
        let mut buf = Vec::new();
        let mut chunk = [0u8; 4096];
        let head_end = loop {
            if let Some(i) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                break i + 4;
            }
            let n = stream
                .read(&mut chunk)
                .map_err(|e| format!("WebSocket handshake: {e}"))?;
            if n == 0 {
                return Err("WebSocket handshake: connection closed".into());
            }
            buf.extend_from_slice(&chunk[..n]);
            if buf.len() > 64 * 1024 {
                return Err("WebSocket handshake: response too large".into());
            }
        };
        let head = String::from_utf8_lossy(&buf[..head_end]).into_owned();
        let status = head.lines().next().unwrap_or_default().to_owned();
        if !status.contains(" 101 ") {
            return Err(status);
        }
        let expected = accept_key(&key);
        if !head.lines().any(|l| {
            l.to_ascii_lowercase().starts_with("sec-websocket-accept:") && l.contains(&expected)
        }) {
            return Err("WebSocket handshake: wrong Sec-WebSocket-Accept".into());
        }
        buf.drain(..head_end);
        Ok(Client {
            stream,
            buf,
            seed,
            assembler: Assembler::default(),
        })
    }

    /// Sends a text message.
    pub fn send_text(&mut self, text: &str) -> Result<(), String> {
        self.send(OP_TEXT, text.as_bytes())
    }

    fn send(&mut self, opcode: u8, payload: &[u8]) -> Result<(), String> {
        let key = (next_rand(&mut self.seed) as u32).to_be_bytes();
        self.stream
            .write_all(&encode_frame(opcode, payload, Some(key)))
            .map_err(|e| format!("WebSocket send: {e}"))
    }

    /// Receives the next text message, waiting until `deadline`
    /// (`Ok(None)` on timeout).
    pub fn recv_text(&mut self, deadline: Instant) -> Result<Option<String>, String> {
        let mut chunk = vec![0u8; 256 * 1024];
        loop {
            while let Some((frame, used)) = parse_frame(&self.buf, usize::MAX >> 1)? {
                self.buf.drain(..used);
                match self.assembler.push(frame, usize::MAX >> 1)? {
                    Received::Text(t) => return Ok(Some(t)),
                    Received::Binary(b) => return Ok(Some(String::from_utf8_lossy(&b).into())),
                    Received::Ping(p) => self.send(OP_PONG, &p)?,
                    Received::Close => return Err("WebSocket closed by the server".into()),
                    Received::Partial | Received::Pong => {}
                }
            }
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Ok(None);
            }
            self.stream
                .set_read_timeout(Some(left.max(Duration::from_millis(1))))
                .map_err(|e| e.to_string())?;
            match self.stream.read(&mut chunk) {
                Ok(0) => return Err("WebSocket connection closed".into()),
                Ok(n) => self.buf.extend_from_slice(&chunk[..n]),
                Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {
                    return Ok(None);
                }
                Err(e) => return Err(format!("WebSocket read: {e}")),
            }
        }
    }

    /// Sends a close frame.
    pub fn close(mut self) {
        let _ = self.send(OP_CLOSE, &[0x03, 0xe8]);
    }
}

/// Encodes a server frame of a possibly large message (no fragmentation
/// needed: frames carry 64-bit lengths).
pub fn server_text(text: &str) -> Vec<u8> {
    encode_frame_fin(true, OP_TEXT, text.as_bytes(), None)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accept_key_matches_rfc_example() {
        // RFC 6455 §1.3.
        assert_eq!(
            accept_key("dGhlIHNhbXBsZSBub25jZQ=="),
            "s3pPLMBiTxaQ9kYGzzhZRbK+xOo="
        );
    }

    #[test]
    fn frames_round_trip() {
        for len in [0usize, 5, 125, 126, 70_000] {
            let payload: Vec<u8> = (0..len).map(|i| i as u8).collect();
            for mask in [None, Some([1, 2, 3, 4])] {
                let bytes = encode_frame(OP_BINARY, &payload, mask);
                assert_eq!(
                    parse_frame(&bytes[..bytes.len() - 1], 1 << 20).unwrap(),
                    None
                );
                let (frame, used) = parse_frame(&bytes, 1 << 20).unwrap().unwrap();
                assert_eq!(used, bytes.len());
                assert_eq!(frame.payload, payload);
                assert_eq!(frame.masked, mask.is_some());
            }
        }
        assert!(parse_frame(&encode_frame(OP_TEXT, &[0; 200], None), 100).is_err());
        assert!(
            parse_frame(&[0xc1, 0x00], 100).is_err(),
            "RSV1 without extension"
        );
        assert!(parse_frame(&[0x83, 0x00], 100).is_err(), "unknown opcode");
    }

    #[test]
    fn reassembles_fragments() {
        let mut a = Assembler::default();
        let f = |fin, opcode, p: &[u8]| Frame {
            fin,
            opcode,
            masked: true,
            payload: p.to_vec(),
        };
        assert_eq!(a.push(f(false, OP_TEXT, b"he"), 100), Ok(Received::Partial));
        assert_eq!(
            a.push(f(false, OP_PING, b"x"), 100),
            Ok(Received::Ping(b"x".to_vec()))
        );
        assert_eq!(
            a.push(f(true, OP_CONTINUATION, b"llo"), 100),
            Ok(Received::Text("hello".into()))
        );
        assert!(a.push(f(true, OP_CONTINUATION, b"x"), 100).is_err());
        assert!(a.push(f(true, OP_TEXT, &[0xff]), 100).is_err());
        assert!(a.push(f(true, OP_TEXT, &[b'a'; 101]), 100).is_err());
    }
}
