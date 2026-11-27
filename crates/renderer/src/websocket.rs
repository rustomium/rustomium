//! WebSockets for the renderer's pages and workers: `new WebSocket()`
//! becomes a socket of the network service on this renderer's site-locked
//! connection ([`NetClient::open_websocket`]), which derives the `Origin`
//! from the lock, applies the first-party cookie rule and runs the
//! connection. Its events go straight to the creating runtime's inbox
//! (the bindings' [`SocketSink`]), from the client's dispatcher thread.

use rustomium_bindings::websocket::{
    SocketEvent, SocketHandle, SocketMessage, SocketRequest, SocketSink,
};
use rustomium_net::{
    NetClient, WebSocketEvent, WebSocketHandle, WebSocketMessage, WebSocketRequest,
};
use rustomium_url::Url;

#[derive(Debug)]
struct Handle(WebSocketHandle);

impl SocketHandle for Handle {
    fn send(&self, message: SocketMessage) {
        self.0.send(match message {
            SocketMessage::Text(t) => WebSocketMessage::Text(t),
            SocketMessage::Binary(b) => WebSocketMessage::Binary(b),
        });
    }

    fn close(&self, code: Option<u16>, reason: &str) {
        self.0.close(code, reason);
    }

    fn consumed(&self, bytes: u64) {
        self.0.grant_credit(bytes);
    }
}

/// The renderer's policy for a script's WebSocket (the bindings checked
/// the URL already; the network service checks everything again).
fn check(client: &str, url: &str) -> Result<(), String> {
    let u = Url::parse(url).map_err(|_| format!("invalid URL '{url}'"))?;
    if !matches!(u.scheme(), "ws" | "wss") {
        return Err(format!(
            "the {}: scheme is not a WebSocket scheme",
            u.scheme()
        ));
    }
    let secure_client = Url::parse(client).is_ok_and(|c| c.scheme() == "https");
    if secure_client && u.scheme() == "ws" {
        return Err(
            "an insecure WebSocket connection may not be initiated from a page loaded over HTTPS"
                .into(),
        );
    }
    Ok(())
}

/// Opens a WebSocket for a page or worker whose document (or script) is
/// at `request.client`.
pub(crate) fn connect(
    net: &NetClient,
    request: SocketRequest,
    sink: SocketSink,
) -> Result<Box<dyn SocketHandle>, String> {
    check(&request.client, &request.url)?;
    let origin = (request.origin != "null").then_some(request.origin);
    let handle = net.open_websocket(
        WebSocketRequest {
            url: request.url,
            protocols: request.protocols,
            origin,
        },
        std::sync::Arc::new(move |event| {
            sink(match event {
                WebSocketEvent::Opened {
                    protocol,
                    extensions,
                } => SocketEvent::Open {
                    protocol,
                    extensions,
                },
                WebSocketEvent::Message(WebSocketMessage::Text(t)) => {
                    SocketEvent::Message(SocketMessage::Text(t))
                }
                WebSocketEvent::Message(WebSocketMessage::Binary(b)) => {
                    SocketEvent::Message(SocketMessage::Binary(b))
                }
                WebSocketEvent::Sent(n) => SocketEvent::Sent(n),
                WebSocketEvent::Closed {
                    code,
                    reason,
                    clean,
                    error,
                } => SocketEvent::Closed {
                    code,
                    reason,
                    clean,
                    error,
                },
            });
        }),
    );
    Ok(Box::new(Handle(handle)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mixed_content_is_refused() {
        assert!(check("https://a.test/", "ws://a.test/").is_err());
        assert!(check("https://a.test/", "wss://a.test/").is_ok());
        assert!(check("http://a.test/", "ws://a.test/").is_ok());
        assert!(check("http://a.test/", "https://a.test/").is_err());
    }
}
