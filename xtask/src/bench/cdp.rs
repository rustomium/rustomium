//! A tiny Chrome DevTools Protocol client: a minimal RFC 6455 WebSocket
//! client over a blocking `TcpStream` (loopback `ws://` only, no TLS, no
//! extensions) and JSON-RPC message handling. Enough to drive headless
//! Chrome; see <https://chromedevtools.github.io/devtools-protocol/>.

use std::collections::VecDeque;
use std::io::{ErrorKind, Read, Write};
use std::net::TcpStream;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde_json::{Value, json};

// ------------------------------------------------------------------ base64

const B64: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

/// Standard base64 with padding.
pub(crate) fn base64_encode(data: &[u8]) -> String {
    let mut out = String::with_capacity(data.len().div_ceil(3) * 4);
    for chunk in data.chunks(3) {
        let b = [
            chunk[0],
            chunk.get(1).copied().unwrap_or(0),
            chunk.get(2).copied().unwrap_or(0),
        ];
        let n = (u32::from(b[0]) << 16) | (u32::from(b[1]) << 8) | u32::from(b[2]);
        for i in 0..4 {
            if i <= chunk.len() {
                out.push(B64[(n >> (18 - 6 * i)) as usize & 63] as char);
            } else {
                out.push('=');
            }
        }
    }
    out
}

/// Decodes standard base64 (padding optional, whitespace ignored).
pub(crate) fn base64_decode(text: &str) -> Result<Vec<u8>, String> {
    let mut out = Vec::with_capacity(text.len() / 4 * 3);
    let mut acc = 0u32;
    let mut bits = 0u32;
    for c in text.bytes() {
        let v = match c {
            b'A'..=b'Z' => c - b'A',
            b'a'..=b'z' => c - b'a' + 26,
            b'0'..=b'9' => c - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            b'=' => break,
            b' ' | b'\n' | b'\r' | b'\t' => continue,
            _ => return Err(format!("invalid base64 byte {c:#x}")),
        };
        acc = (acc << 6) | u32::from(v);
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((acc >> bits) as u8);
        }
    }
    Ok(out)
}

// --------------------------------------------------------------- websocket

/// A decoded WebSocket frame.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Frame {
    pub(crate) fin: bool,
    pub(crate) opcode: u8,
    pub(crate) payload: Vec<u8>,
}

/// Encodes one frame. Clients must mask (`mask = Some(key)`).
pub(crate) fn encode_frame(opcode: u8, payload: &[u8], mask: Option<[u8; 4]>) -> Vec<u8> {
    let mut out = Vec::with_capacity(payload.len() + 14);
    out.push(0x80 | (opcode & 0x0f));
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

/// Parses one frame from the start of `buf`: `Ok(None)` if more bytes are
/// needed, else the frame and the number of bytes it used.
pub(crate) fn parse_frame(buf: &[u8]) -> Result<Option<(Frame, usize)>, String> {
    if buf.len() < 2 {
        return Ok(None);
    }
    let fin = buf[0] & 0x80 != 0;
    if buf[0] & 0x70 != 0 {
        return Err("unexpected WebSocket extension bits".into());
    }
    let opcode = buf[0] & 0x0f;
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
    if len > 1 << 31 {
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
            payload,
        },
        end,
    )))
}

/// A blocking WebSocket client connection.
#[derive(Debug)]
pub(crate) struct WebSocket {
    stream: TcpStream,
    buf: Vec<u8>,
    seed: u64,
}

fn seed() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0x1234_5678, |d| d.as_nanos() as u64)
        | 1
}

impl WebSocket {
    /// Connects to `ws://host:port/path`.
    pub(crate) fn connect(url: &str, timeout: Duration) -> Result<WebSocket, String> {
        let rest = url
            .strip_prefix("ws://")
            .ok_or_else(|| format!("not a ws:// URL: {url}"))?;
        let (authority, path) = rest.split_at(rest.find('/').unwrap_or(rest.len()));
        let path = if path.is_empty() { "/" } else { path };
        let addr = std::net::ToSocketAddrs::to_socket_addrs(authority)
            .map_err(|e| format!("cannot resolve {authority}: {e}"))?
            .next()
            .ok_or_else(|| format!("cannot resolve {authority}"))?;
        let mut stream = TcpStream::connect_timeout(&addr, timeout)
            .map_err(|e| format!("cannot connect to {authority}: {e}"))?;
        let _ = stream.set_nodelay(true);
        let mut seed = seed();
        let key: Vec<u8> = (0..16).map(|_| next_rand(&mut seed) as u8).collect();
        let request = format!(
            "GET {path} HTTP/1.1\r\nHost: {authority}\r\nUpgrade: websocket\r\n\
             Connection: Upgrade\r\nSec-WebSocket-Key: {}\r\nSec-WebSocket-Version: 13\r\n\r\n",
            base64_encode(&key)
        );
        stream
            .write_all(request.as_bytes())
            .map_err(|e| format!("WebSocket handshake: {e}"))?;
        stream
            .set_read_timeout(Some(timeout))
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
        let status = head.lines().next().unwrap_or_default();
        if !status.contains(" 101 ") {
            return Err(format!("WebSocket handshake refused: {status}"));
        }
        buf.drain(..head_end);
        Ok(WebSocket { stream, buf, seed })
    }

