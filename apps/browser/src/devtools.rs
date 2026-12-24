//! `--remote-debugging-port` (DEV-002, DEV-004): the Chrome DevTools
//! Protocol server of the browser process.
//!
//! The server and the protocol hub come from `rustomium-devtools`; this
//! module connects them to the browser: [`Browser`] is what the windowed
//! browser (`window.rs`) and the windowless one (`--headless`,
//! [`headless`]) offer, [`DevTools::run`] drives the hub with it from the
//! event loop. Runtime/DOM/CSS commands go to the tab's renderer
//! ([`ToRenderer::DevTools`](rustomium_renderer::ToRenderer::DevTools));
//! the network service reports the requests of the renderers of tabs with
//! the Network domain enabled (`NetClient::observe`), mapped to their tabs
//! by connection.
//!
//! Security: the server listens on a loopback address only and checks the
//! `Host` and `Origin` of every request (see `rustomium_devtools::security`).

use std::collections::HashMap;
use std::net::IpAddr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use rustomium_devtools::{
    AllowedOrigins, Clip, Host, Hub, LayoutMetrics, NetEvent, NetObserve, Position, Server,
    ServerConfig, TabInfo,
};
use rustomium_gfx::{Affine, CpuRenderer, DisplayList};
use rustomium_net::{ConnectionId, NetClient, Observation, ObservedConnection, RequestId};
use rustomium_renderer::Waker;

use crate::tab::{NavAction, Tab};

pub(crate) mod frontend;
pub(crate) mod headless;

/// Set while the server runs: tabs record events for it only then.
static ACTIVE: AtomicBool = AtomicBool::new(false);

/// Whether the remote debugging server runs.
pub(crate) fn active() -> bool {
    ACTIVE.load(Ordering::Relaxed)
}

/// `--remote-debugging-*` options.
#[derive(Debug, Clone)]
pub(crate) struct Options {
    /// The port (0: any free port).
    pub(crate) port: u16,
    /// The address (loopback only).
    pub(crate) address: IpAddr,
    /// `--remote-allow-origins`.
    pub(crate) allow_origins: AllowedOrigins,
}

/// What the browser offers the protocol (windows or headless).
pub(crate) trait Browser {
    /// The tabs' ids, in order.
    fn tab_ids(&self) -> Vec<u64>;
    /// A tab.
    fn tab(&self, id: u64) -> Option<&Tab>;
    /// A tab, mutably.
    fn tab_mut(&mut self, id: u64) -> Option<&mut Tab>;
    /// Opens a tab at `url`.
    fn create_tab(&mut self, url: &str, background: bool) -> Option<u64>;
    /// Closes a tab.
    fn close_tab(&mut self, id: u64) -> bool;
    /// Shows a tab.
    fn activate_tab(&mut self, id: u64) -> bool;
    /// Overrides a tab's viewport (headless only).
    fn emulate_viewport(&mut self, _id: u64, _size: Option<(f32, f32, f32)>) -> bool {
        false
    }
    /// Closes the browser.
    fn close_browser(&mut self);
    /// The network service.
    fn net(&mut self) -> Option<NetClient>;
}

type NetQueue = Arc<Mutex<Vec<(ConnectionId, RequestId, Observation)>>>;

/// The running server and hub.
pub(crate) struct DevTools {
    hub: Hub,
    waker: Waker,
    net_events: NetQueue,
    /// Which tab each renderer connection belongs to (kept for requests
    /// still in flight after a renderer swap).
    connections: HashMap<u64, u64>,
    /// What the hub wants observed, per tab.
    observe: Vec<NetObserve>,
    /// What the network service was last told.
    observed: Vec<ObservedConnection>,
    /// The built-in developer tools pages (F12), see [`frontend`].
    frontends: frontend::Frontends,
}

impl std::fmt::Debug for DevTools {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DevTools")
            .field("hub", &self.hub)
            .finish_non_exhaustive()
    }
}

