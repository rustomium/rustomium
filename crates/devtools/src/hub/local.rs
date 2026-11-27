//! In-process clients: the browser's own developer tools (F12).
//!
//! The built-in tools are a page of the browser (`rustomium://devtools`)
//! that speaks the protocol to the hub without a socket: the embedder
//! connects a *local client* attached to one tab ([`Hub::connect_local`]),
//! hands it the page's messages ([`Hub::local_message`]) and delivers what
//! the hub queued for it ([`Hub::take_local`]). Local clients get the
//! implicit session of a page connection on their tab and nothing else:
//! they cannot attach to other targets, and only the methods of
//! [`builtin_method_allowed`] run (the console, the network log; no
//! navigation, no new tabs), so a frontend page that misbehaves can do no
//! more than the inspected page's own scripts.

use std::cell::RefCell;
use std::collections::HashMap;

use super::{Host, Hub};
use crate::rpc::{self, RpcError};
use crate::server::{Endpoint, Server, ServerEvent, TargetListing};

/// Client ids at and above this are in-process clients (server client ids
/// count up from 1).
pub const LOCAL_CLIENT_BASE: u64 = 1 << 62;

/// Most messages queued for a local client between two
/// [`Hub::take_local`] calls; events beyond are dropped (replies never
/// are), so a frontend that stops reading cannot grow the browser's
/// memory without bound.
pub const MAX_LOCAL_PENDING: usize = 20_000;

/// Whether the built-in developer tools may call `method`.
pub fn builtin_method_allowed(method: &str) -> bool {
    matches!(
        method,
        "Runtime.enable"
            | "Runtime.disable"
            | "Runtime.evaluate"
            | "Runtime.callFunctionOn"
            | "Runtime.getProperties"
            | "Runtime.releaseObject"
            | "Runtime.releaseObjectGroup"
            | "Runtime.discardConsoleEntries"
            | "Runtime.awaitPromise"
            | "Log.enable"
            | "Log.disable"
            | "Log.clear"
            | "Network.enable"
            | "Network.disable"
            | "Network.getResponseBody"
            | "Network.setCacheDisabled"
            | "Page.enable"
            | "Page.disable"
            | "Page.reload"
    )
}

/// What a local client has waiting.
#[derive(Debug, Default)]
struct Outbox {
    messages: Vec<String>,
    /// Events dropped because the outbox was full.
    dropped: usize,
    /// The hub ended the connection (the target went away).
    closed: bool,
}

/// Where the hub's messages go: the remote debugging server's clients
/// and the in-process ones.
#[derive(Debug, Default)]
pub(super) struct Transport {
    remote: Option<Server>,
    local: RefCell<HashMap<u64, Outbox>>,
}

impl Transport {
    pub(super) fn new(remote: Option<Server>) -> Transport {
        Transport {
            remote,
            local: RefCell::default(),
        }
    }

    pub(super) fn remote(&self) -> Option<&Server> {
        self.remote.as_ref()
    }

    /// Sends a text message to a client.
    pub(super) fn send(&self, client: u64, text: String) {
        if client >= LOCAL_CLIENT_BASE {
            let mut local = self.local.borrow_mut();
            let Some(out) = local.get_mut(&client) else {
                return;
            };
            if out.closed {
                return;
            }
            // Replies carry an `id`; events start with `"method"`.
            let event = text.starts_with("{\"method\"");
            if event && out.messages.len() >= MAX_LOCAL_PENDING {
                out.dropped += 1;
                return;
            }
            out.messages.push(text);
        } else if let Some(s) = &self.remote {
            s.send(client, text);
        }
    }

    /// Closes a client's connection.
    pub(super) fn close(&self, client: u64) {
        if client >= LOCAL_CLIENT_BASE {
            if let Some(out) = self.local.borrow_mut().get_mut(&client) {
                out.closed = true;
            }
        } else if let Some(s) = &self.remote {
            s.close(client);
        }
    }

    pub(super) fn take_events(&self) -> Vec<ServerEvent> {
        self.remote
            .as_ref()
            .map(Server::take_events)
            .unwrap_or_default()
    }

