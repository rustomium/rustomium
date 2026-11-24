//! Media elements (docs/design-media.md, milestone M1): the renderer moves
//! the page's player commands to its media process (asking the browser
//! for players first) and the players' events back to the page.
//!
//! Playback itself does not involve the renderer: the media process
//! decodes and the browser's audio service plays, so a hidden page's
//! audio keeps going while its timers are throttled; the events arrive as
//! ordinary messages, not timers.

use std::collections::HashSet;

use rustomium_media::client::ClientNotice;
use rustomium_media::protocol::MediaReply;

use super::Renderer;
use crate::protocol::FromRenderer;
use crate::view::MediaOp;

/// Environment variable: `no-user-gesture-required` lets media play with
/// sound without a user gesture (tests, WPT); anything else keeps the
/// default policy (D13).
pub const AUTOPLAY_POLICY_ENV: &str = "RUSTOMIUM_AUTOPLAY_POLICY";

/// Whether the autoplay policy is turned off for this renderer.
pub(crate) fn autoplay_unrestricted() -> bool {
    static FLAG: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *FLAG.get_or_init(|| {
        std::env::var(AUTOPLAY_POLICY_ENV).is_ok_and(|v| v == "no-user-gesture-required")
    })
}

/// The media elements of the current document (renderer-wide ids).
#[derive(Debug, Default)]
pub(super) struct MediaState {
    elements: HashSet<u64>,
}

impl Renderer {
    /// Routes the page's queued player commands.
    pub(super) fn send_media(&mut self) {
        let Some(doc) = self.doc.as_ref() else { return };
        let ops = std::mem::take(&mut doc.outbox.borrow_mut().media);
        for op in ops {
            let request = match op {
                MediaOp::Command(element, cmd, params) => {
                    self.media_state.elements.insert(element);
                    self.media.command(element, cmd, &params)
                }
                MediaOp::Destroy(element) => {
                    self.media_state.elements.remove(&element);
                    self.media.destroy(element)
                }
            };
            if let Some(r) = request {
                self.send(FromRenderer::Media(r));
            }
        }
    }

    /// The previous document's players end with it.
    pub(super) fn media_new_document(&mut self) {
        for element in std::mem::take(&mut self.media_state.elements) {
            if let Some(r) = self.media.destroy(element) {
                self.send(FromRenderer::Media(r));
            }
        }
    }

    /// A player's event.
    pub(super) fn media_event(&mut self, msg: rustomium_media::MediaToRenderer) {
        let Some(element) = self.media.element_of(&msg) else {
            return;
        };
        if !self.media_state.elements.contains(&element) {
            return;
        }
        if let Some(doc) = self.doc.as_mut() {
            doc.with_page(|p| p.deliver_media_event(element, msg.load, msg.event));
            doc.dirty = true;
            doc.after_script();
        }
        self.process_outbox();
    }

    /// The browser's media broker answered.
    pub(super) fn media_reply(&mut self, reply: &MediaReply) {
        let lost = match self.media.reply(reply) {
            None => return,
            Some(ClientNotice::Destroy(r)) => {
                self.send(FromRenderer::Media(r));
                return;
            }
            Some(ClientNotice::Refused(e)) => vec![e],
            Some(ClientNotice::Lost(list, _)) => list,
        };
        let lost: Vec<u64> = lost
            .into_iter()
            .filter(|e| self.media_state.elements.contains(e))
            .collect();
        if lost.is_empty() {
            return;
        }
        if let Some(doc) = self.doc.as_mut() {
            doc.with_page(|p| p.media_players_lost(&lost));
            doc.dirty = true;
            doc.after_script();
        }
        self.process_outbox();
    }
}
