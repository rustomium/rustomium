//! The browser side of the protocol: clients, sessions and targets, the
//! browser-level domains (`Browser`, `Target`, `Page`, `Network`, `Log`)
//! and the routing of renderer domains (`Runtime`, `DOM`, `CSS`, …) to the
//! renderer of the session's tab.
//!
//! The hub owns the [`Server`] and runs on the embedder's event loop: the
//! embedder calls [`Hub::run`] when the server's `notify` callback woke it,
//! [`Hub::tab_event`] for what its tabs report and [`Hub::net_event`] for
//! what the network service observed, all with a [`Host`] that performs
//! the browser actions.
//!
//! A tab is a `page` target whose id is [`Hub::target_id`] of the tab; its
//! main frame has the same id (as in Chrome). Connections to
//! `/devtools/page/<id>` get an implicit session on that target (messages
//! without `sessionId`); connections to `/devtools/browser/<id>` attach to
//! targets with `Target.attachToTarget` (flat sessions only).

use std::collections::{BTreeSet, HashMap, HashSet};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use serde_json::{Value, json};

use crate::network::{EventContext, NetEvent, NetworkLog};
use crate::rpc::{self, Command, RpcError};
use crate::server::{ActionReply, Endpoint, HttpAction, Server, ServerEvent, TargetListing};

mod local;

use local::Transport;
pub use local::{LOCAL_CLIENT_BASE, LocalOutput, MAX_LOCAL_PENDING, builtin_method_allowed};

/// A tab as the host describes it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TabInfo {
    /// The embedder's tab id.
    pub tab: u64,
    /// The committed URL.
    pub url: String,
    /// The title (empty: none).
    pub title: String,
}

/// A rectangle of the page to capture (CSS px, document coordinates).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Clip {
    /// Left.
    pub x: f32,
    /// Top.
    pub y: f32,
    /// Width.
    pub width: f32,
    /// Height.
    pub height: f32,
    /// Scale applied to the image.
    pub scale: f32,
}

/// What the Network domain asks of the network service for one tab.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct NetObserve {
    /// The tab.
    pub tab: u64,
    /// `Network.setCacheDisabled`.
    pub cache_disabled: bool,
    /// `Network.setExtraHTTPHeaders`.
    pub extra_headers: Vec<(String, String)>,
}

/// Page geometry for `Page.getLayoutMetrics` (CSS px).
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct LayoutMetrics {
    /// Viewport width.
    pub viewport_width: f32,
    /// Viewport height.
    pub viewport_height: f32,
    /// Document width.
    pub content_width: f32,
    /// Document height.
    pub content_height: f32,
    /// Scroll offset.
    pub scroll_x: f32,
    /// Scroll offset.
    pub scroll_y: f32,
    /// Device pixel ratio.
    pub scale: f32,
}

/// The browser actions the hub needs.
pub trait Host {
    /// The open tabs, in order.
    fn tabs(&self) -> Vec<TabInfo>;
    /// Opens a tab at `url`; returns its id.
    fn create_tab(&mut self, url: &str, background: bool) -> Option<u64>;
    /// Closes a tab.
    fn close_tab(&mut self, tab: u64) -> bool;
    /// Shows a tab (and focuses its window).
    fn activate_tab(&mut self, tab: u64) -> bool;
    /// Navigates a tab; returns the navigation (loader) id.
    fn navigate(&mut self, tab: u64, url: &str) -> Option<u64>;
    /// Reloads a tab; returns the navigation id.
    fn reload(&mut self, tab: u64, ignore_cache: bool) -> Option<u64>;
    /// Stops loading in a tab (the toolbar's Stop); `false`: no such tab.
    fn stop_loading(&mut self, _tab: u64) -> bool {
        false
    }
    /// Goes back (`-1`) or forward in the tab's history.
    fn history_go(&mut self, tab: u64, delta: i32) -> bool;
    /// The tab's history: the entries' URLs and titles and the current index.
    fn history(&self, tab: u64) -> (Vec<(String, String)>, usize);
    /// Sends a DevTools command to the tab's renderer (`false`: it has none).
    fn to_renderer(
        &mut self,
        tab: u64,
        session: u64,
        request: u64,
        method: &str,
        params: String,
    ) -> bool;
    /// A PNG of the tab's page (the latest frame), or why not.
    fn screenshot(
        &mut self,
        tab: u64,
        clip: Option<Clip>,
        full_page: bool,
    ) -> Result<Vec<u8>, String>;
    /// The page geometry.
    fn layout_metrics(&self, tab: u64) -> Option<LayoutMetrics>;
    /// Overrides the tab's viewport (`Emulation.setDeviceMetricsOverride`;
    /// `None` clears it). Returns `false` if not supported (windows).
    fn emulate_viewport(&mut self, tab: u64, size: Option<(f32, f32, f32)>) -> bool;
    /// Overrides the position the tab's pages get
    /// (`Emulation.setGeolocationOverride`; `Some(None)`: there is none,
    /// `None` clears it).
    fn override_geolocation(&mut self, _tab: u64, _position: Option<Option<Position>>) {}
    /// The tabs whose requests the network service should report.
    fn observe_network(&mut self, tabs: Vec<NetObserve>);
    /// Closes the browser.
    fn close_browser(&mut self);
}

/// A position of `Emulation.setGeolocationOverride`.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Position {
    /// Degrees.
    pub latitude: f64,
    /// Degrees.
    pub longitude: f64,
    /// Meters.
    pub accuracy: f64,
    /// Meters.
    pub altitude: Option<f64>,
    /// Meters.
    pub altitude_accuracy: Option<f64>,
    /// Degrees from north.
    pub heading: Option<f64>,
    /// Meters per second.
    pub speed: Option<f64>,
}

/// What a tab reports.
#[derive(Debug, Clone, PartialEq)]
pub enum TabEvent {
    /// A new renderer serves the tab (the first one, or after a crash or a
    /// cross-site navigation): renderer state (enabled domains) is gone.
    RendererStarted,
    /// The renderer died.
    RendererGone {
        /// It crashed (not shut down by the browser).
        crashed: bool,
    },
    /// A navigation committed.
    Committed {
        /// The navigation id.
        loader: u64,
        /// The URL.
        url: String,
        /// An error page is shown.
        error: bool,
    },
    /// The URL changed within the document (fragment, `pushState`).
    SameDocument {
        /// The new URL.
        url: String,
    },
    /// Loading started.
    Loading {
        /// The navigation id.
        loader: u64,
    },
    /// `DOMContentLoaded`.
    DomContentLoaded {
        /// The navigation id.
        loader: u64,
    },
    /// `load`.
    Load {
        /// The navigation id.
        loader: u64,
    },
    /// After `load`: the page's scripts and requests came to rest.
    Settled {
        /// The navigation id.
        loader: u64,
    },
    /// The title changed.
    Title(String),
    /// The page rendered a new frame (screencasts).
    Frame,
    /// A reply of the renderer to a [`Host::to_renderer`] command.
    Reply {
        /// The request id.
        request: u64,
        /// The JSON result or an error (code, message).
        result: Result<String, (i64, String)>,
    },
    /// An event of the renderer: for one session (`Some`) or for every
    /// session of the tab with the event's domain enabled.
    Event {
        /// The session.
        session: Option<u64>,
        /// The method.
        method: String,
        /// The JSON params.
        params: String,
    },
}

/// Domains a session enabled.
#[derive(Debug, Default, Clone)]
struct Domains {
    runtime: bool,
    page: bool,
    lifecycle: bool,
    network: bool,
    log: bool,
    dom: bool,
    css: bool,
    cache_disabled: bool,
    /// The session overrides the position.
    geolocation: bool,
    extra_headers: Vec<(String, String)>,
    /// `Page.addScriptToEvaluateOnNewDocument` scripts (id, source).
    scripts: Vec<(u64, String)>,
    /// `Page.startScreencast`: the largest frame size, and whether a
    /// frame waits for its acknowledgement.
    screencast: Option<Screencast>,
}

#[derive(Debug)]
struct Session {
    /// Internal number (renderer messages name sessions by it).
    number: u64,
    /// The wire `sessionId` (`None`: the implicit session of a page connection).
    wire: Option<String>,
    client: u64,
    tab: u64,
    domains: Domains,
}

#[derive(Debug)]
struct Client {
    endpoint: Endpoint,
    /// Gets `Target.targetCreated` etc.
    discover: bool,
    /// Browser-level `Target.setAutoAttach`.
    auto_attach: bool,
}

