//! CUPS printers over IPP (RFC 8010/8011, CUPS extensions), spoken here
//! without libcups: requests go as HTTP POSTs to the local scheduler
//! (its Unix socket, else `localhost:631`; `CUPS_SERVER` overrides
//! either), and jobs send the PDF we write (`document-format
//! application/pdf`), which CUPS filters for the printer.
//!
//! The wire format ([`Message`]) is platform independent and tested
//! everywhere; only Linux and the other Unix systems print with it.

#![cfg_attr(not(all(unix, not(target_os = "macos"))), allow(dead_code))]

use std::io::{Read, Write};
use std::time::Duration;

use super::{Capabilities, Job, Paper, Printer};
use crate::tab::PrintPage;

/// Most bytes of an IPP response read.
const MAX_RESPONSE: usize = 8 << 20;
/// Most attributes or values decoded.
const MAX_ITEMS: usize = 100_000;

/// Operations.
pub(crate) mod op {
    pub(crate) const PRINT_JOB: u16 = 0x0002;
    pub(crate) const GET_PRINTER_ATTRIBUTES: u16 = 0x000B;
    pub(crate) const CUPS_GET_DEFAULT: u16 = 0x4001;
    pub(crate) const CUPS_GET_PRINTERS: u16 = 0x4002;
}

/// Delimiter tags (attribute groups).
pub(crate) mod group {
    pub(crate) const OPERATION: u8 = 0x01;
    pub(crate) const JOB: u8 = 0x02;
    pub(crate) const END: u8 = 0x03;
    pub(crate) const PRINTER: u8 = 0x04;
}

/// An attribute value.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Value {
    Integer(i32),
    Boolean(bool),
    Enum(i32),
    RangeOfInteger(i32, i32),
    /// Text-like values: (tag, text): keyword 0x44, uri 0x45, charset
    /// 0x47, naturalLanguage 0x48, mimeMediaType 0x49, text 0x41,
    /// name 0x42.
    String(u8, String),
    /// Anything else: (tag, bytes).
    Other(u8, Vec<u8>),
}

impl Value {
    pub(crate) fn keyword(s: &str) -> Value {
        Value::String(0x44, s.into())
    }
    pub(crate) fn uri(s: &str) -> Value {
        Value::String(0x45, s.into())
    }
    pub(crate) fn name(s: &str) -> Value {
        Value::String(0x42, s.into())
    }
    pub(crate) fn mime(s: &str) -> Value {
        Value::String(0x49, s.into())
    }

    fn tag(&self) -> u8 {
        match self {
            Value::Integer(_) => 0x21,
            Value::Boolean(_) => 0x22,
            Value::Enum(_) => 0x23,
            Value::RangeOfInteger(..) => 0x33,
            Value::String(t, _) | Value::Other(t, _) => *t,
        }
    }

    fn bytes(&self) -> Vec<u8> {
        match self {
            Value::Integer(v) | Value::Enum(v) => v.to_be_bytes().to_vec(),
            Value::Boolean(b) => vec![u8::from(*b)],
            Value::RangeOfInteger(a, b) => [a.to_be_bytes(), b.to_be_bytes()].concat(),
            Value::String(_, s) => s.as_bytes().to_vec(),
            Value::Other(_, b) => b.clone(),
        }
    }

    fn decode(tag: u8, bytes: &[u8]) -> Value {
        let int = || bytes.try_into().ok().map(i32::from_be_bytes);
        match tag {
            0x21 if bytes.len() == 4 => Value::Integer(int().unwrap_or(0)),
            0x23 if bytes.len() == 4 => Value::Enum(int().unwrap_or(0)),
            0x22 if bytes.len() == 1 => Value::Boolean(bytes[0] != 0),
            0x33 if bytes.len() == 8 => Value::RangeOfInteger(
                i32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]),
                i32::from_be_bytes([bytes[4], bytes[5], bytes[6], bytes[7]]),
            ),
            0x41 | 0x42 | 0x44..=0x49 => {
                Value::String(tag, String::from_utf8_lossy(bytes).into_owned())
            }
            _ => Value::Other(tag, bytes.to_vec()),
        }
    }

    /// The text of a text-like value.
    pub(crate) fn text(&self) -> Option<&str> {
        match self {
            Value::String(_, s) => Some(s),
            _ => None,
        }
    }
}

