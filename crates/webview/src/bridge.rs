//! The JS ↔ host bridge: host functions callable from page JavaScript,
//! messages in both directions, and script evaluation with results.

use std::fmt;
use std::future::Future;
use std::pin::Pin;
use std::sync::mpsc;
use std::sync::{Arc, Mutex, PoisonError};
use std::task::{Context, Poll};

use serde_json::Value;

use crate::types::Waker;

/// Which documents may use the JS bridge: call registered handlers, send
/// messages to the host, and receive [`WebView::post_message`](crate::WebView::post_message).
///
/// The check uses the URL of the document as the renderer reports it,
/// cross-checked against the site the renderer was started for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BridgeAccess {
    /// Content the host loaded itself: documents from
    /// [`WebView::load_html`](crate::WebView::load_html), custom schemes
    /// ([`WebContext::register_scheme`](crate::WebContext::register_scheme))
    /// and `file:` URLs. Default: `true`.
    pub local_content: bool,
    /// Web origins that may use the bridge, as `scheme://host[:port]`
    /// (e.g. `https://app.example.com`). Default: none.
    pub origins: Vec<String>,
    /// Allow every document, including arbitrary web pages. Only for
    /// trusted content. Default: `false`.
    pub any_origin: bool,
}

impl Default for BridgeAccess {
    fn default() -> Self {
        BridgeAccess {
            local_content: true,
            origins: Vec::new(),
            any_origin: false,
        }
    }
}

impl BridgeAccess {
    /// Only content the host loaded itself (the default).
    pub fn local_only() -> BridgeAccess {
        BridgeAccess::default()
    }

    /// Local content plus these web origins.
    pub fn with_origins<I, S>(origins: I) -> BridgeAccess
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        BridgeAccess {
            origins: origins.into_iter().map(Into::into).collect(),
            ..BridgeAccess::default()
        }
    }

    /// Whether a document at `url` (from `load_html` if `from_html`) may
    /// use the bridge.
    pub(crate) fn allows(&self, url: &str, from_html: bool) -> bool {
        if self.any_origin {
            return true;
        }
        let Ok(u) = rustomium_url::Url::parse(url) else {
            return false;
        };
        let local =
            from_html || u.scheme() == "file" || rustomium_net::is_custom_scheme(u.scheme());
        if self.local_content && local {
            return true;
        }
        let origin = origin_key(&u);
        self.origins
            .iter()
            .any(|o| o.trim_end_matches('/').eq_ignore_ascii_case(&origin))
    }
}

/// `scheme://host[:port]` of a URL (also for custom schemes, whose
/// origins are opaque per the URL standard).
pub(crate) fn origin_key(u: &rustomium_url::Url) -> String {
    let origin = u.origin();
    if !origin.is_opaque() {
        return origin.ascii_serialization();
    }
    let host = u.host_with_port();
    if host.is_empty() {
        format!("{}:", u.scheme())
    } else {
        format!("{}://{}", u.scheme(), host)
    }
}

/// An error from page JavaScript (a thrown exception or rejected promise,
/// as text) or from the bridge.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JsError {
    /// The description (e.g. `TypeError: x is not a function`).
    pub message: String,
}

impl fmt::Display for JsError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for JsError {}

impl JsError {
    pub(crate) fn new(message: impl Into<String>) -> JsError {
        JsError {
            message: message.into(),
        }
    }
}

#[derive(Default)]
struct EvalSlot {
    result: Option<Result<Value, JsError>>,
    waker: Option<std::task::Waker>,
}

/// The pending result of [`WebView::evaluate_js`](crate::WebView::evaluate_js).
///
/// Results arrive while the host pumps the view
/// ([`WebView::poll_events`](crate::WebView::poll_events) or a `wait_*`
/// method). Await the handle (it is a [`Future`]), check it with
/// [`EvalHandle::try_result`], or use
/// [`WebView::evaluate_js_blocking`](crate::WebView::evaluate_js_blocking).
pub struct EvalHandle {
    slot: Arc<Mutex<EvalSlot>>,
}

impl fmt::Debug for EvalHandle {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("EvalHandle")
            .field("ready", &self.is_ready())
            .finish()
    }
}

impl EvalHandle {
    pub(crate) fn pair() -> (EvalHandle, EvalResolver) {
        let slot: Arc<Mutex<EvalSlot>> = Arc::default();
        (EvalHandle { slot: slot.clone() }, EvalResolver { slot })
    }

