//! Server-sent events (HTML §9.2): the `text/event-stream` parser and the
//! `EventSource` prelude.
//!
//! `EventSource` itself is written in JavaScript ([`EVENTSOURCE_PRELUDE`],
//! loaded on first use in window and worker realms). Its connection is a
//! streamed fetch ([`crate::netstream`]) whose body chunks are parsed here,
//! in Rust, as they arrive ([`EventStreamParser`]): the script gets the
//! dispatched events, not bytes. Reconnection, `readyState` and the event
//! dispatch are the prelude's.

/// The script-facing implementation, in JavaScript.
pub const EVENTSOURCE_PRELUDE: &str = include_str!("eventsource.js");

/// What the parser found in the stream.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StreamItem {
    /// An event to dispatch ("dispatch the event"): its type (`message`
    /// when the stream named none), data and the event source's last event
    /// ID string at that point.
    Event {
        /// The event type.
        kind: String,
        /// The data (without the trailing line feed).
        data: String,
        /// The last event ID string.
        id: String,
    },
    /// A blank line set the event source's last event ID string without
    /// dispatching an event (the data buffer was empty).
    Id(String),
    /// A `retry` field: the new reconnection time, in milliseconds.
    Retry(u64),
}

/// An incremental `text/event-stream` parser
/// (<https://html.spec.whatwg.org/multipage/server-sent-events.html#event-stream-interpretation>):
/// feed it the body in chunks of any size (split anywhere, also inside a
/// UTF-8 sequence or between the CR and LF of a line ending).
#[derive(Debug, Clone, Default)]
pub struct EventStreamParser {
    /// Bytes of an incomplete UTF-8 sequence at the end of the last chunk
    /// (or, at the start, of a possible byte order mark).
    pending: Vec<u8>,
    /// Whether the start of the stream was checked for a byte order mark.
    started: bool,
    /// The current line.
    line: String,
    /// The last chunk ended with a CR: a LF at the start of the next one
    /// belongs to the same line ending.
    after_cr: bool,
    data: String,
    event_type: String,
    last_id: String,
    /// The event source's last event ID string, as last reported.
    reported_id: String,
}

const BOM: &[u8] = b"\xEF\xBB\xBF";

impl EventStreamParser {
    /// A parser for a new connection of an event source whose last event
    /// ID string is `last_event_id` (it carries over reconnections).
    pub fn new(last_event_id: &str) -> EventStreamParser {
        EventStreamParser {
            last_id: last_event_id.to_owned(),
            reported_id: last_event_id.to_owned(),
            ..EventStreamParser::default()
        }
    }

    /// Parses the next chunk of the body.
    pub fn feed(&mut self, bytes: &[u8]) -> Vec<StreamItem> {
        let mut out = Vec::new();
        self.pending.extend_from_slice(bytes);
        if !self.started {
            // One leading U+FEFF is not part of the stream.
            let n = self.pending.len().min(BOM.len());
            if self.pending[..n] != BOM[..n] {
                self.started = true;
            } else if n == BOM.len() {
                self.pending.drain(..BOM.len());
                self.started = true;
            } else {
                return out;
            }
        }
        let bytes = std::mem::take(&mut self.pending);
        let mut rest: &[u8] = &bytes;
        loop {
            match std::str::from_utf8(rest) {
                Ok(s) => {
                    self.text(s, &mut out);
                    break;
                }
                Err(e) => {
                    let (valid, after) = rest.split_at(e.valid_up_to());
                    // The first `valid_up_to` bytes are valid UTF-8.
                    self.text(std::str::from_utf8(valid).unwrap_or_default(), &mut out);
                    match e.error_len() {
                        Some(n) => {
                            self.text("\u{FFFD}", &mut out);
                            rest = &after[n..];
                        }
                        None => {
                            // An incomplete sequence: wait for the rest.
                            self.pending = after.to_vec();
                            break;
                        }
                    }
                }
            }
        }
        out
    }