/// An attribute with its values.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Attribute {
    pub(crate) name: String,
    pub(crate) values: Vec<Value>,
}

/// A group of attributes.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Group {
    pub(crate) tag: u8,
    pub(crate) attributes: Vec<Attribute>,
}

impl Group {
    pub(crate) fn get(&self, name: &str) -> Option<&Attribute> {
        self.attributes.iter().find(|a| a.name == name)
    }
}

/// An IPP request or response.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Message {
    pub(crate) version: (u8, u8),
    /// The operation (requests) or status (responses).
    pub(crate) code: u16,
    pub(crate) request_id: u32,
    pub(crate) groups: Vec<Group>,
    /// The document after the attributes.
    pub(crate) data: Vec<u8>,
}

impl Message {
    /// A request with the operation attributes every request starts
    /// with (charset and language).
    pub(crate) fn request(code: u16, request_id: u32) -> Message {
        Message {
            version: (2, 0),
            code,
            request_id,
            groups: vec![Group {
                tag: group::OPERATION,
                attributes: vec![
                    Attribute {
                        name: "attributes-charset".into(),
                        values: vec![Value::String(0x47, "utf-8".into())],
                    },
                    Attribute {
                        name: "attributes-natural-language".into(),
                        values: vec![Value::String(0x48, "en".into())],
                    },
                ],
            }],
            data: Vec::new(),
        }
    }

    /// Adds an attribute to the last group with tag `tag` (a new group
    /// if there is none).
    pub(crate) fn add(&mut self, tag: u8, name: &str, values: Vec<Value>) {
        if self.groups.last().is_none_or(|g| g.tag != tag) {
            self.groups.push(Group {
                tag,
                attributes: Vec::new(),
            });
        }
        if let Some(g) = self.groups.last_mut() {
            g.attributes.push(Attribute {
                name: name.into(),
                values,
            });
        }
    }

    /// The groups with tag `tag`.
    pub(crate) fn groups(&self, tag: u8) -> impl Iterator<Item = &Group> {
        self.groups.iter().filter(move |g| g.tag == tag)
    }

    /// The wire form.
    pub(crate) fn encode(&self) -> Vec<u8> {
        let mut out = vec![self.version.0, self.version.1];
        out.extend(self.code.to_be_bytes());
        out.extend(self.request_id.to_be_bytes());
        let short = |out: &mut Vec<u8>, b: &[u8]| {
            let len = b.len().min(u16::MAX as usize);
            out.extend((len as u16).to_be_bytes());
            out.extend(&b[..len]);
        };
        for g in &self.groups {
            out.push(g.tag);
            for a in &g.attributes {
                for (i, v) in a.values.iter().enumerate() {
                    out.push(v.tag());
                    // Additional values have an empty name.
                    short(&mut out, if i == 0 { a.name.as_bytes() } else { b"" });
                    short(&mut out, &v.bytes());
                }
            }
        }
        out.push(group::END);
        out.extend(&self.data);
        out
    }

    /// Decodes a message (errors for truncated or malformed input).
    pub(crate) fn decode(bytes: &[u8]) -> Result<Message, String> {
        let mut r = Reader { bytes, at: 0 };
        let version = (r.u8()?, r.u8()?);
        let code = r.u16()?;
        let request_id = r.u32()?;
        let mut groups: Vec<Group> = Vec::new();
        let mut items = 0;
        loop {
            let tag = r.u8()?;
            if tag == group::END {
                break;
            }
            if tag < 0x10 {
                groups.push(Group {
                    tag,
                    attributes: Vec::new(),
                });
                continue;
            }
            items += 1;
            if items > MAX_ITEMS {
                return Err("too many attributes".into());
            }
            let name_len = r.u16()? as usize;
            let name = String::from_utf8_lossy(r.take(name_len)?).into_owned();
            let value_len = r.u16()? as usize;
            let value = Value::decode(tag, r.take(value_len)?);
            let g = groups.last_mut().ok_or("attribute outside a group")?;
            if name.is_empty() {
                g.attributes
                    .last_mut()
                    .ok_or("additional value without an attribute")?
                    .values
                    .push(value);
            } else {
                g.attributes.push(Attribute {
                    name,
                    values: vec![value],
                });
            }
        }
        Ok(Message {
            version,
            code,
            request_id,
            groups,
            data: bytes[r.at..].to_vec(),
        })
    }
}

