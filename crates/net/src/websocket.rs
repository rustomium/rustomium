//! WebSocket connections (RFC 6455) for the WebSockets API
//! (<https://websockets.spec.whatwg.org/>), owned by the network service.
//!
//! Renderers have no sockets: `new WebSocket()` becomes a
//! [`ToNetwork::WebSocketOpen`](crate::ToNetwork::WebSocketOpen) on the
//! renderer's site-locked connection and the service runs the connection
//! (see [`crate::protocol`] for the messages):
//!
//! - **Handshake** (Fetch "obtain a WebSocket connection", RFC 6455 §4):
//!   an HTTP/1.1 `GET` with `Upgrade: websocket` over the service's own
//!   connector (DNS, connect timeout, rustls with the OS verifier), with
//!   the `Origin` the site lock allows (a foreign claim is a lock
//!   violation, as for fetches), cookies only for URLs of the locked site
//!   (third-party cookies blocked; `Set-Cookie` on the handshake response
//!   is stored under the same rule), no redirects, no extensions offered.
//!   The response must be `101` with `Upgrade`/`Connection` and the right
//!   `Sec-WebSocket-Accept`; a subprotocol must be one that was offered,
//!   and is required when any was offered.
//! - **Policy**: `ws:`/`wss:` only, no fragments, the Fetch bad ports are
//!   refused, and a connection locked to an `https:` site cannot open
//!   `ws:` (mixed content; the renderer throws a `SecurityError` first).
//! - **Framing** ([`encode_frame`], [`FrameDecoder`]): client frames are
//!   masked with fresh random keys, server frames must not be; fragmented
//!   messages are reassembled up to [`MAX_MESSAGE`]; text must be UTF-8;
//!   pings are answered by the service; protocol errors fail the
//!   connection with the RFC's close codes (1002, 1007, 1009).
//! - **Backpressure**: a socket only reads from the network while its
//!   consumer has credit ([`RECEIVE_WINDOW`], replenished with
//!   [`ToNetwork::Credit`](crate::ToNetwork::Credit) as the page handles
//!   messages), so TCP flow control slows a fast server down instead of
//!   filling memory; data queued for sending is capped at
//!   [`MAX_SEND_QUEUE`] (more fails the connection).
//! - **Closing**: the closing handshake echoes the server's close frame or
//!   waits up to [`CLOSE_TIMEOUT`] for the server's answer to ours; a
//!   connection that ends otherwise closes with 1006 (not clean).

#[cfg(feature = "http")]
use crate::auth::base64;

/// The GUID of RFC 6455 §1.3 appended to the key for `Sec-WebSocket-Accept`.
const GUID: &str = "258EAFA5-E914-47DA-95CA-C5AB0DC85B11";

/// Largest message (text or binary) sent or received; larger incoming
/// messages fail the connection with 1009.
pub const MAX_MESSAGE: usize = 32 * 1024 * 1024;
/// Bytes of messages the service delivers before the consumer grants more.
pub const RECEIVE_WINDOW: u64 = 8 * 1024 * 1024;
/// Data a consumer may have queued for sending in the service; more fails
/// the connection (the renderer caps `bufferedAmount` below this).
pub const MAX_SEND_QUEUE: u64 = 2 * MAX_MESSAGE as u64;
/// WebSockets one renderer connection may have open at once.
pub const MAX_SOCKETS_PER_CONNECTION: usize = 256;
/// Longest close reason (RFC 6455 §5.5: control payloads are at most 125
/// bytes, two of which are the code).
pub const MAX_CLOSE_REASON: usize = 123;
/// Subprotocols one request may offer.
pub const MAX_PROTOCOLS: usize = 64;
/// How long the closing handshake waits for the server.
pub const CLOSE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

/// A frame's opcode (RFC 6455 §5.2).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Opcode {
    /// A continuation of a fragmented message.
    Continuation,
    /// A text message (UTF-8).
    Text,
    /// A binary message.
    Binary,
    /// Close.
    Close,
    /// Ping.
    Ping,
    /// Pong.
    Pong,
}

impl Opcode {
    fn bits(self) -> u8 {
        match self {
            Opcode::Continuation => 0x0,
            Opcode::Text => 0x1,
            Opcode::Binary => 0x2,
            Opcode::Close => 0x8,
            Opcode::Ping => 0x9,
            Opcode::Pong => 0xA,
        }
    }

    fn from_bits(b: u8) -> Option<Opcode> {
        Some(match b {
            0x0 => Opcode::Continuation,
            0x1 => Opcode::Text,
            0x2 => Opcode::Binary,
            0x8 => Opcode::Close,
            0x9 => Opcode::Ping,
            0xA => Opcode::Pong,
            _ => return None,
        })
    }

    /// Whether this is a control frame (close, ping, pong).
    pub fn is_control(self) -> bool {
        matches!(self, Opcode::Close | Opcode::Ping | Opcode::Pong)
    }
}

/// One decoded frame.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Frame {
    /// The final fragment of a message.
    pub fin: bool,
    /// The opcode.
    pub opcode: Opcode,
    /// The (unmasked) payload.
    pub payload: Vec<u8>,
}

/// Why a peer's frames are unacceptable: the close code to fail the
/// connection with and a description.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FrameError {
    /// RFC 6455 §7.4.1 status code (1002 protocol error, 1007 invalid
    /// data, 1009 too big).
    pub code: u16,
    /// What was wrong.
    pub reason: String,
}

