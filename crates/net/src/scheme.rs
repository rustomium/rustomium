//! Embedder-defined URL schemes (`app://`, ...): the service forwards such
//! fetches to its control connection, whose client answers with a handler
//! the embedder installed ([`crate::NetClient::set_scheme_handler`]).
//!
//! The round trip uses the service's IPC protocol
//! ([`FromNetwork::SchemeRequest`] / [`ToNetwork::SchemeResponse`]), so it
//! works the same whether the service runs on a thread or in its own
//! process: the handler always runs in the embedder's process.
//!
//! [`ToNetwork::SchemeResponse`]: crate::protocol::ToNetwork::SchemeResponse

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, PoisonError};
use std::time::Duration;

use rustomium_ipc::Sender;
use rustomium_url::Url;
use tokio::sync::oneshot;

use crate::error::NetError;
use crate::fetch::{Emit, Event, FetchContext};
use crate::protocol::{
    FetchRequest, FromNetwork, ResponseHead, ResponseType, SchemeRequest, SchemeRequestId,
    SchemeResponse,
};

/// The service side: sends requests on the control connection and matches
/// the answers.
pub(crate) struct SchemeBridge {
    control: Sender<FromNetwork>,
    next: AtomicU64,
    waiting: Mutex<HashMap<SchemeRequestId, oneshot::Sender<Option<Box<SchemeResponse>>>>>,
}

impl SchemeBridge {
    pub(crate) fn new(control: Sender<FromNetwork>) -> SchemeBridge {
        SchemeBridge {
            control,
            next: AtomicU64::new(1),
            waiting: Mutex::new(HashMap::new()),
        }
    }

    /// Delivers the client's answer.
    pub(crate) fn answer(&self, id: SchemeRequestId, response: Option<Box<SchemeResponse>>) {
        let waiter = self
            .waiting
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&id);
        if let Some(w) = waiter {
            let _ = w.send(response);
        }
    }

    fn forget(&self, id: SchemeRequestId) {
        self.waiting
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&id);
    }
}

/// Fetches `url` (a custom scheme) through the client's handler.
pub(crate) async fn fetch(
    ctx: &FetchContext,
    request: FetchRequest,
    url: &Url,
    emit: &mut Emit<'_>,
) -> Result<(), NetError> {
    let bridge = &ctx.schemes;
    let id = SchemeRequestId(bridge.next.fetch_add(1, Ordering::Relaxed));
    let (tx, rx) = oneshot::channel();
    bridge
        .waiting
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .insert(id, tx);
    let message = FromNetwork::SchemeRequest {
        id,
        request: Box::new(SchemeRequest {
            url: url.href(),
            method: request.method.clone(),
            headers: request.headers.clone(),
            body: request.body.clone(),
            destination: request.destination,
        }),
    };
    if bridge.control.send(message).is_err() {
        bridge.forget(id);
        return Err(NetError::UnsupportedScheme(url.scheme().to_owned()));
    }
    let timeout =
        Duration::from_millis(request.timeout_ms.unwrap_or(ctx.config.request_timeout_ms));
    let answer = match tokio::time::timeout(timeout, rx).await {
        Ok(Ok(answer)) => answer,
        Ok(Err(_)) => None,
        Err(_) => {
            bridge.forget(id);
            return Err(NetError::Timeout);
        }
    };
    let Some(response) = answer else {
        return Err(NetError::UnsupportedScheme(format!(
            "{} (no resource for {})",
            url.scheme(),
            url.href()
        )));
    };
    let response = *response;
    if response.body.len() as u64 > ctx.config.max_body_size {
        return Err(NetError::BodyTooLarge);
    }
    let head = ResponseHead {
        url_list: vec![url.href()],
        status: response.status,
        status_text: if (200..300).contains(&response.status) {
            "OK".into()
        } else {
            String::new()
        },
        headers: response.headers,
        http_version: String::new(),
        response_type: ResponseType::Basic,
        timing: Box::default(),
    };
    if !emit(Event::Head(head)) {
        return Err(NetError::Cancelled);
    }
    crate::fetch::emit_body(emit, response.body)
}