    /// Splits decoded text into lines.
    fn text(&mut self, s: &str, out: &mut Vec<StreamItem>) {
        let mut s = s;
        if self.after_cr && !s.is_empty() {
            self.after_cr = false;
            if let Some(r) = s.strip_prefix('\n') {
                s = r;
            }
        }
        while let Some(i) = s.find(['\r', '\n']) {
            self.line.push_str(&s[..i]);
            let line = std::mem::take(&mut self.line);
            self.process_line(&line, out);
            let crlf = s[i..].starts_with("\r\n");
            if s.as_bytes()[i] == b'\r' && i + 1 == s.len() {
                // A CR at the end of the chunk: a LF may follow in the next.
                self.after_cr = true;
                return;
            }
            s = &s[i + if crlf { 2 } else { 1 }..];
        }
        self.line.push_str(s);
    }

    fn process_line(&mut self, line: &str, out: &mut Vec<StreamItem>) {
        if line.is_empty() {
            self.dispatch(out);
            return;
        }
        if line.starts_with(':') {
            return; // a comment
        }
        let (field, value) = match line.split_once(':') {
            Some((f, v)) => (f, v.strip_prefix(' ').unwrap_or(v)),
            None => (line, ""),
        };
        match field {
            "event" => value.clone_into(&mut self.event_type),
            "data" => {
                self.data.push_str(value);
                self.data.push('\n');
            }
            "id" => {
                if !value.contains('\0') {
                    value.clone_into(&mut self.last_id);
                }
            }
            "retry" if !value.is_empty() && value.bytes().all(|b| b.is_ascii_digit()) => {
                // Absurdly long values saturate.
                let ms = value.bytes().fold(0u64, |n, d| {
                    n.saturating_mul(10).saturating_add(u64::from(d - b'0'))
                });
                out.push(StreamItem::Retry(ms));
            }
            _ => {}
        }
    }

    fn dispatch(&mut self, out: &mut Vec<StreamItem>) {
        let id_changed = self.reported_id != self.last_id;
        self.reported_id.clone_from(&self.last_id);
        if self.data.is_empty() {
            self.event_type.clear();
            if id_changed {
                out.push(StreamItem::Id(self.last_id.clone()));
            }
            return;
        }
        if self.data.ends_with('\n') {
            self.data.pop();
        }
        let kind = if self.event_type.is_empty() {
            "message".to_owned()
        } else {
            std::mem::take(&mut self.event_type)
        };
        out.push(StreamItem::Event {
            kind,
            data: std::mem::take(&mut self.data),
            id: self.last_id.clone(),
        });
        self.event_type.clear();
    }
}