/// Starts the server (see [`DevTools::announce`]).
pub(crate) fn start(options: &Options, waker: Waker) -> Result<DevTools, String> {
    let browser_id = rustomium_devtools::hub::random_id();
    let product = format!(
        "{}/{}",
        rustomium_base::PRODUCT_NAME,
        env!("CARGO_PKG_VERSION")
    );
    let user_agent = rustomium_base::user_agent();
    let config = ServerConfig {
        address: options.address,
        port: options.port,
        allowed_origins: options.allow_origins.clone(),
        product: product.clone(),
        user_agent: user_agent.clone(),
        protocol: rustomium_devtools::hub::protocol_json(),
    };
    let wake = waker.clone();
    let server = Server::start(config, browser_id.clone(), move || wake())
        .map_err(|e| format!("cannot start the DevTools server: {e}"))?;
    Ok(DevTools::with_hub(
        Hub::new(server, browser_id, product, user_agent),
        waker,
    ))
}

/// Starts the hub without a server, for the built-in developer tools
/// only (no listening socket: their pages talk to it in-process).
pub(crate) fn start_local(waker: Waker) -> DevTools {
    let product = format!(
        "{}/{}",
        rustomium_base::PRODUCT_NAME,
        env!("CARGO_PKG_VERSION")
    );
    DevTools::with_hub(
        Hub::new_local(
            rustomium_devtools::hub::random_id(),
            product,
            rustomium_base::user_agent(),
        ),
        waker,
    )
}

impl DevTools {
    fn with_hub(hub: Hub, waker: Waker) -> DevTools {
        ACTIVE.store(true, Ordering::Relaxed);
        DevTools {
            hub,
            waker,
            net_events: NetQueue::default(),
            connections: HashMap::new(),
            observe: Vec::new(),
            observed: Vec::new(),
            frontends: frontend::Frontends::default(),
        }
    }

    /// Whether the remote debugging server runs (else only the built-in
    /// tools use the hub).
    pub(crate) fn has_server(&self) -> bool {
        self.hub.server().is_some()
    }

    /// Opens built-in tools page tab `page` on tab `inspected` (see
    /// [`frontend`]).
    pub(crate) fn attach_frontend(&mut self, page: u64, inspected: u64) {
        self.frontends.attach(page, inspected);
    }

    /// The tools page tab `page` closed.
    pub(crate) fn detach_frontend(&mut self, browser: &mut dyn Browser, page: u64) {
        let mut host = Adapter {
            browser,
            observe: &mut self.observe,
        };
        self.frontends.detach(&mut self.hub, &mut host, page);
        self.hub.run(&mut host);
    }

    /// A message of tools page tab `page`.
    pub(crate) fn frontend_message(&mut self, page: u64, data: String) {
        self.frontends.message(page, data);
    }

    /// Tools page tab `page` loaded a new document.
    pub(crate) fn frontend_reloaded(&mut self, page: u64) {
        self.frontends.reloaded(page);
    }

    /// The tools page inspecting tab `inspected`, if open.
    pub(crate) fn frontend_page(&self, inspected: u64) -> Option<u64> {
        self.frontends.page_of(inspected)
    }

    /// Whether built-in tools pages are open.
    pub(crate) fn has_frontends(&self) -> bool {
        !self.frontends.is_empty()
    }

    /// Tools pages whose inspected tab went away (close them).
    pub(crate) fn take_closed_frontends(&mut self) -> Vec<u64> {
        self.frontends.take_closed()
    }
}

impl Drop for DevTools {
    fn drop(&mut self) {
        ACTIVE.store(false, Ordering::Relaxed);
    }
}

/// The CDP `ResourceType` of a request destination.
fn resource_type(d: rustomium_net::Destination) -> &'static str {
    use rustomium_net::Destination as D;
    match d {
        D::Document => "Document",
        D::Style => "Stylesheet",
        D::Script => "Script",
        D::Image => "Image",
        D::Font => "Font",
        D::Audio | D::Video => "Media",
        D::Track => "TextTrack",
        D::Json | D::Text | D::Other => "Fetch",
    }
}