    /// Whether the result arrived.
    pub fn is_ready(&self) -> bool {
        self.slot
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .result
            .is_some()
    }

    /// Takes the result if it arrived (later calls return `None`).
    pub fn try_result(&self) -> Option<Result<Value, JsError>> {
        self.slot
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .result
            .take()
    }
}

impl Future for EvalHandle {
    type Output = Result<Value, JsError>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let mut slot = self.slot.lock().unwrap_or_else(PoisonError::into_inner);
        match slot.result.take() {
            Some(r) => Poll::Ready(r),
            None => {
                slot.waker = Some(cx.waker().clone());
                Poll::Pending
            }
        }
    }
}

/// The view's side of an [`EvalHandle`].
pub(crate) struct EvalResolver {
    slot: Arc<Mutex<EvalSlot>>,
}

impl EvalResolver {
    pub(crate) fn resolve(self, result: Result<Value, JsError>) {
        let waker = {
            let mut slot = self.slot.lock().unwrap_or_else(PoisonError::into_inner);
            slot.result = Some(result);
            slot.waker.take()
        };
        if let Some(w) = waker {
            w.wake();
        }
    }
}

/// An answer to a host function call, sent back to the view.
pub(crate) struct Reply {
    pub(crate) epoch: u64,
    pub(crate) document: u64,
    pub(crate) id: u64,
    pub(crate) result: Result<Value, String>,
}

/// Completes a call to a handler registered with
/// [`WebView::register_async_handler`](crate::WebView::register_async_handler),
/// possibly later and from another thread. Dropping it unanswered rejects
/// the page's promise.
pub struct Responder {
    reply: Option<(mpsc::Sender<Reply>, u64, u64, u64)>,
    waker: Option<Waker>,
}

impl fmt::Debug for Responder {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Responder")
            .field("answered", &self.reply.is_none())
            .finish()
    }
}

impl Responder {
    pub(crate) fn new(
        tx: mpsc::Sender<Reply>,
        epoch: u64,
        document: u64,
        id: u64,
        waker: Option<Waker>,
    ) -> Responder {
        Responder {
            reply: Some((tx, epoch, document, id)),
            waker,
        }
    }

    fn send(&mut self, result: Result<Value, String>) {
        if let Some((tx, epoch, document, id)) = self.reply.take() {
            let _ = tx.send(Reply {
                epoch,
                document,
                id,
                result,
            });
            if let Some(w) = &self.waker {
                w();
            }
        }
    }

    /// Resolves the page's promise with `value`.
    pub fn resolve(mut self, value: Value) {
        self.send(Ok(value));
    }

    /// Rejects the page's promise with an `Error` whose message is `message`.
    pub fn reject(mut self, message: impl Into<String>) {
        self.send(Err(message.into()));
    }
}

impl Drop for Responder {
    fn drop(&mut self) {
        self.send(Err("the host did not answer".into()));
    }
}

/// A registered host function.
pub(crate) enum Handler {
    Sync(Box<dyn FnMut(Value) -> Result<Value, String>>),
    Async(Box<dyn FnMut(Value, Responder)>),
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn access_rules() {
        let def = BridgeAccess::default();
        assert!(def.allows("app://bundle/index.html", false));
        assert!(def.allows("https://example.com/", true));
        assert!(def.allows("file:///C:/app/index.html", false));
        assert!(!def.allows("https://example.com/", false));
        let web = BridgeAccess::with_origins(["https://example.com"]);
        assert!(web.allows("https://example.com/a?b", false));
        assert!(!web.allows("https://example.com.evil.test/", false));
        assert!(!web.allows("http://example.com/", false));
        let none = BridgeAccess {
            local_content: false,
            ..BridgeAccess::default()
        };
        assert!(!none.allows("app://bundle/", false));
        assert!(
            BridgeAccess {
                any_origin: true,
                ..none
            }
            .allows("https://x.test/", false)
        );
    }

    #[test]
    fn eval_handles_resolve_once() {
        let (handle, resolver) = EvalHandle::pair();
        assert!(handle.try_result().is_none());
        resolver.resolve(Ok(Value::from(3)));
        assert_eq!(handle.try_result(), Some(Ok(Value::from(3))));
        assert_eq!(handle.try_result(), None);
    }
}