#[derive(Debug, Clone)]
struct Target {
    info: TabInfo,
    /// The current navigation id.
    loader: u64,
    loading: bool,
}

/// A session's screencast (`Page.startScreencast`).
#[derive(Debug, Default, Clone, Copy)]
struct Screencast {
    max_width: f32,
    max_height: f32,
    /// A frame was sent and not acknowledged yet.
    waiting: bool,
    /// A new frame arrived while waiting.
    stale: bool,
    next_frame: u64,
}

/// A command waiting for a renderer.
#[derive(Debug)]
struct Pending {
    client: u64,
    session: u64,
    id: i64,
    tab: u64,
    method: String,
}

/// Domains handled by the renderer.
const RENDERER_DOMAINS: &[&str] = &["Runtime", "DOM", "CSS", "Overlay", "DOMSnapshot"];

/// Methods answered with an empty result so frontends and clients that
/// call them at startup keep working (they do nothing here).
const STUBS: &[&str] = &[
    "Accessibility.disable",
    "Accessibility.enable",
    "Animation.disable",
    "Animation.enable",
    "Animation.setPlaybackRate",
    "Audits.disable",
    "Audits.enable",
    "Autofill.disable",
    "Autofill.enable",
    "Autofill.setAddresses",
    "BackgroundService.startObserving",
    "BackgroundService.stopObserving",
    "CacheStorage.disable",
    "CacheStorage.enable",
    "DOMDebugger.removeDOMBreakpoint",
    "DOMDebugger.removeEventListenerBreakpoint",
    "DOMDebugger.removeXHRBreakpoint",
    "DOMDebugger.setBreakOnCSPViolation",
    "DOMStorage.disable",
    "DOMStorage.enable",
    "Debugger.disable",
    "Debugger.setAsyncCallStackDepth",
    "Debugger.setBlackboxExecutionContexts",
    "Debugger.setBlackboxPatterns",
    "Debugger.setBreakpointsActive",
    "Debugger.setPauseOnExceptions",
    "Debugger.setSkipAllPauses",
    "Emulation.clearDeviceMetricsOverride",
    "Emulation.setAutoDarkModeOverride",
    "Emulation.setCPUThrottlingRate",
    "Emulation.setDefaultBackgroundColorOverride",
    "Emulation.setEmitTouchEventsForMouse",
    "Emulation.setEmulatedMedia",
    "Emulation.setEmulatedVisionDeficiency",
    "Emulation.setFocusEmulationEnabled",
    "Emulation.setIdleOverride",
    "Emulation.clearIdleOverride",
    "Emulation.setLocaleOverride",
    "Emulation.setScrollbarsHidden",
    "Emulation.setTimezoneOverride",
    "Emulation.setTouchEmulationEnabled",
    "Emulation.setUserAgentOverride",
    "EventBreakpoints.removeInstrumentationBreakpoint",
    "FedCm.disable",
    "FedCm.enable",
    "HeapProfiler.collectGarbage",
    "HeapProfiler.disable",
    "HeapProfiler.enable",
    "IndexedDB.disable",
    "IndexedDB.enable",
    "Input.setIgnoreInputEvents",
    "Inspector.disable",
    "Inspector.enable",
    "Log.startViolationsReport",
    "Log.stopViolationsReport",
    "Media.disable",
    "Media.enable",
    "Network.clearAcceptedEncodingsOverride",
    "Network.emulateNetworkConditions",
    "Network.setAttachDebugStack",
    "Network.setBlockedURLs",
    "Network.setBypassServiceWorker",
    "Network.setUserAgentOverride",
    "Page.addCompilationCache",
    "Page.clearCompilationCache",
    "Page.produceCompilationCache",
    "Page.setAdBlockingEnabled",
    "Page.setBypassCSP",
    "Page.setFontFamilies",
    "Page.setFontSizes",
    "Page.setInterceptFileChooserDialog",
    "Page.setPrerenderingAllowed",
    "Page.setSPCTransactionMode",
    "Page.setWebLifecycleState",
    "Performance.disable",
    "Performance.enable",
    "PerformanceTimeline.enable",
    "Preload.disable",
    "Preload.enable",
    "Profiler.disable",
    "Profiler.enable",
    "Profiler.setSamplingInterval",
    "Runtime.addBinding",
    "Runtime.removeBinding",
    "Runtime.runIfWaitingForDebugger",
    "Runtime.setAsyncCallStackDepth",
    "Runtime.setCustomObjectFormatterEnabled",
    "Runtime.setMaxCallStackSizeToCapture",
    "Security.disable",
    "Security.enable",
    "ServiceWorker.disable",
    "ServiceWorker.enable",
    "Storage.untrackCacheStorageForOrigin",
    "Storage.untrackIndexedDBForOrigin",
    "Storage.trackCacheStorageForOrigin",
    "Storage.trackIndexedDBForOrigin",
    "Storage.setInterestGroupTracking",
    "Storage.setSharedStorageTracking",
    "Storage.setStorageBucketTracking",
    "Storage.setAttributionReportingTracking",
    "Storage.setAttributionReportingLocalTestingMode",
    "Target.setRemoteLocations",
    "WebAuthn.disable",
];

/// What `/json/protocol` lists (the methods with an implementation).
const IMPLEMENTED: &[(&str, &[&str])] = &[
    ("Browser", &["getVersion", "close", "getWindowForTarget"]),
    (
        "Target",
        &[
            "getTargets",
            "getTargetInfo",
            "setDiscoverTargets",
            "setAutoAttach",
            "attachToTarget",
            "detachFromTarget",
            "createTarget",
            "closeTarget",
            "activateTarget",
            "getBrowserContexts",
        ],
    ),
    (
        "Runtime",
        &[
            "enable",
            "disable",
            "evaluate",
            "callFunctionOn",
            "getProperties",
            "releaseObject",
            "releaseObjectGroup",
            "discardConsoleEntries",
            "getIsolateId",
            "getHeapUsage",
        ],
    ),
    ("Log", &["enable", "disable", "clear"]),
    (
        "Network",
        &[
            "enable",
            "disable",
            "getResponseBody",
            "setCacheDisabled",
            "setExtraHTTPHeaders",
        ],
    ),
    (
        "Page",
        &[
            "enable",
            "disable",
            "navigate",
            "reload",
            "getFrameTree",
            "getResourceTree",
            "getNavigationHistory",
            "navigateToHistoryEntry",
            "setLifecycleEventsEnabled",
            "captureScreenshot",
            "startScreencast",
            "stopScreencast",
            "screencastFrameAck",
            "getLayoutMetrics",
            "addScriptToEvaluateOnNewDocument",
            "removeScriptToEvaluateOnNewDocument",
            "createIsolatedWorld",
            "bringToFront",
            "close",
        ],
    ),
    (
        "DOM",
        &[
            "enable",
            "disable",
            "getDocument",
            "requestChildNodes",
            "describeNode",
            "getOuterHTML",
            "querySelector",
            "querySelectorAll",
            "resolveNode",
            "requestNode",
            "getBoxModel",
        ],
    ),
    (
        "CSS",
        &[
            "enable",
            "disable",
            "getComputedStyleForNode",
            "getMatchedStylesForNode",
        ],
    ),
    ("Overlay", &["highlightNode", "hideHighlight"]),
    (
        "Emulation",
        &["setDeviceMetricsOverride", "clearDeviceMetricsOverride"],
    ),
];

/// The JSON of `/json/protocol`: the domains and commands implemented
/// (names only; parameters are as in Chrome's protocol).
pub fn protocol_json() -> String {
    let domains: Vec<Value> = IMPLEMENTED
        .iter()
        .map(|(domain, methods)| {
            json!({
                "domain": domain,
                "commands": methods.iter().map(|m| json!({"name": m})).collect::<Vec<_>>(),
            })
        })
        .collect();
    json!({ "version": { "major": "1", "minor": "3" }, "domains": domains }).to_string()
}

/// Whether `RUSTOMIUM_DEVTOOLS_LOG` asks for a log of stubbed and unknown
/// methods (debug output on standard error).
fn debug_log() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("RUSTOMIUM_DEVTOOLS_LOG").is_some_and(|v| !v.is_empty()))
}