fn headers_list(h: &rustomium_net::Headers) -> Vec<(String, String)> {
    h.iter()
        .map(|(n, v)| (n.to_owned(), String::from_utf8_lossy(v).into_owned()))
        .collect()
}

/// Chrome's error text for a network error.
fn error_text(e: &rustomium_net::NetError) -> (String, bool) {
    use rustomium_net::NetError as E;
    let text = match e {
        E::Cancelled => return ("net::ERR_ABORTED".into(), true),
        E::Timeout => "net::ERR_TIMED_OUT",
        E::InvalidUrl(_) => "net::ERR_INVALID_URL",
        E::UnsupportedScheme(_) => "net::ERR_UNKNOWN_URL_SCHEME",
        E::TooManyRedirects => "net::ERR_TOO_MANY_REDIRECTS",
        E::Cors(_) => "net::ERR_FAILED",
        E::Tls(_) => "net::ERR_SSL_PROTOCOL_ERROR",
        E::Blocked(r) if r.contains("nosniff") => "net::ERR_BLOCKED_BY_RESPONSE",
        E::Blocked(_) => "net::ERR_BLOCKED_BY_ORB",
        _ => "net::ERR_FAILED",
    };
    (format!("{text} ({e})"), false)
}

/// The hub's view of the browser: tabs plus what this module adds.
struct Adapter<'a> {
    browser: &'a mut dyn Browser,
    observe: &'a mut Vec<NetObserve>,
}

