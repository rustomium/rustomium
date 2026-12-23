//! Violations found by whoever followed the redirects of a request (or asks
//! for more in its name, as a worker does with the imports of its script),
//! waiting for the document that made it.
//!
//! The network client puts them here as the response (or the failure)
//! arrives, on its own threads; the document takes them in the task that
//! delivers its reports. A page without a policy only pays for one atomic
//! load.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Mutex, PoisonError};

use crate::{Effective, Guard, GuardOwner};

/// More than this many are dropped: their document is gone.
const MAX_PENDING: usize = 1000;

/// A violation by a redirect, or by a request in the document's name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Redirected {
    /// Who made the request.
    pub owner: GuardOwner,
    /// Its directive.
    pub effective: Effective,
    /// Its URL (never the one it was redirected to).
    pub url: String,
    /// Whether it is the URL that is forbidden, not where it redirected to.
    pub direct: bool,
    /// The indices of the violated policies.
    pub policies: Vec<u32>,
}

static COUNT: AtomicUsize = AtomicUsize::new(0);
static PENDING: Mutex<Vec<Redirected>> = Mutex::new(Vec::new());

/// Adds the violations of the request for `url` that `guard` belongs to, by
/// where it was redirected to.
pub fn push(guard: &Guard, url: &str, policies: &[u32]) {
    add(guard, url, policies, false);
}

/// Checks another request that the owner of `guard` is asked about, for
/// `url`: whether it is blocked. The violations are added.
pub fn request(guard: &Guard, url: &str) -> bool {
    let Ok(parsed) = rustomium_url::Url::parse(url) else {
        return false;
    };
    let (blocked, policies) = guard.request(&parsed);
    add(guard, url, &policies, true);
    blocked
}

fn add(guard: &Guard, url: &str, policies: &[u32], direct: bool) {
    if policies.is_empty() {
        return;
    }
    let mut list = PENDING.lock().unwrap_or_else(PoisonError::into_inner);
    if list.len() >= MAX_PENDING {
        list.remove(0);
    }
    list.push(Redirected {
        owner: guard.owner,
        effective: guard.effective,
        url: url.to_owned(),
        direct,
        policies: policies.to_vec(),
    });
    COUNT.store(list.len(), Ordering::Release);
}

/// Checks the response to the request for `url`, which came from `last`:
/// whether `guard` blocks it. The violations are added.
pub fn check(guard: Option<&Guard>, url: &str, last: &str) -> bool {
    let Some(guard) = guard.filter(|_| url != last) else {
        return false;
    };
    let Ok(last) = rustomium_url::Url::parse(last) else {
        return false;
    };
    let (blocked, policies) = guard.redirect(&last);
    push(guard, url, &policies);
    blocked
}

/// Whether the script environment `environment` has violations here.
pub fn any(environment: u64) -> bool {
    COUNT.load(Ordering::Acquire) != 0
        && PENDING
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .iter()
            .any(|r| r.owner.environment == environment)
}

/// Takes the violations of `environment`.
pub fn take(environment: u64) -> Vec<Redirected> {
    if COUNT.load(Ordering::Acquire) == 0 {
        return Vec::new();
    }
    let mut list = PENDING.lock().unwrap_or_else(PoisonError::into_inner);
    let (mine, rest) = std::mem::take(&mut *list)
        .into_iter()
        .partition(|r| r.owner.environment == environment);
    *list = rest;
    COUNT.store(list.len(), Ordering::Release);
    mine
}
