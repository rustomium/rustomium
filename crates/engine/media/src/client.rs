//! The renderer's side (docs/design-media.md §5.1): keeps the link to the
//! renderer's media process that the browser brokered and the player keys
//! the browser created for this renderer.
//!
//! In milestone M0 no media element asks for a player yet (`compat.js`
//! still reports "no media" to pages); the client only follows the
//! browser's [`MediaReply`] messages, so the plumbing is exercised end to
//! end by tests.

use std::collections::HashSet;

use rustomium_ipc::Endpoint;

use crate::protocol::{MediaReply, MediaRequest, MediaToRenderer, PlayerKey, RendererToMedia};

/// A renderer's media state.
#[derive(Debug, Default)]
pub struct MediaClient {
    link: Option<Endpoint<RendererToMedia, MediaToRenderer>>,
    keys: HashSet<PlayerKey>,
    next_request: u64,
}

impl MediaClient {
    /// A client without a media process.
    pub fn new() -> MediaClient {
        MediaClient::default()
    }

    /// The request for a new player (send it to the browser as
    /// `FromRenderer::Media`); returns the request id the answer will carry.
    pub fn create_player(&mut self) -> (u64, MediaRequest) {
        self.next_request += 1;
        let request = self.next_request;
        (request, MediaRequest::CreatePlayer { request })
    }

    /// The request that ends a player (send it to the browser).
    pub fn destroy_player(&mut self, key: PlayerKey) -> MediaRequest {
        self.keys.remove(&key);
        MediaRequest::DestroyPlayer { key }
    }

    /// Follows a browser reply (`ToRenderer::Media`).
    pub fn reply(&mut self, reply: &MediaReply) {
        match reply {
            MediaReply::Connected { link } => {
                self.link = crate::host::claim_link(*link).ok();
            }
            MediaReply::PlayerCreated { key, .. } => {
                self.keys.insert(*key);
            }
            MediaReply::PlayerRefused { .. } => {}
            MediaReply::ProcessGone { .. } => {
                self.link = None;
                self.keys.clear();
            }
        }
    }

    /// Whether the browser created `key` for this renderer.
    pub fn has_player(&self, key: PlayerKey) -> bool {
        self.keys.contains(&key)
    }

    /// Whether the renderer has a link to its media process.
    pub fn is_connected(&self) -> bool {
        self.link.is_some()
    }

    /// Sends a command to the media process; `false` without a link.
    pub fn send(&self, msg: RendererToMedia) -> bool {
        self.link
            .as_ref()
            .is_some_and(|l| l.sender.send(msg).is_ok())
    }

    /// The next event from the media process, if one is queued.
    pub fn try_recv(&self) -> Option<MediaToRenderer> {
        self.link
            .as_ref()
            .and_then(|l| l.receiver.try_recv().ok().flatten())
    }

    /// Waits up to `timeout` for the next event.
    pub fn recv_timeout(&self, timeout: std::time::Duration) -> Option<MediaToRenderer> {
        self.link
            .as_ref()
            .and_then(|l| l.receiver.recv_timeout(timeout).ok().flatten())
    }

    /// Drops the link (the media process then exits).
    pub fn disconnect(&mut self) {
        self.link = None;
        self.keys.clear();
    }
}