    pub(super) fn set_targets(&self, targets: Vec<TargetListing>) {
        if let Some(s) = &self.remote {
            s.set_targets(targets);
        }
    }

    fn open_local(&self, client: u64) {
        self.local.borrow_mut().insert(client, Outbox::default());
    }

    fn remove_local(&self, client: u64) {
        self.local.borrow_mut().remove(&client);
    }

    fn is_open(&self, client: u64) -> bool {
        self.local.borrow().get(&client).is_some_and(|o| !o.closed)
    }
}

/// What [`Hub::take_local`] returns for one client.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct LocalOutput {
    /// The messages (JSON texts), oldest first.
    pub messages: Vec<String>,
    /// Events dropped since the last call (the outbox was full).
    pub dropped: usize,
    /// The connection ended (the target closed): the client is gone.
    pub closed: bool,
}

impl Hub {
    /// A hub without a server, for in-process clients only.
    pub fn new_local(browser_id: String, product: String, user_agent: String) -> Hub {
        Hub::with_transport(Transport::new(None), browser_id, product, user_agent)
    }

    /// Connects an in-process client to tab `tab` (a page connection: its
    /// messages need no `sessionId`). `None`: no such tab.
    pub fn connect_local(&mut self, host: &mut dyn Host, tab: u64) -> Option<u64> {
        self.sync_targets(host);
        if !self.targets.iter().any(|t| t.info.tab == tab) {
            return None;
        }
        self.next_local += 1;
        let client = LOCAL_CLIENT_BASE + self.next_local;
        self.server.open_local(client);
        let target = self.target_id(tab);
        self.connected(client, Endpoint::Page(target));
        Some(client)
    }

    /// The tab a local client inspects.
    pub fn local_tab(&self, client: u64) -> Option<u64> {
        self.sessions
            .iter()
            .find(|s| s.client == client && client >= LOCAL_CLIENT_BASE)
            .map(|s| s.tab)
    }

    /// Handles a message of a local client. Methods the built-in tools may
    /// not call, and messages naming a session, are answered with an
    /// error. Returns `false` if the client is gone.
    pub fn local_message(&mut self, host: &mut dyn Host, client: u64, text: &str) -> bool {
        if client < LOCAL_CLIENT_BASE || !self.server.is_open(client) {
            return false;
        }
        let refusal = match rpc::parse_command(text) {
            Err(bad) => Some((bad.id, bad.error)),
            Ok(c) if c.session.is_some() => Some((
                Some(c.id),
                RpcError::server("The built-in tools have no other sessions"),
            )),
            Ok(c) if !builtin_method_allowed(&c.method) => {
                Some((Some(c.id), RpcError::method_not_found(&c.method)))
            }
            Ok(_) => None,
        };
        match refusal {
            Some((id, error)) => self.server.send(client, rpc::error_reply(id, &error, None)),
            None => self.message(host, client, text),
        }
        true
    }

    /// Takes what the hub queued for local client `client` (`None`: no
    /// such client). A closed client is forgotten after this.
    pub fn take_local(&mut self, client: u64) -> Option<LocalOutput> {
        let out = {
            let mut local = self.server.local.borrow_mut();
            let o = local.get_mut(&client)?;
            LocalOutput {
                messages: std::mem::take(&mut o.messages),
                dropped: std::mem::take(&mut o.dropped),
                closed: o.closed,
            }
        };
        if out.closed {
            self.server.remove_local(client);
            self.clients.remove(&client);
        }
        Some(out)
    }

    /// The local clients.
    pub fn local_clients(&self) -> Vec<u64> {
        let mut ids: Vec<u64> = self.server.local.borrow().keys().copied().collect();
        ids.sort_unstable();
        ids
    }

    /// Disconnects a local client (the tools closed): its session ends.
    pub fn disconnect_local(&mut self, host: &mut dyn Host, client: u64) {
        if client < LOCAL_CLIENT_BASE {
            return;
        }
        self.closed(host, client);
        self.server.remove_local(client);
    }
}