struct Reader<'a> {
    bytes: &'a [u8],
    at: usize,
}

impl<'a> Reader<'a> {
    fn take(&mut self, n: usize) -> Result<&'a [u8], String> {
        let end = self.at.checked_add(n).filter(|e| *e <= self.bytes.len());
        let end = end.ok_or("truncated IPP message")?;
        let s = &self.bytes[self.at..end];
        self.at = end;
        Ok(s)
    }
    fn u8(&mut self) -> Result<u8, String> {
        Ok(self.take(1)?[0])
    }
    fn u16(&mut self) -> Result<u16, String> {
        let b = self.take(2)?;
        Ok(u16::from_be_bytes([b[0], b[1]]))
    }
    fn u32(&mut self) -> Result<u32, String> {
        let b = self.take(4)?;
        Ok(u32::from_be_bytes([b[0], b[1], b[2], b[3]]))
    }
}

/// Where the scheduler listens.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Server {
    /// A Unix domain socket.
    Socket(String),
    /// host:port.
    Tcp(String),
}

impl Server {
    /// `CUPS_SERVER` (a socket path or host\[:port]), else the usual
    /// socket if it exists, else `localhost:631`.
    pub(crate) fn find() -> Server {
        if let Ok(s) = std::env::var("CUPS_SERVER")
            && !s.trim().is_empty()
        {
            return Server::parse(s.trim());
        }
        // (The last one is macOS's.)
        for path in [
            "/run/cups/cups.sock",
            "/var/run/cups/cups.sock",
            "/private/var/run/cupsd",
        ] {
            if cfg!(unix) && std::path::Path::new(path).exists() {
                return Server::Socket(path.into());
            }
        }
        Server::Tcp("localhost:631".into())
    }

    fn parse(s: &str) -> Server {
        if s.starts_with('/') {
            Server::Socket(s.into())
        } else if s.contains(':') && !s.ends_with(']') {
            Server::Tcp(s.into())
        } else {
            Server::Tcp(format!("{s}:631"))
        }
    }
}

trait Stream: Read + Write {}
impl<T: Read + Write> Stream for T {}

fn connect(server: &Server) -> Result<Box<dyn Stream>, String> {
    let timeout = Some(Duration::from_secs(30));
    match server {
        #[cfg(unix)]
        Server::Socket(path) => {
            let s = std::os::unix::net::UnixStream::connect(path)
                .map_err(|e| format!("cannot reach CUPS at {path}: {e}"))?;
            let _ = s.set_read_timeout(timeout);
            let _ = s.set_write_timeout(timeout);
            Ok(Box::new(s))
        }
        #[cfg(not(unix))]
        Server::Socket(path) => Err(format!("cannot reach CUPS at {path}")),
        Server::Tcp(addr) => {
            use std::net::ToSocketAddrs;
            let addrs = addr
                .to_socket_addrs()
                .map_err(|e| format!("cannot reach CUPS at {addr}: {e}"))?;
            let mut last = format!("cannot reach CUPS at {addr}");
            for a in addrs {
                match std::net::TcpStream::connect_timeout(&a, Duration::from_secs(5)) {
                    Ok(s) => {
                        let _ = s.set_read_timeout(timeout);
                        let _ = s.set_write_timeout(timeout);
                        return Ok(Box::new(s));
                    }
                    Err(e) => last = format!("cannot reach CUPS at {addr}: {e}"),
                }
            }
            Err(last)
        }
    }
}