impl Host for Adapter<'_> {
    fn tabs(&self) -> Vec<TabInfo> {
        self.browser
            .tab_ids()
            .into_iter()
            .filter_map(|id| {
                let t = self.browser.tab(id)?;
                Some(TabInfo {
                    tab: id,
                    url: t.url.clone(),
                    title: t.title.clone(),
                })
            })
            .collect()
    }

    fn create_tab(&mut self, url: &str, background: bool) -> Option<u64> {
        self.browser.create_tab(url, background)
    }

    fn close_tab(&mut self, tab: u64) -> bool {
        self.browser.close_tab(tab)
    }

    fn activate_tab(&mut self, tab: u64) -> bool {
        self.browser.activate_tab(tab)
    }

    fn navigate(&mut self, tab: u64, url: &str) -> Option<u64> {
        let t = self.browser.tab_mut(tab)?;
        let scroll = t.scroll().1;
        t.navigate(url, NavAction::Push, scroll);
        t.pending_navigation()
    }

    fn reload(&mut self, tab: u64, ignore_cache: bool) -> Option<u64> {
        let t = self.browser.tab_mut(tab)?;
        let scroll = t.scroll().1;
        if ignore_cache {
            t.hard_reload(scroll);
        } else {
            t.reload(scroll);
        }
        t.pending_navigation()
    }

    fn stop_loading(&mut self, tab: u64) -> bool {
        let Some(t) = self.browser.tab_mut(tab) else {
            return false;
        };
        t.stop();
        true
    }

    fn history_go(&mut self, tab: u64, delta: i32) -> bool {
        let Some(t) = self.browser.tab_mut(tab) else {
            return false;
        };
        let scroll = t.scroll().1;
        t.go(delta, scroll);
        true
    }

    fn history(&self, tab: u64) -> (Vec<(String, String)>, usize) {
        self.browser
            .tab(tab)
            .map(|t| {
                let entries = t
                    .history
                    .entries()
                    .iter()
                    .map(|e| (e.url.clone(), e.title.clone()))
                    .collect();
                (entries, t.history.index().unwrap_or(0))
            })
            .unwrap_or_default()
    }

    fn to_renderer(
        &mut self,
        tab: u64,
        session: u64,
        request: u64,
        method: &str,
        params: String,
    ) -> bool {
        self.browser
            .tab_mut(tab)
            .is_some_and(|t| t.devtools_send(session, request, method, params))
    }

    fn screenshot(
        &mut self,
        tab: u64,
        clip: Option<Clip>,
        full_page: bool,
    ) -> Result<Vec<u8>, String> {
        let t = self.browser.tab(tab).ok_or("no such tab")?;
        let frame = t
            .last_frame()
            .ok_or("the page has not rendered a frame yet")?
            .clone();
        let viewport = t.viewport();
        let (scroll_x, scroll_y) = t.scroll();
        let (x, y, w, h, scale) = match clip {
            Some(c) => (c.x, c.y, c.width, c.height, c.scale),
            None if full_page => (
                0.0,
                0.0,
                frame.document_width.max(viewport.width),
                frame.document_height.max(viewport.height),
                1.0,
            ),
            None => (scroll_x, scroll_y, viewport.width, viewport.height, 1.0),
        };
        let device = viewport.scale * scale;
        let (w, h) = (w.clamp(1.0, 16_384.0), h.clamp(1.0, 16_384.0));
        let pw = (w * device).round().clamp(1.0, 16_384.0) as u32;
        let ph = (h * device).round().clamp(1.0, 16_384.0) as u32;
        let mut list = DisplayList::new();
        list.push_transform(Affine::translate(-x, -y));
        list.push_list(frame.list.clone());
        list.pop();
        let image = CpuRenderer::new().render(&list, pw, ph, device, frame.background);
        image.to_png().map_err(|e| e.to_string())
    }

    fn layout_metrics(&self, tab: u64) -> Option<LayoutMetrics> {
        let t = self.browser.tab(tab)?;
        let v = t.viewport();
        let (sx, sy) = t.scroll();
        let (cw, ch) = t.last_frame().map_or((v.width, v.height), |f| {
            (f.document_width, f.document_height)
        });
        Some(LayoutMetrics {
            viewport_width: v.width,
            viewport_height: v.height,
            content_width: cw.max(v.width),
            content_height: ch.max(v.height),
            scroll_x: sx,
            scroll_y: sy,
            scale: v.scale,
        })
    }

    fn emulate_viewport(&mut self, tab: u64, size: Option<(f32, f32, f32)>) -> bool {
        self.browser.emulate_viewport(tab, size)
    }

    fn override_geolocation(&mut self, tab: u64, position: Option<Option<Position>>) {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::SystemTime::UNIX_EPOCH)
            .map_or(0.0, |d| d.as_secs_f64() * 1000.0);
        let reading = position.map(|p| {
            p.map(|p| rustomium_bindings::geolocation::GeoPosition {
                latitude: p.latitude,
                longitude: p.longitude,
                accuracy: p.accuracy,
                altitude: p.altitude,
                altitude_accuracy: p.altitude_accuracy,
                heading: p.heading,
                speed: p.speed,
                timestamp: now.floor(),
            })
            .ok_or(rustomium_bindings::geolocation::GeoError::Unavailable)
        });
        crate::geolocation::set_override(tab, reading);
    }

    fn observe_network(&mut self, tabs: Vec<NetObserve>) {
        *self.observe = tabs;
    }

    fn close_browser(&mut self) {
        self.browser.close_browser();
    }
}

impl DevTools {
    /// Handles client messages and what tabs and the network service
    /// reported. Call from the event loop whenever it wakes up.
    pub(crate) fn run(&mut self, browser: &mut dyn Browser) {
        // Tab events first (replies the hub waits for).
        let mut events = Vec::new();
        for id in browser.tab_ids() {
            if let Some(t) = browser.tab_mut(id) {
                for e in t.take_devtools_events() {
                    events.push((id, e));
                }
                if let Some(c) = t.renderer().and_then(|r| r.net_connection()) {
                    self.connections.insert(c.0, id);
                }
            }
        }
        let ids = browser.tab_ids();
        self.connections.retain(|_, tab| ids.contains(tab));
        {
            let mut host = Adapter {
                browser,
                observe: &mut self.observe,
            };
            for (tab, e) in events {
                self.hub.tab_event(&mut host, tab, e);
            }
            // The built-in tools' commands.
            self.frontends.receive(&mut self.hub, &mut host);
            self.hub.run(&mut host);
        }
        self.network(browser);
        // What the hub has for the built-in tools.
        self.frontends.deliver(&mut self.hub, browser);
    }