impl FrameError {
    fn protocol(reason: impl Into<String>) -> FrameError {
        FrameError {
            code: 1002,
            reason: reason.into(),
        }
    }
}

impl std::fmt::Display for FrameError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} ({})", self.reason, self.code)
    }
}

/// Appends a frame to `out`. Clients pass a `mask` (RFC 6455 §5.3: every
/// client frame is masked with a fresh key); servers pass `None`.
pub fn encode_frame(
    out: &mut Vec<u8>,
    fin: bool,
    opcode: Opcode,
    payload: &[u8],
    mask: Option<[u8; 4]>,
) {
    out.push(if fin { 0x80 } else { 0 } | opcode.bits());
    let mask_bit = if mask.is_some() { 0x80 } else { 0 };
    let len = payload.len();
    if len < 126 {
        out.push(mask_bit | len as u8);
    } else if let Ok(len) = u16::try_from(len) {
        out.push(mask_bit | 126);
        out.extend_from_slice(&len.to_be_bytes());
    } else {
        out.push(mask_bit | 127);
        out.extend_from_slice(&(len as u64).to_be_bytes());
    }
    match mask {
        Some(key) => {
            out.extend_from_slice(&key);
            out.extend(payload.iter().enumerate().map(|(i, b)| b ^ key[i % 4]));
        }
        None => out.extend_from_slice(payload),
    }
}

/// The payload of a close frame: the code (none for 1005) and the reason.
pub fn close_payload(code: Option<u16>, reason: &str) -> Vec<u8> {
    let Some(code) = code else {
        return Vec::new();
    };
    let mut p = code.to_be_bytes().to_vec();
    let mut end = reason.len().min(MAX_CLOSE_REASON);
    while !reason.is_char_boundary(end) {
        end -= 1;
    }
    p.extend_from_slice(&reason.as_bytes()[..end]);
    p
}

/// Whether a peer may send `code` in a close frame (RFC 6455 §7.4).
pub fn is_valid_received_close_code(code: u16) -> bool {
    matches!(code, 1000..=1003 | 1007..=1014 | 3000..=4999)
}

/// Whether a script may close with `code` (WebSockets `close()`: 1000 or
/// 3000–4999).
pub fn is_valid_script_close_code(code: u16) -> bool {
    code == 1000 || (3000..=4999).contains(&code)
}

/// Parses a close frame's payload: `(code, reason)`, 1005 when it has no
/// code.
pub fn parse_close(payload: &[u8]) -> Result<(u16, String), FrameError> {
    match payload {
        [] => Ok((1005, String::new())),
        [_] => Err(FrameError::protocol("close frame with a one-byte payload")),
        [a, b, rest @ ..] => {
            let code = u16::from_be_bytes([*a, *b]);
            if !is_valid_received_close_code(code) {
                return Err(FrameError::protocol(format!("invalid close code {code}")));
            }
            let reason = std::str::from_utf8(rest).map_err(|_| FrameError {
                code: 1007,
                reason: "close reason is not UTF-8".into(),
            })?;
            Ok((code, reason.to_owned()))
        }
    }
}

/// Decodes the frames a server sends (unmasked). Feed bytes with
/// [`FrameDecoder::push`], take frames with [`FrameDecoder::next_frame`].
#[derive(Debug, Default)]
pub struct FrameDecoder {
    buf: Vec<u8>,
    start: usize,
    /// Accept masked frames (a server reading client frames).
    expect_masked: bool,
}

impl FrameDecoder {
    /// A decoder for frames from a server.
    pub fn new() -> FrameDecoder {
        FrameDecoder::default()
    }

    /// A decoder for frames from a client (masked), for servers and tests.
    pub fn for_server() -> FrameDecoder {
        FrameDecoder {
            expect_masked: true,
            ..FrameDecoder::default()
        }
    }

    /// Adds received bytes.
    pub fn push(&mut self, data: &[u8]) {
        if self.start > 0 && self.start == self.buf.len() {
            self.buf.clear();
            self.start = 0;
        } else if self.start > 64 * 1024 {
            self.buf.drain(..self.start);
            self.start = 0;
        }
        self.buf.extend_from_slice(data);
    }

    /// Bytes buffered but not yet decoded.
    pub fn buffered(&self) -> usize {
        self.buf.len() - self.start
    }