/// Sends `request` to `path` (`/`, `/printers/<name>`) and returns the
/// response.
pub(crate) fn exchange(server: &Server, path: &str, request: &Message) -> Result<Message, String> {
    let body = request.encode();
    let mut stream = connect(server)?;
    let head = format!(
        "POST {path} HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/ipp\r\n\
         Content-Length: {}\r\nConnection: close\r\nUser-Agent: rustOmium\r\n\r\n",
        body.len()
    );
    stream
        .write_all(head.as_bytes())
        .and_then(|()| stream.write_all(&body))
        .and_then(|()| stream.flush())
        .map_err(|e| format!("CUPS: {e}"))?;
    let mut raw = Vec::new();
    stream
        .take(MAX_RESPONSE as u64 + 65_536)
        .read_to_end(&mut raw)
        .map_err(|e| format!("CUPS: {e}"))?;
    let body = http_body(&raw)?;
    let response = Message::decode(&body)?;
    if response.request_id != request.request_id {
        return Err("CUPS answered another request".into());
    }
    Ok(response)
}

/// The body of an HTTP response (Content-Length, chunked or to the end).
pub(crate) fn http_body(raw: &[u8]) -> Result<Vec<u8>, String> {
    let split = raw
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .ok_or("CUPS: bad HTTP response")?;
    let head = String::from_utf8_lossy(&raw[..split]);
    let rest = &raw[split + 4..];
    let mut lines = head.split("\r\n");
    let status = lines.next().unwrap_or("");
    let code = status.split_whitespace().nth(1).unwrap_or("");
    if code != "200" {
        return Err(format!("CUPS: HTTP {}", status.trim()));
    }
    let header = |name: &str| {
        head.split("\r\n").skip(1).find_map(|l| {
            let (k, v) = l.split_once(':')?;
            k.trim()
                .eq_ignore_ascii_case(name)
                .then(|| v.trim().to_owned())
        })
    };
    if header("Transfer-Encoding").is_some_and(|v| v.eq_ignore_ascii_case("chunked")) {
        let mut out = Vec::new();
        let mut at = 0;
        loop {
            let line_end = rest[at..]
                .windows(2)
                .position(|w| w == b"\r\n")
                .ok_or("CUPS: bad chunk")?;
            let size_text = String::from_utf8_lossy(&rest[at..at + line_end]);
            let size = usize::from_str_radix(size_text.split(';').next().unwrap_or("").trim(), 16)
                .map_err(|_| "CUPS: bad chunk size")?;
            at += line_end + 2;
            if size == 0 {
                break;
            }
            let end = at.checked_add(size).filter(|e| *e <= rest.len());
            let end = end.ok_or("CUPS: truncated chunk")?;
            out.extend(&rest[at..end]);
            if out.len() > MAX_RESPONSE {
                return Err("CUPS: response too large".into());
            }
            at = end + 2;
        }
        return Ok(out);
    }
    match header("Content-Length").and_then(|v| v.parse::<usize>().ok()) {
        Some(n) if n <= rest.len() => Ok(rest[..n].to_vec()),
        Some(_) => Err("CUPS: truncated response".into()),
        None => Ok(rest.to_vec()),
    }
}

fn next_id() -> u32 {
    use std::sync::atomic::{AtomicU32, Ordering};
    static ID: AtomicU32 = AtomicU32::new(1);
    ID.fetch_add(1, Ordering::Relaxed)
}

fn check(response: &Message) -> Result<(), String> {
    // successful-ok .. successful-ok-events-complete (0x0000-0x00FF).
    if response.code < 0x0100 {
        return Ok(());
    }
    let message = response
        .groups(group::OPERATION)
        .find_map(|g| g.get("status-message"))
        .and_then(|a| a.values.first())
        .and_then(Value::text)
        .map(|m| format!(": {m}"))
        .unwrap_or_default();
    Err(format!("CUPS error 0x{:04x}{message}", response.code))
}

/// `ipp://localhost/printers/<name>` and its path.
fn printer_uri(name: &str) -> (String, String) {
    let mut path = String::from("/printers/");
    for b in name.bytes() {
        if b.is_ascii_alphanumeric() || b"-_.~".contains(&b) {
            path.push(b as char);
        } else {
            path.push_str(&format!("%{b:02X}"));
        }
    }
    (format!("ipp://localhost{path}"), path)
}

