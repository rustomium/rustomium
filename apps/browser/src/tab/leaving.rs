//! Asking before a page is left: a page the user interacted with may listen
//! to `beforeunload` ([`FromRenderer::MayAskToStay`]); it is asked first,
//! and if it wants to, the user ("Leave site?"). Every other page just gets
//! its events when it goes.
//!
//! [`FromRenderer::MayAskToStay`]: rustomium_renderer::FromRenderer::MayAskToStay

use std::time::{Duration, Instant};

use rustomium_renderer::ToRenderer;

use super::{NavAction, Tab, TabUpdate, same_document};

/// How long the page may take to answer.
const PAGE_ANSWERS_WITHIN: Duration = Duration::from_secs(3);

/// What waits for the answer.
#[derive(Debug)]
enum Then {
    Navigate {
        url: String,
        action: NavAction,
        scroll_y: f32,
        post: Option<(Vec<u8>, String)>,
        guard: Option<(String, Box<rustomium_csp::Guard>)>,
        started_by: Option<(String, rustomium_net::Initiator)>,
        bypass_reload: bool,
    },
    /// The tab, or its window, closes.
    Close,
}

#[derive(Debug)]
struct Asked {
    then: Then,
    at: Instant,
    /// The page wants the user asked: the prompt shows.
    user: bool,
}

/// A tab's part of it.
#[derive(Debug, Default)]
pub(super) struct Leaving {
    /// The page may ask the user to stay.
    pub(super) may_ask: bool,
    /// The navigation that is starting was confirmed.
    confirmed: bool,
    asked: Option<Asked>,
}

impl Tab {
    /// Whether the page has to be asked before the tab is closed.
    pub(crate) fn asks_before_closing(&self) -> bool {
        self.leaving.may_ask && self.renderer.is_some()
    }

    fn ask_page(&mut self, then: Then) {
        // The prompt is up already: it decides about the latest.
        let user = self.leaving.asked.as_ref().is_some_and(|a| a.user);
        if !user {
            self.send_existing(ToRenderer::BeforeUnload);
        }
        self.leaving.asked = Some(Asked {
            then,
            at: Instant::now(),
            user,
        });
    }

    /// Puts off the navigation if the page has to be asked first.
    pub(super) fn ask_before_navigation(
        &mut self,
        url: &str,
        action: NavAction,
        scroll_y: f32,
    ) -> bool {
        let stays =
            matches!(action, NavAction::Push | NavAction::Replace) && same_document(&self.url, url);
        if self.leaving.confirmed || stays || !self.asks_before_closing() {
            return false;
        }
        let then = Then::Navigate {
            url: url.to_owned(),
            action,
            scroll_y,
            post: self.post.take(),
            guard: self.navigation_guard.take(),
            started_by: self.started_by.take(),
            bypass_reload: self.bypass_reload,
        };
        self.ask_page(then);
        true
    }

    /// Asks the page before the tab closes: [`TabUpdate::Closable`] comes
    /// if it may.
    pub(crate) fn ask_to_close(&mut self) {
        self.ask_page(Then::Close);
    }

    /// The page answered: whether it wants the user asked.
    pub(super) fn page_answered(&mut self, ask: bool, out: &mut Vec<TabUpdate>) {
        let Some(asked) = self.leaving.asked.as_mut().filter(|a| !a.user) else {
            return;
        };
        if ask {
            asked.user = true;
            let closing = matches!(asked.then, Then::Close);
            out.push(TabUpdate::ConfirmLeaving { closing });
        } else {
            self.leave(out);
        }
    }

    /// Goes on without the page's answer when it takes too long.
    pub(super) fn poll_leaving(&mut self, out: &mut Vec<TabUpdate>) {
        let gone = self.renderer.is_none();
        if self
            .leaving
            .asked
            .as_ref()
            .is_some_and(|a| gone || (!a.user && a.at.elapsed() > PAGE_ANSWERS_WITHIN))
        {
            self.leave(out);
        }
    }

    fn leave(&mut self, out: &mut Vec<TabUpdate>) {
        match self.leaving.asked.take().map(|a| a.then) {
            Some(Then::Close) => out.push(TabUpdate::Closable),
            Some(Then::Navigate {
                url,
                action,
                scroll_y,
                post,
                guard,
                started_by,
                bypass_reload,
            }) => {
                self.post = post;
                self.navigation_guard = guard;
                self.started_by = started_by;
                self.bypass_reload = bypass_reload;
                self.leaving.confirmed = true;
                self.navigate(&url, action, scroll_y);
                self.leaving.confirmed = false;
                self.bypass_reload = false;
            }
            None => {}
        }
    }

    /// The user answered. Staying, the tab shows the page's URL again.
    pub(crate) fn user_answered(&mut self, leave: bool) -> Vec<TabUpdate> {
        let mut out = Vec::new();
        if leave {
            self.leave(&mut out);
        } else if self.leaving.asked.take().is_some() {
            self.loading = false;
            out.push(TabUpdate::Loading(false));
        }
        out
    }

    /// The page was asked: the tab closes with its window.
    pub(crate) fn may_close(&mut self) {
        self.leaving.may_ask = false;
    }

    /// A new document came.
    pub(super) fn left(&mut self) {
        self.leaving.may_ask = false;
        self.leaving.asked = None;
    }
}