    /// The next complete frame, `Ok(None)` if more bytes are needed.
    pub fn next_frame(&mut self) -> Result<Option<Frame>, FrameError> {
        let b = &self.buf[self.start..];
        if b.len() < 2 {
            return Ok(None);
        }
        let fin = b[0] & 0x80 != 0;
        if b[0] & 0x70 != 0 {
            return Err(FrameError::protocol(
                "reserved bits set (no extension was negotiated)",
            ));
        }
        let opcode = Opcode::from_bits(b[0] & 0x0F)
            .ok_or_else(|| FrameError::protocol(format!("unknown opcode {:#x}", b[0] & 0x0F)))?;
        let masked = b[1] & 0x80 != 0;
        if masked != self.expect_masked {
            return Err(FrameError::protocol(if masked {
                "a server must not mask its frames"
            } else {
                "a client must mask its frames"
            }));
        }
        let (len, mut at) = match b[1] & 0x7F {
            126 => {
                if b.len() < 4 {
                    return Ok(None);
                }
                (u64::from(u16::from_be_bytes([b[2], b[3]])), 4)
            }
            127 => {
                if b.len() < 10 {
                    return Ok(None);
                }
                let mut n = [0u8; 8];
                n.copy_from_slice(&b[2..10]);
                let len = u64::from_be_bytes(n);
                if len >> 63 != 0 {
                    return Err(FrameError::protocol("payload length with the top bit set"));
                }
                (len, 10)
            }
            n => (u64::from(n), 2),
        };
        if opcode.is_control() && (len > 125 || !fin) {
            return Err(FrameError::protocol(
                "oversized or fragmented control frame",
            ));
        }
        if len > MAX_MESSAGE as u64 {
            return Err(FrameError {
                code: 1009,
                reason: format!("frame of {len} bytes exceeds the {MAX_MESSAGE}-byte limit"),
            });
        }
        let key = if masked {
            if b.len() < at + 4 {
                return Ok(None);
            }
            let k = [b[at], b[at + 1], b[at + 2], b[at + 3]];
            at += 4;
            Some(k)
        } else {
            None
        };
        let len = len as usize;
        if b.len() < at + len {
            return Ok(None);
        }
        let mut payload = b[at..at + len].to_vec();
        if let Some(k) = key {
            for (i, x) in payload.iter_mut().enumerate() {
                *x ^= k[i % 4];
            }
        }
        self.start += at + len;
        Ok(Some(Frame {
            fin,
            opcode,
            payload,
        }))
    }
}

/// A complete message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Assembled {
    /// A data message.
    Message(crate::protocol::WebSocketMessage),
    /// A control frame (handled by the caller).
    Control(Frame),
}

/// Reassembles fragmented messages from frames (RFC 6455 §5.4).
#[derive(Debug, Default)]
pub struct MessageAssembler {
    kind: Option<Opcode>,
    data: Vec<u8>,
}

impl MessageAssembler {
    /// Adds a frame; returns a message once its last fragment arrived, or
    /// a control frame at once.
    pub fn add(&mut self, frame: Frame) -> Result<Option<Assembled>, FrameError> {
        use crate::protocol::WebSocketMessage;
        if frame.opcode.is_control() {
            return Ok(Some(Assembled::Control(frame)));
        }
        match (frame.opcode, self.kind) {
            (Opcode::Continuation, None) => {
                return Err(FrameError::protocol("continuation frame without a message"));
            }
            (Opcode::Continuation, Some(_)) => {}
            (_, Some(_)) => {
                return Err(FrameError::protocol(
                    "new message before the previous one ended",
                ));
            }
            (op, None) => self.kind = Some(op),
        }
        if self.data.len() + frame.payload.len() > MAX_MESSAGE {
            return Err(FrameError {
                code: 1009,
                reason: format!("message exceeds the {MAX_MESSAGE}-byte limit"),
            });
        }
        if self.data.is_empty() {
            self.data = frame.payload;
        } else {
            self.data.extend_from_slice(&frame.payload);
        }
        if !frame.fin {
            return Ok(None);
        }
        let data = std::mem::take(&mut self.data);
        Ok(Some(Assembled::Message(match self.kind.take() {
            Some(Opcode::Text) => {
                WebSocketMessage::Text(String::from_utf8(data).map_err(|_| FrameError {
                    code: 1007,
                    reason: "text message is not UTF-8".into(),
                })?)
            }
            _ => WebSocketMessage::Binary(data),
        })))
    }
}

#[cfg(feature = "http")]
/// `Sec-WebSocket-Accept` for `key` (RFC 6455 §4.2.2).
pub fn accept_key(key: &str) -> String {
    let digest = ring::digest::digest(
        &ring::digest::SHA1_FOR_LEGACY_USE_ONLY,
        format!("{key}{GUID}").as_bytes(),
    );
    base64(digest.as_ref())
}

/// <https://fetch.spec.whatwg.org/#bad-port>
pub fn is_bad_port(port: u16) -> bool {
    const BAD: &[u16] = &[
        0, 1, 7, 9, 11, 13, 15, 17, 19, 20, 21, 22, 23, 25, 37, 42, 43, 53, 69, 77, 79, 87, 95,
        101, 102, 103, 104, 109, 110, 111, 113, 115, 117, 119, 123, 135, 137, 139, 143, 161, 179,
        389, 427, 465, 512, 513, 514, 515, 526, 530, 531, 532, 540, 548, 554, 556, 563, 587, 601,
        636, 989, 990, 993, 995, 1719, 1720, 1723, 2049, 3659, 4045, 4190, 5060, 5061, 6000, 6566,
        6665, 6666, 6667, 6668, 6669, 6679, 6697, 10080,
    ];
    BAD.contains(&port)
}

/// Whether `token` is a valid subprotocol name (an HTTP token).
pub fn is_valid_protocol(token: &str) -> bool {
    !token.is_empty()
        && token.len() <= 256
        && token
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&b))
}

/// Checks a WebSocket URL: `ws:`/`wss:`, no fragment, no bad port. Returns
/// the equivalent `http:`/`https:` URL (used for the request, cookies and
/// the site lock).
pub fn http_url_for(url: &str) -> Result<rustomium_url::Url, String> {
    let u = rustomium_url::Url::parse(url).map_err(|_| format!("invalid URL '{url}'"))?;
    let scheme = match u.scheme() {
        "ws" => "http",
        "wss" => "https",
        s => return Err(format!("the URL's scheme must be 'ws' or 'wss', not '{s}'")),
    };
    if u.fragment().is_some() {
        return Err("the URL contains a fragment identifier".into());
    }
    let port = u.port().unwrap_or(if scheme == "https" { 443 } else { 80 });
    if is_bad_port(port) {
        return Err(format!("the port {port} is not allowed"));
    }
    let rest = &u.href()[u.scheme().len()..];
    rustomium_url::Url::parse(&format!("{scheme}{rest}"))
        .map_err(|_| format!("invalid URL '{url}'"))
}