/// The protocol hub (see the module documentation).
pub struct Hub {
    /// The remote debugging server (if any) and the in-process clients.
    server: Transport,
    /// The next in-process client number (see [`Hub::connect_local`]).
    next_local: u64,
    product: String,
    user_agent: String,
    browser_id: String,
    /// Prefix of target ids (random per run, like Chrome's ids).
    prefix: String,
    clients: HashMap<u64, Client>,
    sessions: Vec<Session>,
    next_session: u64,
    targets: Vec<Target>,
    pending: HashMap<u64, Pending>,
    next_request: u64,
    network: HashMap<u64, NetworkLog>,
    observed: Vec<NetObserve>,
    epoch: Instant,
    next_script: u64,
    closing: bool,
}

impl std::fmt::Debug for Hub {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Hub")
            .field("server", &self.server)
            .field("sessions", &self.sessions.len())
            .finish_non_exhaustive()
    }
}

/// Where a command came from.
#[derive(Debug, Clone, Copy)]
struct Origin<'a> {
    client: u64,
    /// The session's index in `sessions` (`None`: browser level).
    session: Option<usize>,
    wire: Option<&'a str>,
}

/// A random-ish id (time and process based; ids need not be secret).
pub fn random_id() -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let mut x = (nanos as u64) ^ (u64::from(std::process::id()) << 32) ^ 0x9e37_79b9_7f4a_7c15;
    let mut out = String::new();
    for _ in 0..2 {
        x ^= x >> 33;
        x = x.wrapping_mul(0xff51_afd7_ed55_8ccd);
        x ^= x >> 33;
        out.push_str(&format!("{x:016X}"));
    }
    out
}

impl Hub {
    /// A hub serving through `server` (whose browser target id is `browser_id`).
    pub fn new(server: Server, browser_id: String, product: String, user_agent: String) -> Hub {
        Hub::with_transport(
            Transport::new(Some(server)),
            browser_id,
            product,
            user_agent,
        )
    }

    fn with_transport(
        server: Transport,
        browser_id: String,
        product: String,
        user_agent: String,
    ) -> Hub {
        let prefix = random_id()[..16].to_owned();
        Hub {
            server,
            next_local: 0,
            product,
            user_agent,
            browser_id,
            prefix,
            clients: HashMap::new(),
            sessions: Vec::new(),
            next_session: 1,
            targets: Vec::new(),
            pending: HashMap::new(),
            next_request: 1,
            network: HashMap::new(),
            observed: Vec::new(),
            epoch: Instant::now(),
            next_script: 1,
            closing: false,
        }
    }

    /// The remote debugging server (`None`: in-process clients only).
    pub fn server(&self) -> Option<&Server> {
        self.server.remote()
    }

    /// The target id of a tab.
    pub fn target_id(&self, tab: u64) -> String {
        format!("{}{tab:016X}", self.prefix)
    }

    fn tab_of(&self, target: &str) -> Option<u64> {
        let hex = target.strip_prefix(&self.prefix)?;
        let tab = u64::from_str_radix(hex, 16).ok()?;
        self.targets
            .iter()
            .any(|t| t.info.tab == tab)
            .then_some(tab)
    }

    /// Monotonic seconds for event timestamps.
    fn now(&self) -> f64 {
        // Not 0-based: some clients treat 0 as "no timestamp".
        1.0 + self.epoch.elapsed().as_secs_f64()
    }

