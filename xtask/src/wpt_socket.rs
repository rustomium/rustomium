//! The WebSocket server of the WPT runner: `/echo` on the ports of `ws:` and
//! `wss:`, in process.

use rustomium_bindings::websocket::{
    SocketEvent, SocketHandle, SocketMessage, SocketRequest, SocketSink,
};

struct Echo {
    sink: SocketSink,
}

impl std::fmt::Debug for Echo {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Echo")
    }
}

fn closed(code: u16, reason: &str, error: Option<String>) -> SocketEvent {
    SocketEvent::Closed {
        code,
        reason: reason.to_owned(),
        clean: error.is_none(),
        error,
    }
}

impl SocketHandle for Echo {
    fn send(&self, message: SocketMessage) {
        let bytes = match &message {
            SocketMessage::Text(t) => t.len(),
            SocketMessage::Binary(b) => b.len(),
        };
        // (`echo_wsh.py`: the server says it back and hangs up.)
        let over = message == SocketMessage::Text("Goodbye".into());
        (self.sink)(SocketEvent::Sent(bytes as u64));
        (self.sink)(SocketEvent::Message(message));
        if over {
            (self.sink)(closed(1000, "", None));
        }
    }

    fn close(&self, code: Option<u16>, reason: &str) {
        (self.sink)(closed(code.unwrap_or(1005), reason, None));
    }

    fn consumed(&self, _bytes: u64) {}
}

/// Connects to the server `request` names.
pub(crate) fn connect(
    request: &SocketRequest,
    sink: SocketSink,
) -> Result<Box<dyn SocketHandle>, String> {
    let url = rustomium_url::Url::parse(&request.url).map_err(|e| e.to_string())?;
    let port = match url.scheme() {
        "ws" => 8888,
        _ => 8889,
    };
    if url.port() == Some(port) && url.pathname() == "/echo" {
        sink(SocketEvent::Open {
            protocol: String::new(),
            extensions: String::new(),
        });
    } else {
        let e = format!("Error during WebSocket handshake with {}", request.url);
        sink(closed(1006, "", Some(e)));
    }
    Ok(Box::new(Echo { sink }))
}