/// Runs [`EVENTSOURCE_PRELUDE`] in the current realm.
pub(crate) fn install_eventsource_prelude(vm: &mut oxide_js::vm::Vm) {
    crate::view::run_prelude_module(
        vm,
        "rustomium:eventsource",
        EVENTSOURCE_PRELUDE,
        crate::netstream::NATIVES,
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ev(kind: &str, data: &str, id: &str) -> StreamItem {
        StreamItem::Event {
            kind: kind.into(),
            data: data.into(),
            id: id.into(),
        }
    }

    /// Feeds `chunks` one by one.
    fn parse(chunks: &[&[u8]]) -> Vec<StreamItem> {
        let mut p = EventStreamParser::new("");
        chunks.iter().flat_map(|c| p.feed(c)).collect()
    }

    /// Feeds `bytes` one byte at a time.
    fn bytewise(bytes: &[u8]) -> Vec<StreamItem> {
        let mut p = EventStreamParser::new("");
        bytes.iter().flat_map(|b| p.feed(&[*b])).collect()
    }

    #[test]
    fn data_lines_join_and_dispatch_on_blank_lines() {
        let s = b"data: a\ndata:b\ndata\n\ndata: c\n\n";
        let want = vec![ev("message", "a\nb\n", ""), ev("message", "c", "")];
        assert_eq!(parse(&[s]), want);
        assert_eq!(bytewise(s), want);
    }

    #[test]
    fn all_line_endings() {
        for s in [
            &b"data: x\r\ndata: y\r\n\r\n"[..],
            b"data: x\rdata: y\r\r",
            b"data: x\ndata: y\n\n",
            b"data: x\r\ndata: y\r\r\n",
        ] {
            assert_eq!(parse(&[s]), vec![ev("message", "x\ny", "")], "{s:?}");
            assert_eq!(bytewise(s), vec![ev("message", "x\ny", "")], "{s:?}");
        }
        // A CR at the end of a chunk and its LF at the start of the next
        // are one line ending, not two (which would dispatch early).
        assert_eq!(
            parse(&[b"data: x\r", b"\ndata: y\r", b"\n\r", b"\n"]),
            vec![ev("message", "x\ny", "")]
        );
        // CR CR is two line endings.
        assert_eq!(parse(&[b"data: x\r", b"\r"]), vec![ev("message", "x", "")]);
    }

    #[test]
    fn utf8_split_across_chunks_bom_and_invalid_bytes() {
        let text = "data: \u{2026}é😀\n\n".as_bytes();
        assert_eq!(bytewise(text), vec![ev("message", "\u{2026}é😀", "")]);
        // One leading BOM is stripped, also when split.
        let mut s = BOM.to_vec();
        s.extend_from_slice(b"data: 1\n\n");
        assert_eq!(
            parse(&[&s[..1], &s[1..2], &s[2..]]),
            vec![ev("message", "1", "")]
        );
        // Invalid UTF-8 becomes U+FFFD.
        assert_eq!(
            parse(&[b"data: a\xFFb\xC3", b"(\n\n"]),
            vec![ev("message", "a\u{FFFD}b\u{FFFD}(", "")]
        );
    }

    #[test]
    fn a_second_bom_makes_an_unknown_field() {
        // "\u{FEFF}data: 1" is a field named "\u{FEFF}data": ignored.
        let mut s = BOM.to_vec();
        s.extend_from_slice(BOM);
        s.extend_from_slice(b"data: 1\n\ndata: 2\n\n");
        assert_eq!(parse(&[&s]), vec![ev("message", "2", "")]);
    }

    #[test]
    fn fields_comments_and_leading_spaces() {
        let s = b": comment\nevent: ping\ndata:  two spaces\nunknown: x\nData: no\n\ndata:x\n\n";
        assert_eq!(
            parse(&[s]),
            vec![ev("ping", " two spaces", ""), ev("message", "x", "")]
        );
        // An empty event field means `message`; the type does not carry over.
        assert_eq!(
            parse(&[b"event:\ndata: a\n\nevent: x\n\ndata: b\n\n"]),
            vec![ev("message", "a", ""), ev("message", "b", "")]
        );
    }

    #[test]
    fn ids_persist_reset_and_ignore_nul() {
        assert_eq!(
            parse(&[b"id: 1\ndata: a\n\ndata: b\n\nid\ndata: c\n\nid: x\0y\ndata: d\n\n"]),
            vec![
                ev("message", "a", "1"),
                ev("message", "b", "1"),
                ev("message", "c", ""),
                ev("message", "d", ""),
            ]
        );
        // An id without data updates the last event ID string only.
        assert_eq!(
            parse(&[b"id: 7\n\ndata: a\n\n"]),
            vec![StreamItem::Id("7".into()), ev("message", "a", "7")]
        );
        // A reconnection starts with the source's last event ID.
        let mut p = EventStreamParser::new("41");
        assert_eq!(p.feed(b"data: z\n\n"), vec![ev("message", "z", "41")]);
    }

    #[test]
    fn retry_takes_digits_only() {
        assert_eq!(
            parse(&[
                b"retry: 1500\nretry: 1x\nretry:\nretry: -1\nretry: 2.5\nretry:  3\nretry:0\n\n"
            ]),
            vec![StreamItem::Retry(1500), StreamItem::Retry(0)]
        );
        assert_eq!(
            parse(&[b"retry: 99999999999999999999999\n"]),
            vec![StreamItem::Retry(u64::MAX)]
        );
    }

    #[test]
    fn an_unterminated_event_is_not_dispatched() {
        assert_eq!(
            parse(&[b"data: a\n\ndata: b\n"]),
            vec![ev("message", "a", "")]
        );
        assert_eq!(parse(&[b"data: a"]), vec![]);
        // A NUL in data is kept.
        assert_eq!(parse(&[b"data: a\0b\n\n"]), vec![ev("message", "a\0b", "")]);
    }
}