/// The printers of the scheduler at `server`.
pub(crate) fn printers_at(server: &Server) -> Result<Vec<Printer>, String> {
    let mut req = Message::request(op::CUPS_GET_PRINTERS, next_id());
    req.add(
        group::OPERATION,
        "requested-attributes",
        vec![Value::keyword("printer-name")],
    );
    let res = exchange(server, "/", &req)?;
    check(&res)?;
    let mut def = Message::request(op::CUPS_GET_DEFAULT, next_id());
    def.add(
        group::OPERATION,
        "requested-attributes",
        vec![Value::keyword("printer-name")],
    );
    let default = exchange(server, "/", &def)
        .ok()
        .filter(|r| r.code < 0x0100)
        .and_then(|r| {
            r.groups(group::PRINTER)
                .find_map(|g| g.get("printer-name"))
                .and_then(|a| a.values.first())
                .and_then(Value::text)
                .map(str::to_owned)
        });
    Ok(res
        .groups(group::PRINTER)
        .filter_map(|g| g.get("printer-name"))
        .filter_map(|a| a.values.first().and_then(Value::text))
        .filter(|n| !n.is_empty())
        .map(|n| Printer {
            name: n.to_owned(),
            label: n.to_owned(),
            default: default.as_deref() == Some(n),
        })
        .collect())
}

/// The size of a PWG media name (`iso_a4_210x297mm`,
/// `na_letter_8.5x11in`) in millimetres, and a label for it.
pub(crate) fn media_size(name: &str) -> Option<(String, (f32, f32))> {
    let parts: Vec<&str> = name.split('_').collect();
    let dims = parts.last()?;
    let (scale, dims) = if let Some(d) = dims.strip_suffix("mm") {
        (1.0, d)
    } else if let Some(d) = dims.strip_suffix("in") {
        (25.4, d)
    } else {
        return super::standard_paper(name).map(|s| (name.to_owned(), s));
    };
    let (w, h) = dims.split_once('x')?;
    let (w, h) = (
        w.parse::<f32>().ok()? * scale,
        h.parse::<f32>().ok()? * scale,
    );
    if !(w > 1.0 && h > 1.0 && w < 10_000.0 && h < 10_000.0) {
        return None;
    }
    let label = match parts.as_slice() {
        [_, label, _] => {
            let mut l = label.replace(['-', '.'], " ");
            if let Some(first) = l.get(..1) {
                l = first.to_uppercase() + &l[1..];
            }
            l
        }
        _ => name.to_owned(),
    };
    Some((label, (w.min(h), w.max(h))))
}

/// What printer `name` at `server` can do.
pub(crate) fn capabilities_at(server: &Server, name: &str) -> Result<Capabilities, String> {
    let (uri, path) = printer_uri(name);
    let mut req = Message::request(op::GET_PRINTER_ATTRIBUTES, next_id());
    req.add(group::OPERATION, "printer-uri", vec![Value::uri(&uri)]);
    req.add(
        group::OPERATION,
        "requested-attributes",
        [
            "media-supported",
            "media-default",
            "sides-supported",
            "print-color-mode-supported",
            "color-supported",
            "copies-supported",
        ]
        .iter()
        .map(|k| Value::keyword(k))
        .collect(),
    );
    let res = exchange(server, &path, &req)?;
    check(&res)?;
    let printer = res
        .groups(group::PRINTER)
        .next()
        .ok_or("no printer attributes")?;
    let texts = |name: &str| -> Vec<String> {
        printer
            .get(name)
            .map(|a| {
                a.values
                    .iter()
                    .filter_map(Value::text)
                    .map(str::to_owned)
                    .collect()
            })
            .unwrap_or_default()
    };
    let default = texts("media-default").into_iter().next();
    let mut papers: Vec<Paper> = texts("media-supported")
        .iter()
        .take(256)
        .filter_map(|m| {
            media_size(m).map(|(label, size_mm)| Paper {
                id: m.clone(),
                label,
                size_mm,
            })
        })
        .collect();
    if let Some(d) = default
        && let Some(i) = papers.iter().position(|p| p.id == d)
    {
        let p = papers.remove(i);
        papers.insert(0, p);
    }
    let color = texts("print-color-mode-supported")
        .iter()
        .any(|m| m == "color" || m == "auto")
        || printer
            .get("color-supported")
            .is_some_and(|a| a.values.first() == Some(&Value::Boolean(true)));
    let copies = printer
        .get("copies-supported")
        .is_some_and(|a| matches!(a.values.first(), Some(Value::RangeOfInteger(_, hi)) if *hi > 1));
    Ok(Capabilities {
        papers,
        duplex: texts("sides-supported")
            .iter()
            .any(|s| s.starts_with("two-sided")),
        color,
        copies,
    })
}

