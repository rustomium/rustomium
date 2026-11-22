//! Cookie persistence on the service side: loading the browser's stored
//! cookies and sending snapshots after changes (see `cookie_persist.rs`).

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, PoisonError};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use rustomium_ipc::Sender;

use crate::fetch::FetchContext;
use crate::protocol::{FromNetwork, ToNetwork};

/// How often a changed jar is snapshotted.
const INTERVAL: Duration = Duration::from_secs(2);

/// The snapshot thread.
pub(crate) struct CookieSync {
    stop: Arc<AtomicBool>,
    /// Snapshots are on (set by the first `LoadCookies`).
    pub(crate) enabled: Arc<AtomicBool>,
    ctx: Arc<FetchContext>,
    sender: Sender<FromNetwork>,
}

fn snapshot(ctx: &FetchContext, sender: &Sender<FromNetwork>, enabled: &AtomicBool, force: bool) {
    if !enabled.load(Ordering::Acquire) {
        return;
    }
    let list = {
        let mut jar = ctx.cookies.lock().unwrap_or_else(PoisonError::into_inner);
        if !jar.take_dirty() && !force {
            return;
        }
        jar.persistent_snapshot(SystemTime::now())
    };
    let _ = sender.send(FromNetwork::Cookies(list));
}

impl CookieSync {
    /// Starts the snapshot thread.
    pub(crate) fn start(ctx: Arc<FetchContext>, sender: Sender<FromNetwork>) -> CookieSync {
        let stop: Arc<AtomicBool> = Arc::default();
        let enabled: Arc<AtomicBool> = Arc::default();
        let (s, c, tx, on) = (stop.clone(), ctx.clone(), sender.clone(), enabled.clone());
        let _ = std::thread::Builder::new()
            .name("rustomium-net-cookies".into())
            .spawn(move || {
                while !s.load(Ordering::Acquire) {
                    std::thread::park_timeout(INTERVAL);
                    if !s.load(Ordering::Acquire) {
                        snapshot(&c, &tx, &on, false);
                    }
                }
            });
        CookieSync {
            stop,
            enabled,
            ctx,
            sender,
        }
    }

    /// Sends a last snapshot if needed and stops the thread.
    pub(crate) fn stop(self) {
        self.stop.store(true, Ordering::Release);
        snapshot(&self.ctx, &self.sender, &self.enabled, false);
    }
}

/// Handles a cookie management message from the browser.
pub(crate) fn handle(
    ctx: &FetchContext,
    sender: &Sender<FromNetwork>,
    enabled: &AtomicBool,
    msg: ToNetwork,
) {
    match msg {
        ToNetwork::LoadCookies(list) => {
            let mut jar = ctx.cookies.lock().unwrap_or_else(PoisonError::into_inner);
            jar.load_persistent(list, SystemTime::now());
            // Loading is not a change worth writing back.
            jar.take_dirty();
            enabled.store(true, Ordering::Release);
        }
        ToNetwork::ClearCookies { since_ms } => {
            ctx.cookies
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .clear_since(
                    since_ms.map(|ms| UNIX_EPOCH + Duration::from_millis(ms.max(0) as u64)),
                );
            snapshot(ctx, sender, enabled, false);
        }
        ToNetwork::FlushCookies => snapshot(ctx, sender, enabled, false),
        _ => {}
    }
}
