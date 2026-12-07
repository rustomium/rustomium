//! The renderer's link to the GL service (WebGL, `docs/design-webgl.md`).
//!
//! The first WebGL context asks the browser for the link
//! (`FromRenderer::WebGlConnect`) and blocks until the answer
//! (`ToRenderer::WebGlLink`), which the IPC forwarder thread hands over
//! through [`deliver`] (the page thread is the one waiting). The link is
//! then shared by every context of this thread.

use std::cell::RefCell;
use std::collections::VecDeque;
use std::rc::Rc;
use std::sync::{Condvar, Mutex, PoisonError};
use std::time::{Duration, Instant};

use rustomium_ipc::os::{LinkEnd, TransferToken};
use rustomium_ipc::{Receiver, Sender};
use rustomium_webgl::context::Transport;
use rustomium_webgl::protocol::{FromGl, ToGl};

use crate::protocol::FromRenderer;

/// How long a context creation waits for the browser.
const CONNECT_WAIT: Duration = Duration::from_secs(5);
/// How long a readback waits for the GL service.
const CALL_WAIT: Duration = Duration::from_secs(5);

type Waker = std::sync::Arc<dyn Fn() + Send + Sync>;

struct Broker {
    sender: Option<(Sender<FromRenderer>, Option<Waker>)>,
    /// The browser's answers in order (`None`: refused). Threads (the
    /// page and workers with `OffscreenCanvas` contexts) may connect at
    /// the same time; each takes one answer.
    answers: VecDeque<Option<TransferToken>>,
    /// Connections asked for and not answered yet.
    waiting: usize,
}

static BROKER: Mutex<Broker> = Mutex::new(Broker {
    sender: None,
    answers: VecDeque::new(),
    waiting: 0,
});
static ANSWERED: Condvar = Condvar::new();

/// Installs the channel to the browser (renderer start).
pub(crate) fn init(sender: Sender<FromRenderer>, waker: Option<Waker>) {
    BROKER.lock().unwrap_or_else(PoisonError::into_inner).sender = Some((sender, waker));
}

/// Hands the browser's answer to the waiting page thread (forwarder).
pub(crate) fn deliver(token: Option<TransferToken>) {
    let mut b = BROKER.lock().unwrap_or_else(PoisonError::into_inner);
    // An answer nobody waits for any more (timed out) is dropped.
    if b.waiting > b.answers.len() {
        b.answers.push_back(token);
    }
    drop(b);
    ANSWERED.notify_all();
}

thread_local! {
    static LINK: RefCell<Option<Rc<LinkTransport>>> = const { RefCell::new(None) };
    static REFUSED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// The GL link of this thread (connecting on first use).
pub(crate) fn transport() -> Option<Rc<dyn Transport>> {
    if let Some(t) = LINK.with(|l| l.borrow().clone()) {
        if !t.broken.get() {
            return Some(t);
        }
        LINK.with(|l| *l.borrow_mut() = None);
    }
    if REFUSED.with(|r| r.get()) {
        return None;
    }
    let token = connect();
    let Some(token) = token else {
        REFUSED.with(|r| r.set(true));
        return None;
    };
    let endpoint = LinkEnd::claim(token)
        .ok()?
        .into_endpoint::<ToGl, FromGl>()
        .ok()?;
    let t = Rc::new(LinkTransport {
        sender: endpoint.sender,
        receiver: endpoint.receiver,
        pending: RefCell::new(Vec::new()),
        broken: std::cell::Cell::new(false),
    });
    LINK.with(|l| *l.borrow_mut() = Some(t.clone()));
    Some(t)
}

fn connect() -> Option<TransferToken> {
    let mut b = BROKER.lock().unwrap_or_else(PoisonError::into_inner);
    let (sender, waker) = b.sender.clone()?;
    if sender.send(FromRenderer::WebGlConnect).is_err() {
        return None;
    }
    b.waiting += 1;
    if let Some(w) = &waker {
        w();
    }
    let deadline = Instant::now() + CONNECT_WAIT;
    loop {
        if let Some(a) = b.answers.pop_front() {
            b.waiting -= 1;
            return a;
        }
        let now = Instant::now();
        if now >= deadline {
            b.waiting -= 1;
            return None;
        }
        b = ANSWERED
            .wait_timeout(b, deadline - now)
            .unwrap_or_else(PoisonError::into_inner)
            .0;
    }
}

struct LinkTransport {
    sender: Sender<ToGl>,
    receiver: Receiver<FromGl>,
    pending: RefCell<Vec<FromGl>>,
    broken: std::cell::Cell<bool>,
}

impl Transport for LinkTransport {
    fn send(&self, msg: ToGl) -> bool {
        let ok = self.sender.send(msg).is_ok();
        if !ok {
            self.broken.set(true);
        }
        ok
    }

    fn call(&self, msg: ToGl, want: &dyn Fn(&FromGl) -> bool) -> Option<FromGl> {
        if !self.send(msg) {
            return None;
        }
        let deadline = Instant::now() + CALL_WAIT;
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return None;
            }
            match self.receiver.recv_timeout(left) {
                Ok(Some(m)) if want(&m) => return Some(m),
                Ok(Some(m)) => self.pending.borrow_mut().push(m),
                Ok(None) => return None,
                Err(_) => {
                    self.broken.set(true);
                    return None;
                }
            }
        }
    }

    fn requeue(&self, msgs: Vec<FromGl>) {
        self.pending.borrow_mut().extend(msgs);
    }

    fn poll(&self) -> Vec<FromGl> {
        let mut out = std::mem::take(&mut *self.pending.borrow_mut());
        loop {
            match self.receiver.try_recv() {
                Ok(Some(m)) => out.push(m),
                Ok(None) => break,
                Err(_) => {
                    self.broken.set(true);
                    break;
                }
            }
        }
        out
    }
}