#[cfg(feature = "http")]
/// The value of response header `name` as a list of comma-separated,
/// trimmed, non-empty items (all occurrences).
fn header_items(headers: &crate::headers::Headers, name: &str) -> Vec<String> {
    headers
        .get_combined(name)
        .map(|v| {
            v.split(',')
                .map(|s| s.trim().to_owned())
                .filter(|s| !s.is_empty())
                .collect()
        })
        .unwrap_or_default()
}

#[cfg(feature = "http")]
/// Checks the server's handshake response (RFC 6455 §4.1 steps 1–6 and
/// Fetch "obtain a WebSocket connection"). Returns the subprotocol.
pub fn check_handshake(
    status: u16,
    headers: &crate::headers::Headers,
    key: &str,
    protocols: &[String],
) -> Result<String, String> {
    if status != 101 {
        return Err(format!(
            "Error during WebSocket handshake: Unexpected response code: {status}"
        ));
    }
    let upgrade = headers.get_combined("upgrade").unwrap_or_default();
    if !upgrade.trim().eq_ignore_ascii_case("websocket") {
        return Err(
            "Error during WebSocket handshake: 'Upgrade' header is missing or wrong".into(),
        );
    }
    if !header_items(headers, "connection")
        .iter()
        .any(|t| t.eq_ignore_ascii_case("upgrade"))
    {
        return Err(
            "Error during WebSocket handshake: 'Connection' header is missing or wrong".into(),
        );
    }
    let accept = headers
        .get_combined("sec-websocket-accept")
        .unwrap_or_default();
    if accept.trim() != accept_key(key) {
        return Err(
            "Error during WebSocket handshake: Incorrect 'Sec-WebSocket-Accept' header value"
                .into(),
        );
    }
    // No extension was offered, so none may be used.
    if !header_items(headers, "sec-websocket-extensions").is_empty() {
        return Err(
            "Error during WebSocket handshake: the server selected an extension that was not offered"
                .into(),
        );
    }
    let chosen = header_items(headers, "sec-websocket-protocol");
    match chosen.as_slice() {
        [] if protocols.is_empty() => Ok(String::new()),
        [] => Err("Error during WebSocket handshake: Sent non-empty 'Sec-WebSocket-Protocol' header but no response was received".into()),
        [p] if protocols.iter().any(|o| o == p) => Ok(p.clone()),
        _ => Err("Error during WebSocket handshake: 'Sec-WebSocket-Protocol' header value is not one that was offered".into()),
    }
}

#[cfg(feature = "http")]
pub(crate) use connection::{Command, Ended, Event, Inputs, run};

#[cfg(feature = "http")]
mod connection {
    //! The socket task of one WebSocket.

    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::{Arc, PoisonError};
    use std::time::SystemTime;

    use bytes::Bytes;
    use http_body_util::Full;
    use hyper_util::rt::TokioIo;
    use ring::rand::SecureRandom;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::sync::mpsc;

    use super::*;
    use crate::cookies::CookieSource;
    use crate::fetch::FetchContext;
    use crate::flow::FlowGate;
    use crate::headers::Headers;
    use crate::http::{classify, request_uri};
    use crate::protocol::{WebSocketMessage, WebSocketRequest};
    use crate::site_lock::SiteLock;

    /// What the client asked of a running socket.
    #[derive(Debug)]
    pub(crate) enum Command {
        Send(WebSocketMessage),
        Close {
            code: Option<u16>,
            reason: String,
        },
        /// The client overflowed its send queue.
        Fail(String),
    }

    /// What a socket reports (besides its end, the task's result).
    #[derive(Debug)]
    pub(crate) enum Event {
        Opened {
            protocol: String,
            extensions: String,
        },
        Message(WebSocketMessage),
        Sent(u64),
        /// The handshake request that was sent (for observers).
        Request(Headers),
        /// The handshake response (for observers).
        Response {
            status: u16,
            headers: Headers,
        },
        /// A frame was sent or received (for observers): opcode, sent,
        /// payload.
        Frame(u8, bool, Vec<u8>),
    }

    /// What drives a socket besides its request.
    pub(crate) struct Inputs {
        /// The client's commands.
        pub(crate) commands: mpsc::UnboundedReceiver<Command>,
        /// Bytes queued for sending (decremented as they are written).
        pub(crate) queued: Arc<AtomicU64>,
        /// Receive credit.
        pub(crate) gate: Arc<FlowGate>,
        /// Report frames to an observer.
        pub(crate) observe: bool,
    }

    /// How a socket ended.
    #[derive(Debug)]
    pub(crate) struct Ended {
        pub(crate) code: u16,
        pub(crate) reason: String,
        pub(crate) clean: bool,
        /// Set when the connection failed (an `error` event fires).
        pub(crate) error: Option<String>,
    }

    impl Ended {
        fn failed(error: impl Into<String>) -> Ended {
            Ended {
                code: 1006,
                reason: String::new(),
                clean: false,
                error: Some(error.into()),
            }
        }
    }

