//! Consent freshness (RFC 7675) as the page sees it: a connected peer
//! that has sent nothing for a while is "disconnected", and after the
//! consent timeout "failed". The ICE agent keeps checking the pair; any
//! datagram from the remote (a consent check, its answer, media or data)
//! counts as fresh consent, and brings a disconnected peer back.
//!
//! Sans-IO: every call takes `now`, so tests drive it with their own
//! clock.

use std::time::{Duration, Instant};

/// Silence after which a connected peer shows "disconnected". The agent
/// checks a nominated pair at least every 3 s, so a live remote is never
/// silent this long.
pub(crate) const DISCONNECTED_AFTER: Duration = Duration::from_secs(5);
/// Silence after which consent has expired (RFC 7675 §5.1: 30 s): the
/// connection fails.
pub(crate) const FAILED_AFTER: Duration = Duration::from_secs(30);

/// What consent says about a connected peer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Verdict {
    Fresh,
    Disconnected,
    Expired,
}

#[derive(Debug)]
pub(crate) struct Consent {
    last: Instant,
}

impl Consent {
    pub(crate) fn new(now: Instant) -> Self {
        Self { last: now }
    }

    /// A datagram arrived from the remote.
    pub(crate) fn received(&mut self, now: Instant) {
        self.last = self.last.max(now);
    }

    pub(crate) fn verdict(&self, now: Instant) -> Verdict {
        let silent = now.saturating_duration_since(self.last);
        if silent >= FAILED_AFTER {
            Verdict::Expired
        } else if silent >= DISCONNECTED_AFTER {
            Verdict::Disconnected
        } else {
            Verdict::Fresh
        }
    }

    /// When the verdict next changes if nothing arrives.
    pub(crate) fn next_change(&self, now: Instant) -> Instant {
        match self.verdict(now) {
            Verdict::Fresh => self.last + DISCONNECTED_AFTER,
            Verdict::Disconnected => self.last + FAILED_AFTER,
            // Nothing more to wait for.
            Verdict::Expired => now + FAILED_AFTER,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn silence_disconnects_then_expires() {
        let t0 = Instant::now();
        let c = Consent::new(t0);
        assert_eq!(c.verdict(t0), Verdict::Fresh);
        assert_eq!(c.verdict(t0 + Duration::from_millis(4999)), Verdict::Fresh);
        assert_eq!(c.next_change(t0), t0 + DISCONNECTED_AFTER);
        assert_eq!(c.verdict(t0 + DISCONNECTED_AFTER), Verdict::Disconnected);
        assert_eq!(
            c.next_change(t0 + DISCONNECTED_AFTER),
            t0 + FAILED_AFTER
        );
        assert_eq!(c.verdict(t0 + FAILED_AFTER), Verdict::Expired);
    }

    #[test]
    fn packets_restore_consent() {
        let t0 = Instant::now();
        let mut c = Consent::new(t0);
        let later = t0 + Duration::from_secs(7);
        assert_eq!(c.verdict(later), Verdict::Disconnected);
        c.received(later);
        assert_eq!(c.verdict(later), Verdict::Fresh);
        assert_eq!(c.verdict(later + Duration::from_secs(4)), Verdict::Fresh);
        // An older timestamp does not move consent back.
        c.received(t0);
        assert_eq!(c.verdict(later + Duration::from_secs(4)), Verdict::Fresh);
    }
}