    /// Delivers observed requests and keeps the service's list of observed
    /// connections up to date.
    fn network(&mut self, browser: &mut dyn Browser) {
        let observations: Vec<_> = std::mem::take(
            &mut *self
                .net_events
                .lock()
                .unwrap_or_else(PoisonError::into_inner),
        );
        for (connection, request, event) in observations {
            let Some(&tab) = self.connections.get(&connection.0) else {
                continue;
            };
            let id = format!("{}.{}", connection.0, request.0);
            let event = match event {
                Observation::Request {
                    url,
                    method,
                    headers,
                    body,
                    destination,
                } => NetEvent::Request {
                    request: id,
                    url,
                    method,
                    headers: headers_list(&headers),
                    post_data: body.map(|b| String::from_utf8_lossy(&b).into_owned()),
                    resource_type: resource_type(destination).into(),
                },
                Observation::Response {
                    head,
                    remote,
                    from_cache,
                } => NetEvent::Response {
                    request: id,
                    url: head.url().to_owned(),
                    status: head.status,
                    status_text: head.status_text.clone(),
                    headers: headers_list(&head.headers),
                    http_version: head.http_version.clone(),
                    remote,
                    from_cache,
                    redirects: head.url_list[..head.url_list.len().saturating_sub(1)].to_vec(),
                },
                Observation::Body { len, data } => NetEvent::Data {
                    request: id,
                    len: len as usize,
                    data,
                },
                Observation::WebSocketFrame { sent, opcode, data } => NetEvent::WebSocketFrame {
                    request: id,
                    sent,
                    opcode,
                    data,
                },
                Observation::Done => NetEvent::Finished { request: id },
                Observation::Failed { error } => {
                    let (error, canceled) = error_text(&error);
                    NetEvent::Failed {
                        request: id,
                        error,
                        canceled,
                    }
                }
            };
            self.hub.net_event(tab, event);
        }
        // The connections of the observed tabs' current renderers.
        let mut wanted = Vec::new();
        for o in &self.observe {
            let Some(c) = browser
                .tab(o.tab)
                .and_then(Tab::renderer)
                .and_then(|r| r.net_connection())
            else {
                continue;
            };
            let mut headers = rustomium_net::Headers::new();
            for (n, v) in &o.extra_headers {
                if rustomium_net::headers::is_valid_header_name(n)
                    && rustomium_net::headers::is_valid_header_value(v.as_bytes())
                {
                    headers.set(n, v.as_bytes().to_vec());
                }
            }
            wanted.push(ObservedConnection {
                connection: c,
                bypass_cache: o.cache_disabled,
                extra_headers: headers,
            });
        }
        if wanted != self.observed
            && let Some(net) = browser.net()
        {
            self.observed = wanted.clone();
            let queue = self.net_events.clone();
            let waker = self.waker.clone();
            net.observe(
                wanted,
                Arc::new(move |connection, request, event| {
                    queue
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .push((connection, request, event));
                    waker();
                }),
            );
        }
    }

    /// Prints `DevTools listening on ws://…` on standard error, as Chrome
    /// does (clients and tests wait for this line).
    pub(crate) fn announce(&self) {
        if let Some(server) = self.hub.server() {
            eprintln!("\nDevTools listening on {}", server.browser_url());
        }
    }

    /// Whether a client asked to close the browser (`Browser.close`).
    pub(crate) fn closing(&self) -> bool {
        self.hub.closing()
    }
}