    /// Sends a text message.
    pub(crate) fn send_text(&mut self, text: &str) -> Result<(), String> {
        self.send(1, text.as_bytes())
    }

    fn send(&mut self, opcode: u8, payload: &[u8]) -> Result<(), String> {
        let key = (next_rand(&mut self.seed) as u32).to_be_bytes();
        self.stream
            .write_all(&encode_frame(opcode, payload, Some(key)))
            .map_err(|e| format!("WebSocket send: {e}"))
    }

    /// Receives the next text message, waiting until `deadline`.
    /// `Ok(None)` on timeout.
    pub(crate) fn recv_text(&mut self, deadline: Instant) -> Result<Option<String>, String> {
        let mut message: Vec<u8> = Vec::new();
        let mut chunk = vec![0u8; 256 * 1024];
        loop {
            while let Some((frame, used)) = parse_frame(&self.buf)? {
                self.buf.drain(..used);
                match frame.opcode {
                    0..=2 => {
                        message.extend_from_slice(&frame.payload);
                        if frame.fin {
                            return Ok(Some(String::from_utf8_lossy(&message).into_owned()));
                        }
                    }
                    8 => return Err("WebSocket closed by peer".into()),
                    9 => self.send(10, &frame.payload)?,
                    _ => {}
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
}

fn next_rand(state: &mut u64) -> u64 {
    // xorshift64*: masking keys need not be cryptographic on loopback.
    *state ^= *state >> 12;
    *state ^= *state << 25;
    *state ^= *state >> 27;
    state.wrapping_mul(0x2545_f491_4f6c_dd1d)
}

// --------------------------------------------------------------------- CDP

/// A parsed CDP message.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Incoming {
    /// The reply to a command.
    Response {
        id: u64,
        result: Result<Value, String>,
    },
    /// An event (`sessionId` set for events of attached targets).
    Event {
        method: String,
        params: Value,
        session: Option<String>,
    },
}

/// Parses one CDP message.
pub(crate) fn parse_message(text: &str) -> Result<Incoming, String> {
    let v: Value = serde_json::from_str(text).map_err(|e| format!("bad CDP JSON: {e}"))?;
    if let Some(id) = v.get("id").and_then(Value::as_u64) {
        let result = match v.get("error") {
            Some(err) => Err(format!(
                "{} ({})",
                err.get("message")
                    .and_then(Value::as_str)
                    .unwrap_or("error"),
                err.get("code").and_then(Value::as_i64).unwrap_or(0)
            )),
            None => Ok(v.get("result").cloned().unwrap_or(Value::Null)),
        };
        return Ok(Incoming::Response { id, result });
    }
    if let Some(method) = v.get("method").and_then(Value::as_str) {
        return Ok(Incoming::Event {
            method: method.to_owned(),
            params: v.get("params").cloned().unwrap_or(Value::Null),
            session: v
                .get("sessionId")
                .and_then(Value::as_str)
                .map(str::to_owned),
        });
    }
    Err(format!("unrecognized CDP message: {}", truncate(text, 200)))
}

fn truncate(s: &str, n: usize) -> &str {
    match s.char_indices().nth(n) {
        Some((i, _)) => &s[..i],
        None => s,
    }
}

/// Builds a command message.
pub(crate) fn command(id: u64, method: &str, params: Value, session: Option<&str>) -> String {
    let mut msg = json!({ "id": id, "method": method, "params": params });
    if let Some(s) = session {
        msg["sessionId"] = json!(s);
    }
    msg.to_string()
}

/// A CDP connection to the browser endpoint (flattened sessions).
#[derive(Debug)]
pub(crate) struct Cdp {
    ws: WebSocket,
    next_id: u64,
    events: VecDeque<(String, Value, Option<String>)>,
}

/// Most events kept while waiting for replies.
const MAX_QUEUED_EVENTS: usize = 2000;

impl Cdp {
    pub(crate) fn connect(url: &str) -> Result<Cdp, String> {
        Ok(Cdp {
            ws: WebSocket::connect(url, Duration::from_secs(10))?,
            next_id: 1,
            events: VecDeque::new(),
        })
    }

    /// Sends a command and waits for its reply.
    pub(crate) fn call(
        &mut self,
        method: &str,
        params: Value,
        session: Option<&str>,
        timeout: Duration,
    ) -> Result<Value, String> {
        let id = self.next_id;
        self.next_id += 1;
        self.ws.send_text(&command(id, method, params, session))?;
        let deadline = Instant::now() + timeout;
        loop {
            let Some(text) = self.ws.recv_text(deadline)? else {
                return Err(format!("{method}: timed out after {timeout:?}"));
            };
            match parse_message(&text)? {
                Incoming::Response { id: got, result } if got == id => {
                    return result.map_err(|e| format!("{method}: {e}"));
                }
                Incoming::Response { .. } => {}
                Incoming::Event {
                    method,
                    params,
                    session,
                } => self.queue(method, params, session),
            }
        }
    }

    fn queue(&mut self, method: String, params: Value, session: Option<String>) {
        if self.events.len() >= MAX_QUEUED_EVENTS {
            self.events.pop_front();
        }
        self.events.push_back((method, params, session));
    }

    /// Forgets queued events.
    pub(crate) fn clear_events(&mut self) {
        self.events.clear();
    }

    /// Waits for an event named `method` (of `session`, if given).
    pub(crate) fn wait_event(
        &mut self,
        method: &str,
        session: Option<&str>,
        timeout: Duration,
    ) -> Result<Value, String> {
        let matches = |m: &str, s: &Option<String>| {
            m == method && (session.is_none() || s.as_deref() == session)
        };
        if let Some(i) = self.events.iter().position(|(m, _, s)| matches(m, s)) {
            let (_, params, _) = self.events.remove(i).expect("index is valid");
            return Ok(params);
        }
        let deadline = Instant::now() + timeout;
        loop {
            let Some(text) = self.ws.recv_text(deadline)? else {
                return Err(format!("timed out waiting for {method}"));
            };
            if let Incoming::Event {
                method: m,
                params,
                session: s,
            } = parse_message(&text)?
            {
                if matches(&m, &s) {
                    return Ok(params);
                }
                self.queue(m, params, s);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base64_round_trip() {
        for data in [&b""[..], b"f", b"fo", b"foo", b"foob", b"fooba", b"foobar"] {
            let enc = base64_encode(data);
            assert_eq!(base64_decode(&enc).unwrap(), data);
        }
        assert_eq!(base64_encode(b"foobar"), "Zm9vYmFy");
        assert_eq!(base64_encode(b"fo"), "Zm8=");
        assert_eq!(base64_decode("Zm8").unwrap(), b"fo");
        assert!(base64_decode("Zm8*").is_err());
    }

    #[test]
    fn frames_round_trip() {
        for len in [0usize, 5, 125, 126, 300, 70_000] {
            let payload: Vec<u8> = (0..len).map(|i| i as u8).collect();
            let enc = encode_frame(1, &payload, Some([1, 2, 3, 4]));
            let (frame, used) = parse_frame(&enc).unwrap().unwrap();
            assert_eq!(used, enc.len());
            assert!(frame.fin);
            assert_eq!(frame.opcode, 1);
            assert_eq!(frame.payload, payload);
            // Every truncation asks for more bytes.
            assert_eq!(parse_frame(&enc[..enc.len() - 1]).unwrap(), None);
        }
        // Unmasked server frame.
        let enc = encode_frame(2, b"hi", None);
        assert_eq!(enc, [0x82, 2, b'h', b'i']);
        assert_eq!(parse_frame(&enc).unwrap().unwrap().0.payload, b"hi");
        assert!(parse_frame(&[0xc1, 0]).is_err());
    }

    #[test]
    fn parses_cdp_messages() {
        assert_eq!(
            parse_message(r#"{"id":3,"result":{"frameId":"F"}}"#).unwrap(),
            Incoming::Response {
                id: 3,
                result: Ok(json!({"frameId": "F"}))
            }
        );
        assert_eq!(
            parse_message(r#"{"id":4,"error":{"code":-32000,"message":"No target"}}"#).unwrap(),
            Incoming::Response {
                id: 4,
                result: Err("No target (-32000)".into())
            }
        );
        assert_eq!(
            parse_message(
                r#"{"method":"Page.loadEventFired","params":{"timestamp":1.5},"sessionId":"S"}"#
            )
            .unwrap(),
            Incoming::Event {
                method: "Page.loadEventFired".into(),
                params: json!({"timestamp": 1.5}),
                session: Some("S".into())
            }
        );
        assert!(parse_message("{}").is_err());
        assert!(parse_message("nope").is_err());
        let cmd: Value =
            serde_json::from_str(&command(7, "Page.enable", json!({}), Some("S"))).unwrap();
        assert_eq!(cmd["id"], 7);
        assert_eq!(cmd["sessionId"], "S");
        assert!(!command(1, "X", json!({}), None).contains("sessionId"));
    }
}