    fn random<const N: usize>() -> [u8; N] {
        let mut b = [0u8; N];
        // The system RNG does not fail on supported platforms; a failure
        // leaves zeros, which only weakens masking (not a secret).
        let _ = ring::rand::SystemRandom::new().fill(&mut b);
        b
    }

    type Io = TokioIo<hyper::upgrade::Upgraded>;

    /// The part of a payload observers see.
    fn observed(payload: &[u8]) -> Vec<u8> {
        payload[..payload
            .len()
            .min(crate::protocol::MAX_OBSERVED_REQUEST_BODY)]
            .to_vec()
    }

    async fn write_frame(
        io: &mut Io,
        opcode: Opcode,
        payload: &[u8],
        emit: &mut (dyn FnMut(Event) -> bool + Send),
        observe: bool,
    ) -> std::io::Result<()> {
        let mut out = Vec::with_capacity(payload.len() + 14);
        encode_frame(&mut out, true, opcode, payload, Some(random::<4>()));
        io.write_all(&out).await?;
        io.flush().await?;
        if observe {
            emit(Event::Frame(opcode.bits(), true, observed(payload)));
        }
        Ok(())
    }

    /// Runs one WebSocket: handshake, then frames until it closes. The
    /// request passed validation and the site lock's origin check.
    pub(crate) async fn run(
        ctx: &FetchContext,
        request: WebSocketRequest,
        lock: Option<&crate::site_lock::BoundLock>,
        inputs: Inputs,
        emit: &mut (dyn FnMut(Event) -> bool + Send),
    ) -> Ended {
        let Inputs {
            mut commands,
            queued,
            gate,
            observe,
        } = inputs;
        let mut io = match handshake(ctx, &request, lock, &mut commands, emit).await {
            Ok(io) => io,
            Err(e) => return e,
        };
        let mut decoder = FrameDecoder::new();
        let mut assembler = MessageAssembler::default();
        let mut buf = vec![0u8; 64 * 1024];
        // Our close frame went out (code, reason) and when.
        let mut close_sent: Option<tokio::time::Instant> = None;
        let fail = |code: u16, reason: String| (Some(code), reason);
        loop {
            // Decode what is buffered before reading more.
            let mut failure = None;
            loop {
                let frame = match decoder.next_frame() {
                    Ok(Some(f)) => f,
                    Ok(None) => break,
                    Err(e) => {
                        failure = Some(fail(e.code, e.reason));
                        break;
                    }
                };
                if observe {
                    emit(Event::Frame(
                        frame.opcode.bits(),
                        false,
                        observed(&frame.payload),
                    ));
                }
                match assembler.add(frame) {
                    Ok(None) => {}
                    Ok(Some(Assembled::Message(m))) => {
                        if close_sent.is_some() {
                            // After our close frame, data is discarded.
                            continue;
                        }
                        let len = match &m {
                            WebSocketMessage::Text(t) => t.len(),
                            WebSocketMessage::Binary(b) => b.len(),
                        };
                        gate.consume(len.max(1));
                        if !emit(Event::Message(m)) {
                            return Ended::failed("the client went away");
                        }
                    }
                    Ok(Some(Assembled::Control(f))) => match f.opcode {
                        Opcode::Ping => {
                            if close_sent.is_none()
                                && write_frame(&mut io, Opcode::Pong, &f.payload, emit, observe)
                                    .await
                                    .is_err()
                            {
                                return Ended::failed("the connection broke");
                            }
                        }
                        Opcode::Close => {
                            let (code, reason) = match parse_close(&f.payload) {
                                Ok(c) => c,
                                Err(e) => {
                                    failure = Some(fail(e.code, e.reason));
                                    break;
                                }
                            };
                            if close_sent.is_none() {
                                let echo = if code == 1005 { None } else { Some(code) };
                                let _ = write_frame(
                                    &mut io,
                                    Opcode::Close,
                                    &close_payload(echo, ""),
                                    emit,
                                    observe,
                                )
                                .await;
                            }
                            let _ = io.shutdown().await;
                            return Ended {
                                code,
                                reason,
                                clean: true,
                                error: None,
                            };
                        }
                        _ => {}
                    },
                    Err(e) => {
                        failure = Some(fail(e.code, e.reason));
                        break;
                    }
                }
            }
            if let Some((code, reason)) = failure {
                // Fail the WebSocket connection (RFC 6455 §7.1.7).
                let _ = write_frame(
                    &mut io,
                    Opcode::Close,
                    &close_payload(code, ""),
                    emit,
                    observe,
                )
                .await;
                let _ = io.shutdown().await;
                return Ended::failed(format!(
                    "Could not decode a text frame as UTF-8 or protocol error: {reason}"
                ));
            }
            let deadline = close_sent.map(|t| t + CLOSE_TIMEOUT);
            tokio::select! {
                biased;
                command = commands.recv() => match command {
                    None => return Ended::failed("cancelled"),
                    Some(Command::Fail(reason)) => {
                        let _ = write_frame(&mut io, Opcode::Close, &close_payload(Some(1008), ""), emit, observe).await;
                        return Ended::failed(reason);
                    }
                    Some(Command::Send(m)) => {
                        if close_sent.is_some() {
                            continue;
                        }
                        let (op, data): (Opcode, &[u8]) = match &m {
                            WebSocketMessage::Text(t) => (Opcode::Text, t.as_bytes()),
                            WebSocketMessage::Binary(b) => (Opcode::Binary, b),
                        };
                        let len = data.len() as u64;
                        if write_frame(&mut io, op, data, emit, observe).await.is_err() {
                            return Ended::failed("the connection broke");
                        }
                        queued.fetch_sub(len.min(queued.load(Ordering::Acquire)), Ordering::AcqRel);
                        if !emit(Event::Sent(len)) {
                            return Ended::failed("the client went away");
                        }
                    }
                    Some(Command::Close { code, reason }) => {
                        if close_sent.is_none() {
                            if write_frame(&mut io, Opcode::Close, &close_payload(code, &reason), emit, observe)
                                .await
                                .is_err()
                            {
                                return Ended::failed("the connection broke");
                            }
                            close_sent = Some(tokio::time::Instant::now());
                        }
                    }
                },
                () = async {
                    match deadline {
                        Some(d) => tokio::time::sleep_until(d).await,
                        None => std::future::pending().await,
                    }
                } => {
                    // The server never answered our close frame.
                    let _ = io.shutdown().await;
                    return Ended { code: 1006, reason: String::new(), clean: false, error: None };
                }
                read = async {
                    // Only read while the consumer has credit (after our
                    // close frame, read regardless to find the answer).
                    if close_sent.is_none() {
                        gate.wait().await;
                    }
                    io.read(&mut buf).await
                } => match read {
                    Ok(0) | Err(_) => {
                        return if close_sent.is_some() {
                            Ended { code: 1006, reason: String::new(), clean: false, error: None }
                        } else {
                            Ended::failed("the connection was closed without a closing handshake")
                        };
                    }
                    Ok(n) => decoder.push(&buf[..n]),
                },
            }
        }
    }

