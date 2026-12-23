//! Leaving the page: `beforeunload`, and `pagehide`, `visibilitychange` and
//! `unload` before its document goes (`rustomium_bindings::unload`).

use std::time::Duration;

use rustomium_script::{NavigationRequest, Page};

use super::Renderer;
use crate::protocol::FromRenderer;

/// How long an exiting renderer waits for its last requests
/// (`sendBeacon()`) to be answered.
const LAST_REQUESTS: Duration = Duration::from_secs(2);

/// Where the page is with being left.
#[derive(Debug, Default)]
pub(super) struct Leaving {
    /// The browser was told that the page may ask the user to stay.
    may_ask: bool,
    /// `beforeunload` was fired for the navigation that comes next.
    fired: bool,
}

impl Renderer {
    /// Runs `f`, events of leaving the page: navigations its scripts start
    /// meanwhile are ignored.
    pub(super) fn leaving<R>(&mut self, f: impl FnOnce(&mut Page) -> R) -> Option<R> {
        self.process_outbox();
        let doc = self.doc.as_mut()?;
        crate::netstream::set_unloading(true);
        let r = doc.with_page(f);
        crate::netstream::set_unloading(false);
        // (What the page notes in its history entry is kept.)
        doc.outbox.borrow_mut().navigations.retain(|n| {
            matches!(
                n,
                NavigationRequest::HistoryEntry(_)
                    | NavigationRequest::UrlChanged { replace: true, .. }
            )
        });
        self.process_outbox();
        r
    }

    /// The browser asks before it leaves the page.
    pub(super) fn before_unload(&mut self) {
        self.leaving_state.fired = true;
        let asks = self.leaving(Page::before_unload).unwrap_or(false);
        self.send(FromRenderer::BeforeUnloadDone(asks && self.touched()));
    }

    /// A navigation starts: fires `beforeunload` if the browser did not ask
    /// (the page cannot stop it then).
    pub(super) fn navigation_starts(&mut self) {
        if !std::mem::replace(&mut self.leaving_state.fired, true) {
            self.leaving(Page::before_unload);
        }
    }

    /// The navigation was given up.
    pub(super) fn navigation_stopped(&mut self) {
        self.leaving_state.fired = false;
    }

    /// The document goes.
    pub(super) fn unload(&mut self) {
        self.leaving(Page::unload);
        self.leaving_state = Leaving::default();
    }

    /// The renderer exits.
    pub(super) fn unload_and_exit(&mut self) {
        self.navigation_starts();
        self.unload();
        self.doc = None;
        self.drop_kept(0);
        crate::netstream::finish_kept(LAST_REQUESTS);
    }

    /// Whether the user interacted with the page.
    fn touched(&self) -> bool {
        self.doc
            .as_ref()
            .is_some_and(|d| d.outbox.borrow().sticky_activation)
    }

    /// Tells the browser when the page starts or stops being one that may
    /// ask the user to stay.
    pub(super) fn report_may_ask(&mut self) {
        let may_ask = self.touched()
            && self
                .doc
                .as_mut()
                .and_then(|d| d.with_page(Page::listens_before_unload))
                .unwrap_or(false);
        if may_ask != self.leaving_state.may_ask {
            self.leaving_state.may_ask = may_ask;
            self.send(FromRenderer::MayAskToStay(may_ask));
        }
    }
}