    fn wall(&self) -> f64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0.0, |d| d.as_secs_f64())
    }

    /// Whether any client is connected.
    pub fn has_clients(&self) -> bool {
        !self.clients.is_empty()
    }

    /// Handles the server's events and refreshes the target list.
    pub fn run(&mut self, host: &mut dyn Host) {
        self.sync_targets(host);
        for event in self.server.take_events() {
            match event {
                ServerEvent::Connected { client, endpoint } => self.connected(client, endpoint),
                ServerEvent::Message { client, text } => self.message(host, client, &text),
                ServerEvent::Closed { client } => self.closed(host, client),
                ServerEvent::Http { action, reply } => {
                    let answer = self.http_action(host, action);
                    let _ = reply.send(answer);
                }
            }
        }
        self.sync_targets(host);
        self.update_observation(host);
    }

    fn connected(&mut self, client: u64, endpoint: Endpoint) {
        if let Endpoint::Page(id) = &endpoint {
            let Some(tab) = self.tab_of(id) else {
                self.server.close(client);
                return;
            };
            let number = self.next_session;
            self.next_session += 1;
            self.sessions.push(Session {
                number,
                wire: None,
                client,
                tab,
                domains: Domains::default(),
            });
        }
        self.clients.insert(
            client,
            Client {
                endpoint,
                discover: false,
                auto_attach: false,
            },
        );
    }

    fn closed(&mut self, host: &mut dyn Host, client: u64) {
        self.clients.remove(&client);
        let gone: Vec<u64> = self
            .sessions
            .iter()
            .filter(|s| s.client == client)
            .map(|s| s.number)
            .collect();
        for number in gone {
            self.drop_session(host, number);
        }
        self.pending.retain(|_, p| p.client != client);
    }

    /// Ends a session: the renderer forgets its state.
    fn drop_session(&mut self, host: &mut dyn Host, number: u64) {
        let Some(i) = self.sessions.iter().position(|s| s.number == number) else {
            return;
        };
        let s = self.sessions.remove(i);
        if s.domains.geolocation {
            host.override_geolocation(s.tab, None);
        }
        if s.domains.runtime || s.domains.dom || s.domains.css {
            let request = self.request_id();
            host.to_renderer(s.tab, s.number, request, "DevTools.detach", "{}".into());
        }
    }

    fn request_id(&mut self) -> u64 {
        let r = self.next_request;
        self.next_request += 1;
        r
    }

    fn http_action(&mut self, host: &mut dyn Host, action: HttpAction) -> ActionReply {
        match action {
            HttpAction::New(url) => {
                let tab = host.create_tab(&url, false).ok_or("cannot open a tab")?;
                self.sync_targets(host);
                Ok(self.listing(tab))
            }
            HttpAction::Activate(id) => {
                let tab = self.tab_of(&id).ok_or("no such target")?;
                host.activate_tab(tab)
                    .then_some(None)
                    .ok_or_else(|| "no such target".into())
            }
            HttpAction::Close(id) => {
                let tab = self.tab_of(&id).ok_or("no such target")?;
                host.close_tab(tab)
                    .then_some(None)
                    .ok_or_else(|| "no such target".into())
            }
        }
    }

    fn listing(&self, tab: u64) -> Option<TargetListing> {
        self.targets
            .iter()
            .find(|t| t.info.tab == tab)
            .map(|t| TargetListing {
                id: self.target_id(tab),
                kind: "page".into(),
                title: display_title(&t.info),
                url: t.info.url.clone(),
            })
    }

    fn target_info(&self, t: &Target) -> Value {
        let attached = self.sessions.iter().any(|s| s.tab == t.info.tab);
        json!({
            "targetId": self.target_id(t.info.tab),
            "type": "page",
            "title": display_title(&t.info),
            "url": t.info.url,
            "attached": attached,
            "canAccessOpener": false,
            "browserContextId": self.browser_context(),
        })
    }

    fn browser_context(&self) -> String {
        format!("{}0000000000000000", self.prefix)
    }

    /// Brings the target list up to date with the host's tabs and tells
    /// interested clients.
    fn sync_targets(&mut self, host: &mut dyn Host) {
        let tabs = host.tabs();
        let mut created = Vec::new();
        let mut changed = Vec::new();
        for info in &tabs {
            match self.targets.iter_mut().find(|t| t.info.tab == info.tab) {
                Some(t) => {
                    if t.info != *info {
                        t.info = info.clone();
                        changed.push(info.tab);
                    }
                }
                None => {
                    self.targets.push(Target {
                        info: info.clone(),
                        loader: 0,
                        loading: false,
                    });
                    created.push(info.tab);
                }
            }
        }
        let gone: Vec<u64> = self
            .targets
            .iter()
            .filter(|t| !tabs.iter().any(|i| i.tab == t.info.tab))
            .map(|t| t.info.tab)
            .collect();
        // Keep the host's order.
        self.targets
            .sort_by_key(|t| tabs.iter().position(|i| i.tab == t.info.tab));
        for tab in created {
            let info = self.info_of(tab);
            self.to_discovering("Target.targetCreated", &json!({ "targetInfo": info }));
            let auto: Vec<u64> = self
                .clients
                .iter()
                .filter(|(_, c)| c.auto_attach)
                .map(|(id, _)| *id)
                .collect();
            for client in auto {
                self.attach(client, tab, None);
            }
        }
        for tab in changed {
            let info = self.info_of(tab);
            self.to_discovering("Target.targetInfoChanged", &json!({ "targetInfo": info }));
        }
        for tab in gone {
            self.target_gone(host, tab);
        }
        let listings: Vec<TargetListing> = self
            .targets
            .iter()
            .filter_map(|t| self.listing(t.info.tab))
            .collect();
        self.server.set_targets(listings);
    }

    fn info_of(&self, tab: u64) -> Value {
        self.targets
            .iter()
            .find(|t| t.info.tab == tab)
            .map_or(Value::Null, |t| self.target_info(t))
    }

    fn target_gone(&mut self, host: &mut dyn Host, tab: u64) {
        let target_id = self.target_id(tab);
        // Sessions end; page connections are told and closed.
        let sessions: Vec<(u64, Option<String>, u64)> = self
            .sessions
            .iter()
            .filter(|s| s.tab == tab)
            .map(|s| (s.number, s.wire.clone(), s.client))
            .collect();
        for (number, wire, client) in sessions {
            match wire {
                Some(wire) => self.server.send(
                    client,
                    rpc::event(
                        "Target.detachedFromTarget",
                        json!({ "sessionId": wire, "targetId": target_id }),
                        None,
                    ),
                ),
                None => {
                    self.server.send(
                        client,
                        rpc::event(
                            "Inspector.detached",
                            json!({ "reason": "target_closed" }),
                            None,
                        ),
                    );
                    self.server.close(client);
                }
            }
            self.sessions.retain(|s| s.number != number);
        }
        self.targets.retain(|t| t.info.tab != tab);
        self.network.remove(&tab);
        let failed: Vec<u64> = self
            .pending
            .iter()
            .filter(|(_, p)| p.tab == tab)
            .map(|(r, _)| *r)
            .collect();
        for request in failed {
            self.fail_pending(request, "Target closed");
        }
        self.to_discovering("Target.targetDestroyed", &json!({ "targetId": target_id }));
        let _ = host;
    }

    fn fail_pending(&mut self, request: u64, message: &str) {
        if let Some(p) = self.pending.remove(&request) {
            let wire = self.wire_of(p.session);
            self.server.send(
                p.client,
                rpc::error_reply(Some(p.id), &RpcError::server(message), wire.as_deref()),
            );
        }
    }

    fn wire_of(&self, number: u64) -> Option<String> {
        self.sessions
            .iter()
            .find(|s| s.number == number)
            .and_then(|s| s.wire.clone())
    }

    fn to_discovering(&self, method: &str, params: &Value) {
        for (id, c) in &self.clients {
            if c.discover {
                self.server
                    .send(*id, rpc::event(method, params.clone(), None));
            }
        }
    }

    /// Creates a flat session of `client` on `tab` and announces it.
    fn attach(&mut self, client: u64, tab: u64, parent: Option<&str>) -> String {
        let number = self.next_session;
        self.next_session += 1;
        let wire = random_id();
        self.sessions.push(Session {
            number,
            wire: Some(wire.clone()),
            client,
            tab,
            domains: Domains::default(),
        });
        let info = self.info_of(tab);
        self.server.send(
            client,
            rpc::event(
                "Target.attachedToTarget",
                json!({ "sessionId": wire, "targetInfo": info, "waitingForDebugger": false }),
                parent,
            ),
        );
        wire
    }

    fn message(&mut self, host: &mut dyn Host, client: u64, text: &str) {
        let command = match rpc::parse_command(text) {
            Ok(c) => c,
            Err(bad) => {
                self.server
                    .send(client, rpc::error_reply(bad.id, &bad.error, None));
                return;
            }
        };
        let session = match &command.session {
            Some(wire) => match self
                .sessions
                .iter()
                .position(|s| s.client == client && s.wire.as_deref() == Some(wire.as_str()))
            {
                Some(i) => Some(i),
                None => {
                    self.server.send(
                        client,
                        rpc::error_reply(
                            Some(command.id),
                            &RpcError {
                                code: rpc::SESSION_NOT_FOUND,
                                message: format!("Session with given id not found: {wire}"),
                            },
                            Some(wire),
                        ),
                    );
                    return;
                }
            },
            None => self
                .sessions
                .iter()
                .position(|s| s.client == client && s.wire.is_none()),
        };
        let wire = command.session.clone();
        let origin = Origin {
            client,
            session,
            wire: wire.as_deref(),
        };
        match self.dispatch(host, origin, &command) {
            Some(Ok(result)) => self
                .server
                .send(client, rpc::reply(command.id, result, origin.wire)),
            Some(Err(e)) => self
                .server
                .send(client, rpc::error_reply(Some(command.id), &e, origin.wire)),
            // Answered later (renderer).
            None => {}
        }
    }

    fn session_tab(&self, origin: Origin<'_>) -> Result<u64, RpcError> {
        origin
            .session
            .and_then(|i| self.sessions.get(i))
            .map(|s| s.tab)
            .ok_or_else(|| RpcError::server("Not attached to an active page"))
    }

    fn domains(&mut self, origin: Origin<'_>) -> Option<&mut Domains> {
        origin
            .session
            .and_then(|i| self.sessions.get_mut(i))
            .map(|s| &mut s.domains)
    }

    /// Runs a command: `Some(result)` to reply now, `None` if a renderer
    /// will reply.
    fn dispatch(
        &mut self,
        host: &mut dyn Host,
        origin: Origin<'_>,
        c: &Command,
    ) -> Option<Result<Value, RpcError>> {
        let domain = c.domain();
        if RENDERER_DOMAINS.contains(&domain) && !STUBS.contains(&c.method.as_str()) {
            return self.forward(host, origin, c);
        }
        Some(match c.method.as_str() {
            "Browser.getVersion" => Ok(json!({
                "protocolVersion": "1.3",
                "product": self.product,
                "revision": "",
                "userAgent": self.user_agent,
                "jsVersion": "",
            })),
            "Browser.close" => {
                self.closing = true;
                host.close_browser();
                Ok(json!({}))
            }
            "Browser.getWindowForTarget" => Ok(json!({
                "windowId": 1,
                "bounds": { "left": 0, "top": 0, "width": 1280, "height": 800, "windowState": "normal" },
            })),
            "Target.getTargets" => {
                let infos: Vec<Value> = self.targets.iter().map(|t| self.target_info(t)).collect();
                Ok(json!({ "targetInfos": infos }))
            }
            "Target.getTargetInfo" => match c.str_param("targetId") {
                Some(id) => match self.tab_of(id) {
                    Some(tab) => Ok(json!({ "targetInfo": self.info_of(tab) })),
                    None => Err(RpcError::server("No target with given id found")),
                },
                None => match self.session_tab(origin) {
                    Ok(tab) => Ok(json!({ "targetInfo": self.info_of(tab) })),
                    Err(_) => Ok(json!({ "targetInfo": {
                        "targetId": self.browser_id,
                        "type": "browser",
                        "title": "",
                        "url": "",
                        "attached": true,
                        "canAccessOpener": false,
                    }})),
                },
            },
            "Target.setDiscoverTargets" => {
                let discover = c.bool_param("discover");
                if let Some(cl) = self.clients.get_mut(&origin.client) {
                    let was = cl.discover;
                    cl.discover = discover;
                    if discover && !was {
                        for t in &self.targets {
                            self.server.send(
                                origin.client,
                                rpc::event(
                                    "Target.targetCreated",
                                    json!({ "targetInfo": self.target_info(t) }),
                                    None,
                                ),
                            );
                        }
                    }
                }
                Ok(json!({}))
            }
            "Target.setAutoAttach" => {
                // Pages have no child targets (frames and workers run in
                // the page's renderer); at the browser level, attach to
                // every page.
                if origin.session.is_none()
                    && matches!(
                        self.clients.get(&origin.client).map(|c| &c.endpoint),
                        Some(Endpoint::Browser)
                    )
                {
                    let auto = c.bool_param("autoAttach");
                    let was = self
                        .clients
                        .get(&origin.client)
                        .is_some_and(|cl| cl.auto_attach);
                    if let Some(cl) = self.clients.get_mut(&origin.client) {
                        cl.auto_attach = auto;
                    }
                    if auto && !was {
                        let tabs: Vec<u64> = self.targets.iter().map(|t| t.info.tab).collect();
                        for tab in tabs {
                            let already = self
                                .sessions
                                .iter()
                                .any(|s| s.client == origin.client && s.tab == tab);
                            if !already {
                                self.attach(origin.client, tab, None);
                            }
                        }
                    }
                }
                Ok(json!({}))
            }
            "Target.attachToTarget" | "Target.attachToBrowserTarget" => {
                if c.method == "Target.attachToBrowserTarget" {
                    return Some(Err(RpcError::server("Not supported")));
                }
                let Some(tab) = c.str_param("targetId").and_then(|id| self.tab_of(id)) else {
                    return Some(Err(RpcError::server("No target with given id found")));
                };
                if !c.bool_param("flatten") {
                    return Some(Err(RpcError::server(
                        "Only flat sessions are supported (attach with flatten: true)",
                    )));
                }
                let wire = self.attach(origin.client, tab, origin.wire);
                self.sync_attached(tab);
                Ok(json!({ "sessionId": wire }))
            }
            "Target.detachFromTarget" => {
                let Some(wire) = c.str_param("sessionId") else {
                    return Some(Err(RpcError::invalid_params("sessionId")));
                };
                let Some(s) = self
                    .sessions
                    .iter()
                    .find(|s| s.client == origin.client && s.wire.as_deref() == Some(wire))
                else {
                    return Some(Err(RpcError::server("No session with given id")));
                };
                let (number, tab) = (s.number, s.tab);
                let target_id = self.target_id(tab);
                self.drop_session(host, number);
                self.server.send(
                    origin.client,
                    rpc::event(
                        "Target.detachedFromTarget",
                        json!({ "sessionId": wire, "targetId": target_id }),
                        origin.wire,
                    ),
                );
                Ok(json!({}))
            }
            "Target.createTarget" => {
                let url = c.str_param("url").unwrap_or("about:blank");
                let url = if url.is_empty() { "about:blank" } else { url };
                match host.create_tab(url, c.bool_param("background")) {
                    Some(tab) => {
                        self.sync_targets(host);
                        Ok(json!({ "targetId": self.target_id(tab) }))
                    }
                    None => Err(RpcError::server("Failed to open a new tab")),
                }
            }
            "Target.closeTarget" => match c.str_param("targetId").and_then(|id| self.tab_of(id)) {
                Some(tab) => Ok(json!({ "success": host.close_tab(tab) })),
                None => Err(RpcError::server("No target with given id found")),
            },
            "Target.activateTarget" => {
                match c.str_param("targetId").and_then(|id| self.tab_of(id)) {
                    Some(tab) if host.activate_tab(tab) => Ok(json!({})),
                    _ => Err(RpcError::server("No target with given id found")),
                }
            }
            "Target.getBrowserContexts" => Ok(json!({ "browserContextIds": [] })),
            "Debugger.enable" => Ok(json!({ "debuggerId": format!("{}.debugger", self.prefix) })),
            "Log.enable" | "Log.disable" => {
                let on = c.method == "Log.enable";
                if let Some(d) = self.domains(origin) {
                    d.log = on;
                }
                Ok(json!({}))
            }
            "Log.clear" => Ok(json!({})),
            "Network.enable" | "Network.disable" => {
                let on = c.method == "Network.enable";
                let tab = self.session_tab(origin).ok();
                if let Some(d) = self.domains(origin) {
                    d.network = on;
                }
                if let Some(tab) = tab
                    && !on
                    && !self.network_watched(tab)
                {
                    self.network.remove(&tab);
                }
                self.update_observation(host);
                Ok(json!({}))
            }
            "Network.setCacheDisabled" => {
                let on = c.bool_param("cacheDisabled");
                if let Some(d) = self.domains(origin) {
                    d.cache_disabled = on;
                }
                self.update_observation(host);
                Ok(json!({}))
            }
            "Network.setExtraHTTPHeaders" => {
                let mut headers = Vec::new();
                if let Some(obj) = c.params.get("headers").and_then(Value::as_object) {
                    for (name, value) in obj {
                        let Some(value) = value.as_str() else {
                            return Some(Err(RpcError::invalid_params("headers")));
                        };
                        headers.push((name.to_ascii_lowercase(), value.to_owned()));
                    }
                }
                if let Some(d) = self.domains(origin) {
                    d.extra_headers = headers;
                }
                self.update_observation(host);
                Ok(json!({}))
            }
            "Network.getResponseBody" => {
                let tab = match self.session_tab(origin) {
                    Ok(t) => t,
                    Err(e) => return Some(Err(e)),
                };
                let id = c.str_param("requestId").unwrap_or("");
                self.network
                    .get(&tab)
                    .ok_or_else(|| RpcError::server("No resource with given identifier found"))
                    .and_then(|log| log.body(id).map_err(RpcError::server))
            }
            "Network.clearBrowserCache" | "Network.clearBrowserCookies" => Ok(json!({})),
            "Page.enable" | "Page.disable" => {
                let on = c.method == "Page.enable";
                if let Some(d) = self.domains(origin) {
                    d.page = on;
                }
                Ok(json!({}))
            }
            "Page.setLifecycleEventsEnabled" => {
                let on = c.bool_param("enabled");
                if let Some(d) = self.domains(origin) {
                    d.lifecycle = on;
                }
                Ok(json!({}))
            }
            "Page.getFrameTree" | "Page.getResourceTree" => {
                let tab = match self.session_tab(origin) {
                    Ok(t) => t,
                    Err(e) => return Some(Err(e)),
                };
                let frame = self.frame_json(tab);
                if c.method == "Page.getResourceTree" {
                    Ok(json!({ "frameTree": { "frame": frame, "resources": [] } }))
                } else {
                    Ok(json!({ "frameTree": { "frame": frame } }))
                }
            }
            "Page.navigate" => {
                let tab = match self.session_tab(origin) {
                    Ok(t) => t,
                    Err(e) => return Some(Err(e)),
                };
                let Some(url) = c.str_param("url") else {
                    return Some(Err(RpcError::invalid_params("url")));
                };
                if !url.contains(':') {
                    return Some(Ok(json!({
                        "frameId": self.target_id(tab),
                        "errorText": "Cannot navigate to invalid URL",
                    })));
                }
                match host.navigate(tab, url) {
                    Some(loader) => {
                        self.started(tab, loader);
                        Ok(json!({ "frameId": self.target_id(tab), "loaderId": loader_id(loader) }))
                    }
                    None => Err(RpcError::server("Cannot navigate")),
                }
            }
            "Page.reload" => {
                let tab = match self.session_tab(origin) {
                    Ok(t) => t,
                    Err(e) => return Some(Err(e)),
                };
                match host.reload(tab, c.bool_param("ignoreCache")) {
                    Some(loader) => {
                        self.started(tab, loader);
                        Ok(json!({}))
                    }
                    None => Err(RpcError::server("Cannot reload")),
                }
            }
            "Page.stopLoading" => {
                let tab = match self.session_tab(origin) {
                    Ok(t) => t,
                    Err(e) => return Some(Err(e)),
                };
                if host.stop_loading(tab) {
                    Ok(json!({}))
                } else {
                    Err(RpcError::server("No target with given id found"))
                }
            }
            "Page.getNavigationHistory" => {
                let tab = match self.session_tab(origin) {
                    Ok(t) => t,
                    Err(e) => return Some(Err(e)),
                };
                let (entries, current) = host.history(tab);
                let entries: Vec<Value> = entries
                    .iter()
                    .enumerate()
                    .map(|(i, (url, title))| {
                        json!({
                            "id": i,
                            "url": url,
                            "userTypedURL": url,
                            "title": title,
                            "transitionType": "typed",
                        })
                    })
                    .collect();
                Ok(json!({ "currentIndex": current, "entries": entries }))
            }
            "Page.navigateToHistoryEntry" => {
                let tab = match self.session_tab(origin) {
                    Ok(t) => t,
                    Err(e) => return Some(Err(e)),
                };
                let Some(entry) = c.params.get("entryId").and_then(Value::as_i64) else {
                    return Some(Err(RpcError::invalid_params("entryId")));
                };
                let (_, current) = host.history(tab);
                let delta = entry - current as i64;
                if delta == 0 || host.history_go(tab, delta as i32) {
                    Ok(json!({}))
                } else {
                    Err(RpcError::server("No entry with passed id"))
                }
            }
            "Page.captureScreenshot" => {
                let tab = match self.session_tab(origin) {
                    Ok(t) => t,
                    Err(e) => return Some(Err(e)),
                };
                let format = c.str_param("format").unwrap_or("png");
                if format != "png" {
                    // Only PNG is encoded; JPEG/WebP requests get a PNG.
                    if debug_log() {
                        eprintln!(
                            "rustomium: DevTools: {format} screenshot requested, sending PNG"
                        );
                    }
                }
                let clip = c.params.get("clip").and_then(|v| {
                    Some(Clip {
                        x: v.get("x")?.as_f64()? as f32,
                        y: v.get("y")?.as_f64()? as f32,
                        width: v.get("width")?.as_f64()? as f32,
                        height: v.get("height")?.as_f64()? as f32,
                        scale: v.get("scale").and_then(Value::as_f64).unwrap_or(1.0) as f32,
                    })
                });
                match host.screenshot(tab, clip, c.bool_param("captureBeyondViewport")) {
                    Ok(png) => Ok(json!({ "data": crate::base64::encode(&png) })),
                    Err(e) => Err(RpcError::server(e)),
                }
            }
            "Page.getLayoutMetrics" => {
                let tab = match self.session_tab(origin) {
                    Ok(t) => t,
                    Err(e) => return Some(Err(e)),
                };
                let m = host.layout_metrics(tab).unwrap_or_default();
                let viewport = json!({
                    "offsetX": 0, "offsetY": 0,
                    "pageX": m.scroll_x, "pageY": m.scroll_y,
                    "clientWidth": m.viewport_width, "clientHeight": m.viewport_height,
                    "scale": 1, "zoom": 1,
                });
                let layout = json!({
                    "pageX": m.scroll_x as i64, "pageY": m.scroll_y as i64,
                    "clientWidth": m.viewport_width as i64, "clientHeight": m.viewport_height as i64,
                });
                let content = json!({
                    "x": 0, "y": 0, "width": m.content_width, "height": m.content_height,
                });
                Ok(json!({
                    "layoutViewport": layout,
                    "visualViewport": viewport,
                    "contentSize": content,
                    "cssLayoutViewport": layout,
                    "cssVisualViewport": viewport,
                    "cssContentSize": content,
                }))
            }
            "Page.addScriptToEvaluateOnNewDocument" => {
                let Some(source) = c.str_param("source") else {
                    return Some(Err(RpcError::invalid_params("source")));
                };
                let id = self.next_script;
                self.next_script += 1;
                let tab = self.session_tab(origin).ok();
                let number = origin
                    .session
                    .and_then(|i| self.sessions.get(i))
                    .map(|s| s.number);
                if let Some(d) = self.domains(origin) {
                    d.scripts.push((id, source.to_owned()));
                }
                if let (Some(tab), Some(number)) = (tab, number) {
                    let request = self.request_id();
                    host.to_renderer(
                        tab,
                        number,
                        request,
                        "DevTools.addScript",
                        json!({ "identifier": id.to_string(), "source": source }).to_string(),
                    );
                }
                Ok(json!({ "identifier": id.to_string() }))
            }
            "Page.removeScriptToEvaluateOnNewDocument" => {
                let id: u64 = c
                    .str_param("identifier")
                    .and_then(|s| s.parse().ok())
                    .unwrap_or(0);
                let tab = self.session_tab(origin).ok();
                let number = origin
                    .session
                    .and_then(|i| self.sessions.get(i))
                    .map(|s| s.number);
                if let Some(d) = self.domains(origin) {
                    d.scripts.retain(|(i, _)| *i != id);
                }
                if let (Some(tab), Some(number)) = (tab, number) {
                    let request = self.request_id();
                    host.to_renderer(
                        tab,
                        number,
                        request,
                        "DevTools.removeScript",
                        json!({ "identifier": id.to_string() }).to_string(),
                    );
                }
                Ok(json!({}))
            }
            "Page.createIsolatedWorld" => {
                // No isolated worlds: the main world's context serves.
                return self.forward(host, origin, c);
            }
            "Page.startScreencast" => {
                let tab = match self.session_tab(origin) {
                    Ok(t) => t,
                    Err(e) => return Some(Err(e)),
                };
                let num =
                    |n: &str, d: f64| c.params.get(n).and_then(Value::as_f64).unwrap_or(d) as f32;
                if let Some(d) = self.domains(origin) {
                    d.screencast = Some(Screencast {
                        max_width: num("maxWidth", 1600.0).max(16.0),
                        max_height: num("maxHeight", 1200.0).max(16.0),
                        ..Screencast::default()
                    });
                }
                let session = origin
                    .session
                    .and_then(|i| self.sessions.get(i))
                    .map(|s| s.number);
                if let Some(n) = session {
                    self.screencast_frame(host, tab, n);
                }
                Ok(json!({}))
            }
            "Page.stopScreencast" => {
                if let Some(d) = self.domains(origin) {
                    d.screencast = None;
                }
                Ok(json!({}))
            }
            "Page.screencastFrameAck" => {
                let tab = self.session_tab(origin).ok();
                let session = origin
                    .session
                    .and_then(|i| self.sessions.get(i))
                    .map(|s| s.number);
                let mut again = false;
                if let Some(sc) = self.domains(origin).and_then(|d| d.screencast.as_mut()) {
                    sc.waiting = false;
                    again = std::mem::take(&mut sc.stale);
                }
                if again && let (Some(tab), Some(n)) = (tab, session) {
                    self.screencast_frame(host, tab, n);
                }
                Ok(json!({}))
            }
            "Page.bringToFront" => match self.session_tab(origin) {
                Ok(tab) => {
                    host.activate_tab(tab);
                    Ok(json!({}))
                }
                Err(e) => Err(e),
            },
            "Page.close" => match self.session_tab(origin) {
                Ok(tab) => {
                    host.close_tab(tab);
                    Ok(json!({}))
                }
                Err(e) => Err(e),
            },
            "Page.getAppManifest" => Ok(json!({ "url": "", "errors": [] })),
            "Page.getInstallabilityErrors" => Ok(json!({ "installabilityErrors": [] })),
            "Page.getPermissionsPolicyState" => Ok(json!({ "states": [] })),
            "Page.getOriginTrials" => Ok(json!({ "originTrials": [] })),
            "Page.getAdScriptAncestry" => Ok(json!({})),
            "Storage.getStorageKeyForFrame" | "Storage.getStorageKey" => {
                match self.session_tab(origin) {
                    Ok(tab) => {
                        let url = self
                            .targets
                            .iter()
                            .find(|t| t.info.tab == tab)
                            .map(|t| t.info.url.clone())
                            .unwrap_or_default();
                        Ok(json!({ "storageKey": format!("{}/", origin_of(&url)) }))
                    }
                    Err(e) => Err(e),
                }
            }
            "Emulation.setDeviceMetricsOverride" => {
                let tab = match self.session_tab(origin) {
                    Ok(t) => t,
                    Err(e) => return Some(Err(e)),
                };
                let num = |n: &str| c.params.get(n).and_then(Value::as_f64).unwrap_or(0.0) as f32;
                let (w, h, s) = (num("width"), num("height"), num("deviceScaleFactor"));
                if w > 0.0 && h > 0.0 {
                    host.emulate_viewport(tab, Some((w, h, if s > 0.0 { s } else { 1.0 })));
                }
                Ok(json!({}))
            }
            "Emulation.setGeolocationOverride" | "Emulation.clearGeolocationOverride" => {
                let tab = match self.session_tab(origin) {
                    Ok(t) => t,
                    Err(e) => return Some(Err(e)),
                };
                let set = c.method == "Emulation.setGeolocationOverride";
                let num = |n: &str| c.params.get(n).and_then(Value::as_f64);
                let position = match (num("latitude"), num("longitude"), num("accuracy")) {
                    (Some(latitude), Some(longitude), Some(accuracy)) => {
                        if latitude.abs() > 90.0 || longitude.abs() > 180.0 || accuracy < 0.0 {
                            return Some(Err(RpcError::invalid_params("Invalid position")));
                        }
                        Some(Position {
                            latitude,
                            longitude,
                            accuracy,
                            altitude: num("altitude"),
                            altitude_accuracy: num("altitudeAccuracy"),
                            heading: num("heading"),
                            speed: num("speed"),
                        })
                    }
                    _ => None,
                };
                host.override_geolocation(tab, set.then_some(position));
                if let Some(s) = origin.session.and_then(|i| self.sessions.get_mut(i)) {
                    s.domains.geolocation = set;
                }
                Ok(json!({}))
            }
            m if STUBS.contains(&m) => {
                if m == "Emulation.clearDeviceMetricsOverride"
                    && let Ok(tab) = self.session_tab(origin)
                {
                    host.emulate_viewport(tab, None);
                }
                if debug_log() {
                    eprintln!("rustomium: DevTools: stub {m}");
                }
                Ok(json!({}))
            }
            m => {
                if debug_log() {
                    eprintln!("rustomium: DevTools: unknown method {m}");
                }
                Err(RpcError::method_not_found(m))
            }
        })
    }

    fn forward(
        &mut self,
        host: &mut dyn Host,
        origin: Origin<'_>,
        c: &Command,
    ) -> Option<Result<Value, RpcError>> {
        let Some(session) = origin.session.and_then(|i| self.sessions.get_mut(i)) else {
            return Some(Err(RpcError::server("Not attached to an active page")));
        };
        match c.method.as_str() {
            "Runtime.enable" => session.domains.runtime = true,
            "Runtime.disable" => session.domains.runtime = false,
            "DOM.enable" => session.domains.dom = true,
            "DOM.disable" => session.domains.dom = false,
            "CSS.enable" => session.domains.css = true,
            "CSS.disable" => session.domains.css = false,
            _ => {}
        }
        let (tab, number) = (session.tab, session.number);
        let request = self.request_id();
        if !host.to_renderer(
            tab,
            number,
            request,
            &c.method,
            self.renderer_params(tab, &c.method, &c.params),
        ) {
            // No renderer (before the first navigation, after a crash):
            // enabling succeeds and takes effect with the next renderer.
            return Some(match c.method.as_str() {
                m if m.ends_with(".enable") || m.ends_with(".disable") => Ok(json!({})),
                _ => Err(RpcError::server("The page has no renderer")),
            });
        }
        self.pending.insert(
            request,
            Pending {
                client: origin.client,
                session: number,
                id: c.id,
                tab,
                method: c.method.clone(),
            },
        );
        None
    }

    /// Re-enables a new renderer's domains for the tab's sessions.
    fn renderer_started(&mut self, host: &mut dyn Host, tab: u64) {
        // Commands the old renderer did not answer fail.
        let failed: Vec<u64> = self
            .pending
            .iter()
            .filter(|(_, p)| p.tab == tab)
            .map(|(r, _)| *r)
            .collect();
        for request in failed {
            let method = self.pending.get(&request).map(|p| p.method.clone());
            if method.as_deref().is_some_and(|m| m.ends_with(".enable")) {
                // Answered below by re-enabling.
                if let Some(p) = self.pending.remove(&request) {
                    let wire = self.wire_of(p.session);
                    self.server
                        .send(p.client, rpc::reply(p.id, json!({}), wire.as_deref()));
                }
            } else {
                self.fail_pending(request, "Inspected target navigated or closed");
            }
        }
        let sessions: Vec<(u64, Option<String>, u64, Domains)> = self
            .sessions
            .iter()
            .filter(|s| s.tab == tab)
            .map(|s| (s.number, s.wire.clone(), s.client, s.domains.clone()))
            .collect();
        for (number, wire, client, d) in sessions {
            if d.runtime {
                self.server.send(
                    client,
                    rpc::event(
                        "Runtime.executionContextsCleared",
                        json!({}),
                        wire.as_deref(),
                    ),
                );
            }
            for (id, source) in &d.scripts {
                let request = self.request_id();
                host.to_renderer(
                    tab,
                    number,
                    request,
                    "DevTools.addScript",
                    json!({ "identifier": id.to_string(), "source": source }).to_string(),
                );
            }
            for (on, method) in [
                (d.runtime, "Runtime.enable"),
                (d.dom, "DOM.enable"),
                (d.css, "CSS.enable"),
            ] {
                if on {
                    let request = self.request_id();
                    host.to_renderer(
                        tab,
                        number,
                        request,
                        method,
                        self.renderer_params(tab, method, &json!({})),
                    );
                }
            }
        }
    }

    /// Sends session `number` a screencast frame of `tab`, unless the last
    /// one is not acknowledged yet (then one follows the acknowledgement).
    fn screencast_frame(&mut self, host: &mut dyn Host, tab: u64, number: u64) {
        let Some(s) = self.sessions.iter_mut().find(|s| s.number == number) else {
            return;
        };
        let Some(sc) = s.domains.screencast.as_mut() else {
            return;
        };
        if sc.waiting {
            sc.stale = true;
            return;
        }
        let sc = *sc;
        let Some(m) = host.layout_metrics(tab) else {
            return;
        };
        let scale = (sc.max_width / m.viewport_width.max(1.0))
            .min(sc.max_height / m.viewport_height.max(1.0))
            .min(1.0)
            / m.scale.max(0.25);
        let clip = Clip {
            x: m.scroll_x,
            y: m.scroll_y,
            width: m.viewport_width,
            height: m.viewport_height,
            scale,
        };
        let Ok(png) = host.screenshot(tab, Some(clip), false) else {
            return;
        };
        let wall = self.wall();
        let Some(s) = self.sessions.iter_mut().find(|s| s.number == number) else {
            return;
        };
        let Some(state) = s.domains.screencast.as_mut() else {
            return;
        };
        state.waiting = true;
        state.next_frame += 1;
        let frame = state.next_frame;
        let params = json!({
            "data": crate::base64::encode(&png),
            "metadata": {
                "offsetTop": 0,
                "pageScaleFactor": 1,
                "deviceWidth": m.viewport_width,
                "deviceHeight": m.viewport_height,
                "scrollOffsetX": m.scroll_x,
                "scrollOffsetY": m.scroll_y,
                "timestamp": wall,
            },
            "sessionId": frame,
        });
        self.server.send(
            s.client,
            rpc::event("Page.screencastFrame", params, s.wire.as_deref()),
        );
    }

    /// A command's params for the renderer: enabling a domain tells it the
    /// main frame's id (the target id), which its events must carry.
    fn renderer_params(&self, tab: u64, method: &str, params: &Value) -> String {
        let mut params = params.clone();
        if matches!(method, "Runtime.enable" | "DOM.enable")
            && let Value::Object(o) = &mut params
        {
            o.insert("frameId".into(), Value::String(self.target_id(tab)));
        }
        params.to_string()
    }

    fn frame_json(&self, tab: u64) -> Value {
        let (url, loader) = self
            .targets
            .iter()
            .find(|t| t.info.tab == tab)
            .map(|t| (t.info.url.clone(), t.loader))
            .unwrap_or_default();
        let origin = origin_of(&url);
        let secure = url.starts_with("https:")
            || url.starts_with("file:")
            || origin.contains("://localhost")
            || origin.contains("://127.0.0.1");
        json!({
            "id": self.target_id(tab),
            "loaderId": loader_id(loader),
            "url": url.split('#').next().unwrap_or(&url),
            "domainAndRegistry": "",
            "securityOrigin": origin,
            "mimeType": "text/html",
            "secureContextType": if secure { "Secure" } else { "InsecureScheme" },
            "crossOriginIsolatedContextType": "NotIsolated",
            "gatedAPIFeatures": [],
        })
    }

    fn started(&mut self, tab: u64, loader: u64) {
        if let Some(t) = self.targets.iter_mut().find(|t| t.info.tab == tab) {
            t.loader = loader;
        }
        let frame = self.target_id(tab);
        self.page_event(
            tab,
            "Page.frameRequestedNavigation",
            json!({ "frameId": frame, "reason": "scriptInitiated", "url": "", "disposition": "currentTab" }),
            false,
        );
    }

    /// Sends a Page event to the tab's sessions with Page enabled (or
    /// lifecycle events enabled, when `lifecycle`).
    fn page_event(&self, tab: u64, method: &str, params: Value, lifecycle: bool) {
        for s in self.sessions.iter().filter(|s| s.tab == tab) {
            let on = if lifecycle {
                s.domains.lifecycle
            } else {
                s.domains.page
            };
            if on {
                self.server.send(
                    s.client,
                    rpc::event(method, params.clone(), s.wire.as_deref()),
                );
            }
        }
    }

    fn lifecycle(&self, tab: u64, loader: u64, name: &str) {
        self.page_event(
            tab,
            "Page.lifecycleEvent",
            json!({
                "frameId": self.target_id(tab),
                "loaderId": loader_id(loader),
                "name": name,
                "timestamp": self.now(),
            }),
            true,
        );
    }

    /// Handles what a tab reported.
    pub fn tab_event(&mut self, host: &mut dyn Host, tab: u64, event: TabEvent) {
        if !self.targets.iter().any(|t| t.info.tab == tab) {
            self.sync_targets(host);
        }
        let frame = self.target_id(tab);
        match event {
            TabEvent::RendererStarted => self.renderer_started(host, tab),
            TabEvent::RendererGone { crashed } => {
                if crashed {
                    for s in self.sessions.iter().filter(|s| s.tab == tab) {
                        self.server.send(
                            s.client,
                            rpc::event("Inspector.targetCrashed", json!({}), s.wire.as_deref()),
                        );
                    }
                }
                let failed: Vec<u64> = self
                    .pending
                    .iter()
                    .filter(|(_, p)| p.tab == tab)
                    .map(|(r, _)| *r)
                    .collect();
                for request in failed {
                    self.fail_pending(request, "Target crashed");
                }
            }
            TabEvent::Loading { loader } => {
                if let Some(t) = self.targets.iter_mut().find(|t| t.info.tab == tab) {
                    t.loading = true;
                    t.loader = loader;
                }
                self.page_event(
                    tab,
                    "Page.frameStartedLoading",
                    json!({ "frameId": frame }),
                    false,
                );
            }
            TabEvent::Committed { loader, url, error } => {
                if let Some(t) = self.targets.iter_mut().find(|t| t.info.tab == tab) {
                    t.loader = loader;
                    t.info.url = url.clone();
                }
                let _ = error;
                self.lifecycle(tab, loader, "init");
                let frame_json = self.frame_json(tab);
                self.page_event(
                    tab,
                    "Page.frameNavigated",
                    json!({ "frame": frame_json, "type": "Navigation" }),
                    false,
                );
                self.lifecycle(tab, loader, "commit");
                self.sync_targets(host);
            }
            TabEvent::SameDocument { url } => {
                if let Some(t) = self.targets.iter_mut().find(|t| t.info.tab == tab) {
                    t.info.url = url.clone();
                }
                self.page_event(
                    tab,
                    "Page.navigatedWithinDocument",
                    json!({ "frameId": frame, "url": url, "navigationType": "historyApi" }),
                    false,
                );
                self.sync_targets(host);
            }
            TabEvent::DomContentLoaded { loader } => {
                self.page_event(
                    tab,
                    "Page.domContentEventFired",
                    json!({ "timestamp": self.now() }),
                    false,
                );
                self.lifecycle(tab, loader, "DOMContentLoaded");
            }
            TabEvent::Load { loader } => {
                let was_loading = self
                    .targets
                    .iter_mut()
                    .find(|t| t.info.tab == tab)
                    .map(|t| std::mem::replace(&mut t.loading, false))
                    .unwrap_or(false);
                self.page_event(
                    tab,
                    "Page.loadEventFired",
                    json!({ "timestamp": self.now() }),
                    false,
                );
                self.lifecycle(tab, loader, "load");
                if was_loading {
                    self.page_event(
                        tab,
                        "Page.frameStoppedLoading",
                        json!({ "frameId": frame }),
                        false,
                    );
                }
            }
            TabEvent::Settled { loader } => {
                self.lifecycle(tab, loader, "networkAlmostIdle");
                self.lifecycle(tab, loader, "networkIdle");
            }
            TabEvent::Frame => {
                let casting: Vec<u64> = self
                    .sessions
                    .iter()
                    .filter(|s| s.tab == tab && s.domains.screencast.is_some())
                    .map(|s| s.number)
                    .collect();
                for n in casting {
                    self.screencast_frame(host, tab, n);
                }
            }
            TabEvent::Title(title) => {
                if let Some(t) = self.targets.iter_mut().find(|t| t.info.tab == tab) {
                    t.info.title = title;
                }
                self.sync_targets(host);
            }
            TabEvent::Reply { request, result } => {
                let Some(p) = self.pending.remove(&request) else {
                    return;
                };
                if p.tab != tab {
                    return;
                }
                let wire = self.wire_of(p.session);
                let text = match result {
                    Ok(json) => rpc::reply_raw(p.id, &json, wire.as_deref()),
                    Err((code, message)) => {
                        rpc::error_reply(Some(p.id), &RpcError { code, message }, wire.as_deref())
                    }
                };
                self.server.send(p.client, text);
            }
            TabEvent::Event {
                session,
                method,
                params,
            } => {
                let Ok(params) = serde_json::from_str::<Value>(&params) else {
                    return;
                };
                let domain = method.split('.').next().unwrap_or("");
                for s in self.sessions.iter().filter(|s| s.tab == tab) {
                    let wanted = match session {
                        Some(n) => n == s.number,
                        None => match domain {
                            "Runtime" => s.domains.runtime,
                            "DOM" => s.domains.dom,
                            "CSS" => s.domains.css,
                            "Log" => s.domains.log,
                            "Page" => s.domains.page,
                            _ => false,
                        },
                    };
                    if wanted {
                        self.server.send(
                            s.client,
                            rpc::event(&method, params.clone(), s.wire.as_deref()),
                        );
                    }
                }
            }
        }
    }

    /// Whether a session of `tab` has Network enabled.
    fn network_watched(&self, tab: u64) -> bool {
        self.sessions
            .iter()
            .any(|s| s.tab == tab && s.domains.network)
    }

    /// Handles what the network service observed for a tab.
    pub fn net_event(&mut self, tab: u64, event: NetEvent) {
        if !self.network_watched(tab) {
            return;
        }
        let (loader, url) = self
            .targets
            .iter()
            .find(|t| t.info.tab == tab)
            .map(|t| (loader_id(t.loader), t.info.url.clone()))
            .unwrap_or_default();
        let frame = self.target_id(tab);
        let cx = EventContext {
            timestamp: self.now(),
            wall_time: self.wall(),
            frame: &frame,
            loader: &loader,
            document_url: &url,
        };
        let events = self.network.entry(tab).or_default().event(event, &cx);
        for (method, params) in events {
            for s in self
                .sessions
                .iter()
                .filter(|s| s.tab == tab && s.domains.network)
            {
                self.server.send(
                    s.client,
                    rpc::event(method, params.clone(), s.wire.as_deref()),
                );
            }
        }
    }

    /// Sends a `Log.entryAdded` to the tab's sessions with Log enabled.
    pub fn log_entry(&self, tab: u64, source: &str, level: &str, text: &str, url: Option<&str>) {
        let mut entry = json!({
            "source": source,
            "level": level,
            "text": text,
            "timestamp": self.wall() * 1000.0,
        });
        if let Some(u) = url {
            entry["url"] = Value::String(u.to_owned());
        }
        for s in self
            .sessions
            .iter()
            .filter(|s| s.tab == tab && s.domains.log)
        {
            self.server.send(
                s.client,
                rpc::event(
                    "Log.entryAdded",
                    json!({ "entry": entry }),
                    s.wire.as_deref(),
                ),
            );
        }
    }

    /// The tabs whose requests the network service should report now.
    fn update_observation(&mut self, host: &mut dyn Host) {
        let mut tabs: BTreeSet<u64> = BTreeSet::new();
        for s in &self.sessions {
            if s.domains.network {
                tabs.insert(s.tab);
            }
        }
        let observed: Vec<NetObserve> = tabs
            .into_iter()
            .map(|tab| {
                let mut o = NetObserve {
                    tab,
                    ..NetObserve::default()
                };
                let mut seen = HashSet::new();
                for s in self
                    .sessions
                    .iter()
                    .filter(|s| s.tab == tab && s.domains.network)
                {
                    o.cache_disabled |= s.domains.cache_disabled;
                    for (n, v) in &s.domains.extra_headers {
                        if seen.insert(n.clone()) {
                            o.extra_headers.push((n.clone(), v.clone()));
                        }
                    }
                }
                o
            })
            .collect();
        if observed != self.observed {
            self.observed = observed.clone();
            host.observe_network(observed);
        }
    }

    /// Updates `attached` in target infos after an attach.
    fn sync_attached(&mut self, tab: u64) {
        let info = self.info_of(tab);
        self.to_discovering("Target.targetInfoChanged", &json!({ "targetInfo": info }));
    }

    /// Whether `Browser.close` was called.
    pub fn closing(&self) -> bool {
        self.closing
    }
}

fn loader_id(loader: u64) -> String {
    format!("L{loader:015X}")
}

fn display_title(info: &TabInfo) -> String {
    if info.title.is_empty() {
        info.url.clone()
    } else {
        info.title.clone()
    }
}

/// The ASCII origin of a URL (`scheme://host[:port]`, `null` for opaque ones).
fn origin_of(url: &str) -> String {
    let Some((scheme, rest)) = url.split_once("://") else {
        return "null".into();
    };
    if !matches!(scheme, "http" | "https" | "ws" | "wss" | "rustomium") {
        return if scheme == "file" {
            "file://".into()
        } else {
            "null".into()
        };
    }
    let host = rest.split(['/', '?', '#']).next().unwrap_or("");
    let host = host.rsplit('@').next().unwrap_or(host);
    format!("{scheme}://{host}")
}

#[cfg(test)]
mod tests;