    /// Opens the connection and runs the opening handshake. A close
    /// command meanwhile fails the connection (WebSockets `close()` while
    /// connecting).
    async fn handshake(
        ctx: &FetchContext,
        request: &WebSocketRequest,
        lock: Option<&crate::site_lock::BoundLock>,
        commands: &mut mpsc::UnboundedReceiver<Command>,
        emit: &mut (dyn FnMut(Event) -> bool + Send),
    ) -> Result<Io, Ended> {
        let url = http_url_for(&request.url).map_err(Ended::failed)?;
        // Mixed content: a renderer locked to an https: site cannot open ws:.
        if url.scheme() == "http"
            && lock
                .is_some_and(|l| matches!(&l.lock, SiteLock::Site(s) if s.starts_with("https://")))
        {
            return Err(Ended::failed(
                "an insecure WebSocket connection may not be initiated from a page loaded over HTTPS",
            ));
        }
        let client = ctx
            .ws_client
            .as_ref()
            .map_err(|e| Ended::failed(e.to_string()))?;
        let key = base64(&random::<16>());
        let mut headers = Headers::new();
        headers.append("upgrade", b"websocket");
        headers.append("connection", b"Upgrade");
        headers.append("sec-websocket-key", key.as_bytes());
        headers.append("sec-websocket-version", b"13");
        headers.append(
            "origin",
            request.origin.as_deref().unwrap_or("null").as_bytes(),
        );
        if !request.protocols.is_empty() {
            headers.append(
                "sec-websocket-protocol",
                request.protocols.join(", ").as_bytes(),
            );
        }
        headers.append("user-agent", ctx.config.user_agent.as_bytes());
        headers.append("accept-language", ctx.config.accept_language.as_bytes());
        for (name, value) in crate::metadata::websocket_headers(request.origin.as_deref(), &url) {
            headers.append(name, value.as_bytes());
        }
        headers.append("pragma", b"no-cache");
        headers.append("cache-control", b"no-cache");
        // Credentials mode "include", within the lock's first-party rule.
        let cookies = match lock {
            Some(l) => l.cookie_context(&url),
            None => Some(crate::cookies::CookieContext::default()),
        };
        if let Some(cookie_ctx) = &cookies {
            let cookie = ctx
                .cookies
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .cookie_header_in(&url, CookieSource::Http, SystemTime::now(), cookie_ctx);
            if let Some(c) = cookie {
                headers.append("cookie", c.as_bytes());
            }
        }
        let invalid = |e: &dyn std::fmt::Display| Ended::failed(e.to_string());
        let mut builder = http::Request::builder()
            .method(http::Method::GET)
            .uri(request_uri(&url).map_err(|e| invalid(&e))?);
        for (name, value) in headers.iter() {
            builder = builder.header(name, value);
        }
        let http_request = builder
            .body(Full::new(Bytes::new()))
            .map_err(|e| invalid(&e))?;
        emit(Event::Request(headers));
        let timeout = std::time::Duration::from_millis(ctx.config.request_timeout_ms);
        let response = tokio::select! {
            r = tokio::time::timeout(timeout, client.request(http_request)) => r
                .map_err(|_| Ended::failed("the opening handshake timed out"))?
                .map_err(|e| Ended::failed(classify(&e).to_string()))?,
            c = commands.recv() => {
                return Err(Ended::failed(match c {
                    Some(Command::Close { .. }) => "WebSocket is closed before the connection is established.".to_owned(),
                    Some(Command::Fail(r)) => r,
                    _ => "cancelled".to_owned(),
                }));
            }
        };
        let mut head = Headers::new();
        for (name, value) in response.headers() {
            head.append(name.as_str(), value.as_bytes());
        }
        let status = response.status().as_u16();
        emit(Event::Response {
            status,
            headers: head.clone(),
        });
        if let Some(cookie_ctx) = &cookies {
            let mut jar = ctx.cookies.lock().unwrap_or_else(PoisonError::into_inner);
            let now = SystemTime::now();
            for value in response.headers().get_all(http::header::SET_COOKIE) {
                jar.set_cookie_in(
                    &url,
                    &String::from_utf8_lossy(value.as_bytes()),
                    CookieSource::Http,
                    now,
                    cookie_ctx,
                );
            }
        }
        let protocol =
            check_handshake(status, &head, &key, &request.protocols).map_err(Ended::failed)?;
        let upgraded = tokio::select! {
            u = tokio::time::timeout(timeout, hyper::upgrade::on(response)) => u
                .map_err(|_| Ended::failed("the opening handshake timed out"))?
                .map_err(|e| Ended::failed(format!("the connection could not be upgraded: {e}")))?,
            c = commands.recv() => {
                return Err(Ended::failed(match c {
                    Some(Command::Close { .. }) => "WebSocket is closed before the connection is established.".to_owned(),
                    Some(Command::Fail(r)) => r,
                    _ => "cancelled".to_owned(),
                }));
            }
        };
        if !emit(Event::Opened {
            protocol,
            extensions: String::new(),
        }) {
            return Err(Ended::failed("the client went away"));
        }
        Ok(TokioIo::new(upgraded))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::WebSocketMessage;

    #[cfg(feature = "http")]
    #[test]
    fn accept_key_matches_rfc_6455() {
        // RFC 6455 §1.3.
        assert_eq!(
            accept_key("dGhlIHNhbXBsZSBub25jZQ=="),
            "s3pPLMBiTxaQ9kYGzzhZRbK+xOo="
        );
    }

    #[test]
    fn frames_match_rfc_6455_examples() {
        // §5.7: a single-frame unmasked text message.
        let mut out = Vec::new();
        encode_frame(&mut out, true, Opcode::Text, b"Hello", None);
        assert_eq!(out, [0x81, 0x05, 0x48, 0x65, 0x6c, 0x6c, 0x6f]);
        // A single-frame masked text message.
        out.clear();
        encode_frame(
            &mut out,
            true,
            Opcode::Text,
            b"Hello",
            Some([0x37, 0xfa, 0x21, 0x3d]),
        );
        assert_eq!(
            out,
            [
                0x81, 0x85, 0x37, 0xfa, 0x21, 0x3d, 0x7f, 0x9f, 0x4d, 0x51, 0x58
            ]
        );
        // A fragmented unmasked text message.
        let mut d = FrameDecoder::new();
        d.push(&[0x01, 0x03, 0x48, 0x65, 0x6c, 0x80, 0x02, 0x6c]);
        let mut a = MessageAssembler::default();
        let f1 = d.next_frame().unwrap().unwrap();
        assert!(!f1.fin);
        assert_eq!(a.add(f1).unwrap(), None);
        assert_eq!(d.next_frame().unwrap(), None);
        d.push(&[0x6f]);
        let f2 = d.next_frame().unwrap().unwrap();
        assert_eq!(
            a.add(f2).unwrap(),
            Some(Assembled::Message(WebSocketMessage::Text("Hello".into())))
        );
        // Unmasked ping and pong.
        d.push(&[0x89, 0x05, 0x48, 0x65, 0x6c, 0x6c, 0x6f]);
        let ping = d.next_frame().unwrap().unwrap();
        assert_eq!(
            (ping.opcode, ping.payload.as_slice()),
            (Opcode::Ping, &b"Hello"[..])
        );
        // 256 bytes and 64 KiB binary messages (16- and 64-bit lengths).
        for (len, header) in [
            (256usize, &[0x82u8, 0x7E, 0x01, 0x00][..]),
            (65536, &[0x82, 0x7F, 0, 0, 0, 0, 0, 1, 0, 0][..]),
        ] {
            out.clear();
            let payload = vec![7u8; len];
            encode_frame(&mut out, true, Opcode::Binary, &payload, None);
            assert_eq!(&out[..header.len()], header);
            d.push(&out);
            let f = d.next_frame().unwrap().unwrap();
            assert_eq!(f.payload, payload);
        }
        assert_eq!(d.buffered(), 0);
    }

    #[test]
    fn masked_round_trip_for_a_server_decoder() {
        let mut out = Vec::new();
        encode_frame(
            &mut out,
            true,
            Opcode::Binary,
            &[1, 2, 3, 4, 5],
            Some([9, 8, 7, 6]),
        );
        let mut d = FrameDecoder::for_server();
        d.push(&out);
        assert_eq!(d.next_frame().unwrap().unwrap().payload, [1, 2, 3, 4, 5]);
    }

    #[test]
    fn bad_frames_fail_with_the_rfc_codes() {
        let err = |bytes: &[u8]| {
            let mut d = FrameDecoder::new();
            d.push(bytes);
            d.next_frame().unwrap_err().code
        };
        // Masked server frame, reserved bits, unknown opcode.
        assert_eq!(err(&[0x81, 0x81, 0, 0, 0, 0, 0]), 1002);
        assert_eq!(err(&[0xC1, 0x00]), 1002);
        assert_eq!(err(&[0x83, 0x00]), 1002);
        // Fragmented or oversized control frames.
        assert_eq!(err(&[0x09, 0x00]), 1002);
        assert_eq!(err(&[0x89, 0x7E, 0x00, 0x7E]), 1002);
        // Too big.
        assert_eq!(err(&[0x82, 0x7F, 0, 0, 0, 0, 0x10, 0, 0, 0]), 1009);
        // Invalid UTF-8 text and assembly errors.
        let mut a = MessageAssembler::default();
        let text = |fin, opcode, payload: &[u8]| Frame {
            fin,
            opcode,
            payload: payload.to_vec(),
        };
        assert_eq!(
            a.add(text(true, Opcode::Text, &[0xff])).unwrap_err().code,
            1007
        );
        let mut a = MessageAssembler::default();
        assert_eq!(
            a.add(text(true, Opcode::Continuation, b"x"))
                .unwrap_err()
                .code,
            1002
        );
        let mut a = MessageAssembler::default();
        assert!(a.add(text(false, Opcode::Text, b"x")).unwrap().is_none());
        // A control frame may come between fragments.
        assert!(matches!(
            a.add(text(true, Opcode::Ping, b"")).unwrap(),
            Some(Assembled::Control(_))
        ));
        assert_eq!(
            a.add(text(true, Opcode::Binary, b"y")).unwrap_err().code,
            1002
        );
    }

    #[test]
    fn close_frames() {
        assert_eq!(parse_close(&[]).unwrap(), (1005, String::new()));
        assert_eq!(
            parse_close(&[0x03, 0xE8, b'b', b'y', b'e']).unwrap(),
            (1000, "bye".into())
        );
        assert!(parse_close(&[0x03]).is_err());
        // 1005/1006/1015 must never be sent; 999 and 5000 are invalid.
        for code in [999u16, 1004, 1005, 1006, 1015, 2999, 5000] {
            assert!(parse_close(&code.to_be_bytes()).is_err(), "{code}");
        }
        assert_eq!(parse_close(&[0x0B, 0xB8, 0xff]).unwrap_err().code, 1007);
        assert_eq!(close_payload(None, "ignored"), Vec::<u8>::new());
        assert_eq!(close_payload(Some(4000), "x"), [0x0F, 0xA0, b'x']);
        // Reasons are cut at 123 bytes on a character boundary.
        let long = "é".repeat(100);
        let p = close_payload(Some(1000), &long);
        assert_eq!(p.len(), 2 + 122);
        assert!(is_valid_script_close_code(1000));
        assert!(is_valid_script_close_code(3000) && is_valid_script_close_code(4999));
        assert!(!is_valid_script_close_code(1001) && !is_valid_script_close_code(5000));
    }

    #[test]
    fn urls_and_ports() {
        assert_eq!(
            http_url_for("wss://a.test/x?y").unwrap().href(),
            "https://a.test/x?y"
        );
        assert_eq!(
            http_url_for("ws://a.test:8080/").unwrap().href(),
            "http://a.test:8080/"
        );
        assert!(http_url_for("https://a.test/").is_err());
        assert!(http_url_for("ws://a.test/#f").is_err());
        assert!(http_url_for("ws://a.test:25/").is_err());
        assert!(http_url_for("ws://a.test:6667/").is_err());
        assert!(is_bad_port(0) && !is_bad_port(80) && !is_bad_port(8080));
        assert!(
            is_valid_protocol("chat.v2") && !is_valid_protocol("a b") && !is_valid_protocol("")
        );
    }

    #[cfg(feature = "http")]
    #[test]
    fn handshake_validation() {
        let key = "dGhlIHNhbXBsZSBub25jZQ==";
        let ok = |extra: &[(&str, &str)]| {
            let mut h = crate::headers::Headers::new();
            h.append("Upgrade", b"websocket");
            h.append("Connection", b"keep-alive, Upgrade");
            h.append("Sec-WebSocket-Accept", accept_key(key).as_bytes());
            for (n, v) in extra {
                h.append(n, v.as_bytes());
            }
            h
        };
        assert_eq!(check_handshake(101, &ok(&[]), key, &[]).unwrap(), "");
        assert!(
            check_handshake(200, &ok(&[]), key, &[])
                .unwrap_err()
                .contains("200")
        );
        let offered = vec!["chat".to_owned(), "superchat".to_owned()];
        assert_eq!(
            check_handshake(
                101,
                &ok(&[("Sec-WebSocket-Protocol", "superchat")]),
                key,
                &offered
            )
            .unwrap(),
            "superchat"
        );
        // A protocol that was not offered, or none when some were.
        assert!(
            check_handshake(
                101,
                &ok(&[("Sec-WebSocket-Protocol", "other")]),
                key,
                &offered
            )
            .is_err()
        );
        assert!(
            check_handshake(101, &ok(&[("Sec-WebSocket-Protocol", "chat")]), key, &[]).is_err()
        );
        assert!(check_handshake(101, &ok(&[]), key, &offered).is_err());
        // Extensions were not offered.
        assert!(
            check_handshake(
                101,
                &ok(&[("Sec-WebSocket-Extensions", "permessage-deflate")]),
                key,
                &[]
            )
            .is_err()
        );
        // Wrong accept key, missing upgrade.
        let mut h = ok(&[]);
        h.set("sec-websocket-accept", b"nope".to_vec());
        assert!(check_handshake(101, &h, key, &[]).is_err());
        let mut h = ok(&[]);
        h.set("upgrade", b"h2c".to_vec());
        assert!(check_handshake(101, &h, key, &[]).is_err());
    }
}