/// The Print-Job request for `job` with document `pdf`.
pub(crate) fn print_request(job: &Job, user: &str, pdf: Vec<u8>) -> (Message, String) {
    let (uri, path) = printer_uri(&job.printer);
    let mut req = Message::request(op::PRINT_JOB, next_id());
    req.add(group::OPERATION, "printer-uri", vec![Value::uri(&uri)]);
    req.add(
        group::OPERATION,
        "requesting-user-name",
        vec![Value::name(user)],
    );
    let title: String = job.title.chars().take(200).collect();
    req.add(group::OPERATION, "job-name", vec![Value::name(&title)]);
    req.add(
        group::OPERATION,
        "document-format",
        vec![Value::mime("application/pdf")],
    );
    if job.copies > 1 {
        req.add(
            group::JOB,
            "copies",
            vec![Value::Integer(job.copies.min(999) as i32)],
        );
    }
    req.add(
        group::JOB,
        "sides",
        vec![Value::keyword(if job.duplex {
            if job.landscape {
                "two-sided-short-edge"
            } else {
                "two-sided-long-edge"
            }
        } else {
            "one-sided"
        })],
    );
    if !job.color {
        req.add(
            group::JOB,
            "print-color-mode",
            vec![Value::keyword("monochrome")],
        );
    }
    if let Some(p) = &job.paper {
        req.add(group::JOB, "media", vec![Value::keyword(&p.id)]);
    }
    req.data = pdf;
    (req, path)
}

pub(super) fn list() -> Vec<Printer> {
    printers_at(&Server::find()).unwrap_or_default()
}

pub(super) fn capabilities(printer: &str) -> Option<Capabilities> {
    capabilities_at(&Server::find(), printer).ok()
}

