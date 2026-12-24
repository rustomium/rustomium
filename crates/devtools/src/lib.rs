//! Chrome DevTools Protocol server (DEV-002, DEV-004; WebDriver comes later).
//!
//! `rustomium --remote-debugging-port=9222` serves the protocol on
//! 127.0.0.1 so Chrome's DevTools frontend, Puppeteer-style clients or
//! scripts can debug the browser's pages. This crate has the parts that do
//! not depend on the browser's internals:
//!
//! - [`server`]: HTTP discovery endpoints and WebSocket connections on
//!   their own threads, with Chrome's security checks ([`security`]);
//! - [`hub`]: clients, sessions and targets, the browser-level domains and
//!   the routing of renderer domains, driving the browser through the
//!   [`hub::Host`] trait;
//! - [`network`]: the Network domain's request log and body buffer;
//! - [`rpc`], [`ws`], [`http`], [`base64`]: the wire formats.
//!
//! Which process does what: the browser process runs the server and the
//! hub; `Runtime`, `DOM` and `CSS` commands go to the renderer of the
//! target's tab (sandboxed, site-locked) as opaque JSON over the renderer
//! IPC channel and are answered there; the network service reports the
//! requests of observed renderer connections to the browser.

#![forbid(unsafe_code)]

pub mod base64;
pub mod http;
pub mod hub;
pub mod network;
pub mod rpc;
pub mod security;
pub mod server;
pub mod ws;

pub use hub::{
    Clip, Host, Hub, LayoutMetrics, LocalOutput, NetObserve, Position, TabEvent, TabInfo,
};
pub use network::NetEvent;
pub use security::AllowedOrigins;
pub use server::{Server, ServerConfig};
