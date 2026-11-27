//! Consumer-driven flow control for fetches that ask for it
//! ([`FetchRequest::credit`](crate::FetchRequest::credit)): media streams,
//! whose consumer (a player's buffer) decides how far ahead to download.
//!
//! Each such fetch runs with a [`FlowGate`] in a task-local slot. The body
//! loop waits for credit before reading the next chunk from the socket
//! ([`wait_for_credit`]) and spends what it delivers ([`consume`]); the
//! client adds credit with `ToNetwork::Credit`. Not reading the socket lets
//! TCP flow control slow the server down, so a paused 2 GB video does not
//! end up in memory. Fetches without a gate are unaffected.

use std::future::Future;
use std::sync::{Arc, Mutex, PoisonError};

use tokio::sync::Notify;

/// The credit of one fetch.
#[derive(Debug)]
pub(crate) struct FlowGate {
    /// Bytes the fetch may still deliver (negative: it overshot by the
    /// last chunk).
    credit: Mutex<i64>,
    notify: Notify,
}

impl FlowGate {
    pub(crate) fn new(initial: u64) -> FlowGate {
        FlowGate {
            credit: Mutex::new(i64::try_from(initial).unwrap_or(i64::MAX)),
            notify: Notify::new(),
        }
    }

    /// Adds credit and wakes the fetch.
    pub(crate) fn grant(&self, bytes: u64) {
        {
            let mut c = self.credit.lock().unwrap_or_else(PoisonError::into_inner);
            *c = c.saturating_add(i64::try_from(bytes).unwrap_or(i64::MAX));
        }
        self.notify.notify_one();
    }

    pub(crate) fn available(&self) -> bool {
        *self.credit.lock().unwrap_or_else(PoisonError::into_inner) > 0
    }

    pub(crate) async fn wait(&self) {
        while !self.available() {
            // A grant between the check and here leaves a permit, so the
            // wake-up is not lost.
            self.notify.notified().await;
        }
    }

    pub(crate) fn consume(&self, bytes: usize) {
        let mut c = self.credit.lock().unwrap_or_else(PoisonError::into_inner);
        *c = c.saturating_sub(i64::try_from(bytes).unwrap_or(i64::MAX));
    }
}

tokio::task_local! {
    static FLOW: Option<Arc<FlowGate>>;
}

/// Runs `fut` (a fetch) under `gate`.
pub(crate) async fn scope<F: Future>(gate: Option<Arc<FlowGate>>, fut: F) -> F::Output {
    FLOW.scope(gate, fut).await
}

/// Waits until the current fetch may deliver more (at once without flow
/// control).
pub(crate) async fn wait_for_credit() {
    if let Ok(Some(gate)) = FLOW.try_with(Clone::clone) {
        gate.wait().await;
    }
}

/// Spends `bytes` of the current fetch's credit.
pub(crate) fn consume(bytes: usize) {
    let _ = FLOW.try_with(|g| {
        if let Some(g) = g {
            g.consume(bytes);
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn credit_gates_delivery() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let gate = Arc::new(FlowGate::new(10));
        rt.block_on(scope(Some(gate.clone()), async {
            wait_for_credit().await;
            consume(25);
            assert!(!gate.available());
            let waiter = tokio::spawn(scope(Some(gate.clone()), wait_for_credit()));
            tokio::task::yield_now().await;
            assert!(!waiter.is_finished());
            gate.grant(10);
            tokio::task::yield_now().await;
            // -15 + 10 is still no credit.
            assert!(!waiter.is_finished());
            gate.grant(6);
            waiter.await.unwrap();
        }));
        // Without a gate nothing waits.
        rt.block_on(async {
            wait_for_credit().await;
            consume(1 << 40);
        });
    }
}