pub(super) fn print(
    job: &Job,
    _pages: &[PrintPage],
    pdf: &dyn Fn() -> Vec<u8>,
) -> Result<(), String> {
    let user = std::env::var("USER")
        .or_else(|_| std::env::var("USERNAME"))
        .unwrap_or_else(|_| "rustomium".into());
    let (req, path) = print_request(job, &user, pdf());
    let res = exchange(&Server::find(), &path, &req)?;
    check(&res)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;

    #[test]
    fn requests_encode_as_rfc_8010_says() {
        let mut m = Message::request(op::GET_PRINTER_ATTRIBUTES, 7);
        m.add(
            group::OPERATION,
            "printer-uri",
            vec![Value::uri("ipp://localhost/printers/p")],
        );
        m.add(
            group::OPERATION,
            "requested-attributes",
            vec![Value::keyword("a"), Value::keyword("bc")],
        );
        let bytes = m.encode();
        // Version 2.0, operation 0x000B, request id 7, operation group.
        assert_eq!(&bytes[..9], &[2, 0, 0, 0x0B, 0, 0, 0, 7, 0x01]);
        // charset: tag, name length, name, value length, value.
        let charset = [
            &[0x47u8, 0, 18][..],
            b"attributes-charset",
            &[0, 5],
            b"utf-8",
        ]
        .concat();
        assert_eq!(&bytes[9..9 + charset.len()], &charset[..]);
        // The second value of a set has an empty name.
        let tail = [
            &[0x44u8, 0, 20][..],
            b"requested-attributes",
            &[0, 1],
            b"a",
            &[0x44, 0, 0, 0, 2],
            b"bc",
            &[0x03],
        ]
        .concat();
        assert!(bytes.ends_with(&tail));
        assert_eq!(Message::decode(&bytes), Ok(m));
    }

    #[test]
    fn decoding_rejects_bad_input() {
        assert!(Message::decode(&[2, 0, 0]).is_err());
        // An attribute before any group.
        assert!(Message::decode(&[2, 0, 0, 0, 0, 0, 0, 1, 0x44, 0, 1, b'a', 0, 0, 3]).is_err());
        // A value longer than the message.
        assert!(Message::decode(&[2, 0, 0, 0, 0, 0, 0, 1, 1, 0x44, 0, 1, b'a', 0, 9, 3]).is_err());
        // Values of every kind round-trip.
        let mut m = Message::request(0, 1);
        m.add(
            group::PRINTER,
            "x",
            vec![
                Value::Integer(-5),
                Value::Boolean(true),
                Value::Enum(3),
                Value::RangeOfInteger(1, 999),
                Value::Other(0x31, vec![1, 2, 3]),
            ],
        );
        m.data = b"%PDF".to_vec();
        assert_eq!(Message::decode(&m.encode()), Ok(m));
    }

    #[test]
    fn http_bodies() {
        let raw = b"HTTP/1.1 200 OK\r\nContent-Length: 3\r\n\r\nabcdef";
        assert_eq!(http_body(raw).unwrap(), b"abc");
        let raw = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n3\r\nabc\r\n2;x=y\r\nde\r\n0\r\n\r\n";
        assert_eq!(http_body(raw).unwrap(), b"abcde");
        assert!(http_body(b"HTTP/1.1 403 Forbidden\r\n\r\n").is_err());
        assert!(http_body(b"HTTP/1.1 200 OK\r\nContent-Length: 9\r\n\r\nabc").is_err());
    }

    #[test]
    fn media_names() {
        assert_eq!(
            media_size("iso_a4_210x297mm"),
            Some(("A4".into(), (210.0, 297.0)))
        );
        let (label, (w, h)) = media_size("na_letter_8.5x11in").unwrap();
        assert_eq!(label, "Letter");
        assert!((w - 215.9).abs() < 0.01 && (h - 279.4).abs() < 0.01);
        assert_eq!(media_size("A4").map(|m| m.1), Some((210.0, 297.0)));
        assert_eq!(media_size("custom_min_0x0mm"), None);
        assert_eq!(media_size("weird"), None);
        assert_eq!(
            Server::parse("/tmp/c.sock"),
            Server::Socket("/tmp/c.sock".into())
        );
        assert_eq!(Server::parse("print"), Server::Tcp("print:631".into()));
        assert_eq!(Server::parse("h:8631"), Server::Tcp("h:8631".into()));
    }

    /// A scheduler answering one request with `reply(request)`.
    fn serve(
        reply: impl Fn(Message) -> Message + Send + 'static,
    ) -> (Server, std::thread::JoinHandle<(String, Message)>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = std::thread::spawn(move || {
            let (mut s, _) = listener.accept().unwrap();
            let mut raw = Vec::new();
            let mut buf = [0u8; 65536];
            // Read the head, then Content-Length bytes.
            let (path, body) = loop {
                let n = s.read(&mut buf).unwrap();
                raw.extend(&buf[..n]);
                if let Some(split) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
                    let head = String::from_utf8_lossy(&raw[..split]).into_owned();
                    let len: usize = head
                        .lines()
                        .find_map(|l| l.strip_prefix("Content-Length: "))
                        .unwrap()
                        .trim()
                        .parse()
                        .unwrap();
                    while raw.len() < split + 4 + len {
                        let n = s.read(&mut buf).unwrap();
                        raw.extend(&buf[..n]);
                    }
                    let path = head.split_whitespace().nth(1).unwrap().to_owned();
                    break (path, raw[split + 4..split + 4 + len].to_vec());
                }
            };
            let request = Message::decode(&body).unwrap();
            let response = reply(request.clone()).encode();
            // Chunked, as CUPS answers.
            let mut out = b"HTTP/1.1 200 OK\r\nContent-Type: application/ipp\r\nTransfer-Encoding: chunked\r\n\r\n".to_vec();
            for c in response.chunks(7) {
                out.extend(format!("{:x}\r\n", c.len()).as_bytes());
                out.extend(c);
                out.extend(b"\r\n");
            }
            out.extend(b"0\r\n\r\n");
            s.write_all(&out).unwrap();
            (path, request)
        });
        (Server::Tcp(addr.to_string()), handle)
    }

    #[test]
    fn capabilities_from_a_scheduler() {
        let (server, handle) = serve(|req| {
            let mut res = Message::request(0, req.request_id);
            res.add(
                group::PRINTER,
                "media-supported",
                vec![
                    Value::keyword("na_letter_8.5x11in"),
                    Value::keyword("iso_a4_210x297mm"),
                ],
            );
            res.add(
                group::PRINTER,
                "media-default",
                vec![Value::keyword("iso_a4_210x297mm")],
            );
            res.add(
                group::PRINTER,
                "sides-supported",
                vec![
                    Value::keyword("one-sided"),
                    Value::keyword("two-sided-long-edge"),
                ],
            );
            res.add(
                group::PRINTER,
                "print-color-mode-supported",
                vec![Value::keyword("monochrome")],
            );
            res.add(
                group::PRINTER,
                "copies-supported",
                vec![Value::RangeOfInteger(1, 99)],
            );
            res
        });
        let caps = capabilities_at(&server, "Office 2").unwrap();
        let (path, req) = handle.join().unwrap();
        assert_eq!(path, "/printers/Office%202");
        assert_eq!(req.code, op::GET_PRINTER_ATTRIBUTES);
        assert_eq!(
            req.groups[0].get("printer-uri").unwrap().values,
            vec![Value::uri("ipp://localhost/printers/Office%202")]
        );
        assert_eq!(caps.papers[0].id, "iso_a4_210x297mm");
        assert_eq!(caps.papers.len(), 2);
        assert!(caps.duplex && !caps.color && caps.copies);
    }

    #[test]
    fn jobs_send_the_pdf() {
        let (server, handle) = serve(|req| {
            let mut res = Message::request(0, req.request_id);
            res.add(group::JOB, "job-id", vec![Value::Integer(42)]);
            res
        });
        let job = Job {
            printer: "p".into(),
            title: "Doc".into(),
            copies: 2,
            duplex: true,
            color: false,
            paper: Some(Paper {
                id: "iso_a4_210x297mm".into(),
                label: "A4".into(),
                size_mm: (210.0, 297.0),
            }),
            landscape: false,
        };
        let (req, path) = print_request(&job, "me", b"%PDF-1.7 test".to_vec());
        let res = exchange(&server, &path, &req).unwrap();
        assert_eq!(check(&res), Ok(()));
        let (path, sent) = handle.join().unwrap();
        assert_eq!(path, "/printers/p");
        assert_eq!(sent.code, op::PRINT_JOB);
        assert_eq!(sent.data, b"%PDF-1.7 test");
        let jobg = sent.groups(group::JOB).next().unwrap();
        assert_eq!(jobg.get("copies").unwrap().values, vec![Value::Integer(2)]);
        assert_eq!(
            jobg.get("sides").unwrap().values,
            vec![Value::keyword("two-sided-long-edge")]
        );
        assert_eq!(
            jobg.get("print-color-mode").unwrap().values,
            vec![Value::keyword("monochrome")]
        );
        assert_eq!(
            jobg.get("media").unwrap().values,
            vec![Value::keyword("iso_a4_210x297mm")]
        );
        let opg = sent.groups(group::OPERATION).next().unwrap();
        assert_eq!(
            opg.get("document-format").unwrap().values,
            vec![Value::mime("application/pdf")]
        );
        // An error status is an error with its message.
        let mut bad = Message::request(0x0400, 1);
        bad.add(
            group::OPERATION,
            "status-message",
            vec![Value::String(0x41, "Forbidden".into())],
        );
        assert_eq!(check(&bad), Err("CUPS error 0x0400: Forbidden".into()));
    }
}
