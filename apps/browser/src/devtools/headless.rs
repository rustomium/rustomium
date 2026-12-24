//! `--headless --remote-debugging-port=<port>`: the browser without
//! windows, driven only through the DevTools protocol (Puppeteer-style
//! clients, tests). Tabs are ordinary [`Tab`]s (renderer processes,
//! sandbox, site isolation, the network service); their pages count as
//! visible and render frames, which `Page.captureScreenshot` rasterizes
//! on the CPU. Nothing asks the user: file choosers are canceled and
//! permissions denied.
//!
//! With `--auto-open-devtools-for-tabs` every tab gets the built-in
//! developer tools as a tab of its own (`rustomium://devtools`, see
//! `super::frontend`), which clients can drive like any page (tests).

use std::process::ExitCode;
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::time::{Duration, Instant};

use rustomium_net::{NetClient, NetConfig};
use rustomium_renderer::protocol::{PageReply, PageRequest};
use rustomium_renderer::{Disposition, RendererOptions, Viewport, Waker};

use super::{Browser, Options};
use crate::tab::{NavAction, Tab, TabUpdate};

/// The headless browser's settings.
#[derive(Debug)]
pub(crate) struct HeadlessOptions {
    /// The server.
    pub(crate) devtools: Options,
    /// The first tab's URL (`about:blank` when none).
    pub(crate) url: Option<String>,
    /// Viewport of new tabs (CSS px).
    pub(crate) width: u32,
    /// Viewport of new tabs (CSS px).
    pub(crate) height: u32,
    /// Device scale factor.
    pub(crate) scale: f32,
    /// Prefer a dark colour scheme.
    pub(crate) dark: bool,
    /// Renderer options.
    pub(crate) renderer: RendererOptions,
    /// `--auto-open-devtools-for-tabs`.
    pub(crate) auto_open_devtools: bool,
}

struct Headless {
    tabs: Vec<Tab>,
    net: Option<NetClient>,
    waker: Waker,
    renderer: RendererOptions,
    viewport: Viewport,
    next_id: u64,
    closing: bool,
    /// `--auto-open-devtools-for-tabs`.
    auto_devtools: bool,
    /// Developer tools tabs opened since the hub last ran: (page, inspected).
    frontends_opened: Vec<(u64, u64)>,
    /// Developer tools tabs closed since then.
    frontends_closed: Vec<u64>,
    /// What developer tools pages reported: a message, or a new document.
    devtools_inbox: Vec<(u64, Option<String>)>,
}

impl Headless {
    fn new_tab(&mut self, url: &str, by: Option<rustomium_net::Initiator>) -> Option<u64> {
        let net = self.net()?;
        self.next_id += 1;
        let id = self.next_id;
        let mut tab = Tab::new(
            id,
            net,
            Some(self.waker.clone()),
            self.renderer,
            self.viewport,
        );
        tab.set_started_by(url, by);
        tab.navigate(url, NavAction::Push, 0.0);
        self.tabs.push(tab);
        if self.auto_devtools {
            self.new_frontend(id);
        }
        Some(id)
    }

    /// Opens the developer tools of tab `inspected` in a tab of their own.
    fn new_frontend(&mut self, inspected: u64) {
        let Some(net) = self.net() else { return };
        self.next_id += 1;
        let page = self.next_id;
        let mut tab = Tab::new(
            page,
            net,
            Some(self.waker.clone()),
            self.renderer,
            self.viewport,
        );
        tab.set_devtools_frontend();
        let url = rustomium_features::devtools::devtools_url(inspected);
        tab.navigate(&url, NavAction::Push, 0.0);
        self.tabs.push(tab);
        self.frontends_opened.push((page, inspected));
    }

    /// Reads the renderers' messages and acts on what needs the browser.
    fn poll(&mut self) {
        let mut opens = Vec::new();
        for tab in &mut self.tabs {
            for update in tab.poll() {
                match update {
                    TabUpdate::DevTools(data) => self.devtools_inbox.push((tab.id, Some(data))),
                    TabUpdate::Url(_) if tab.is_devtools_frontend() => {
                        self.devtools_inbox.push((tab.id, None));
                    }
                    TabUpdate::Open(url, Disposition::CurrentTab)
                    | TabUpdate::Navigate(url, false) => {
                        let scroll = tab.scroll().1;
                        tab.navigate(&url, NavAction::Push, scroll);
                    }
                    TabUpdate::Navigate(url, true) => {
                        let scroll = tab.scroll().1;
                        tab.navigate(&url, NavAction::Replace, scroll);
                    }
                    TabUpdate::Open(url, _) => {
                        let by = tab.take_started_by(&url);
                        opens.push((url, by));
                    }
                    TabUpdate::Reload => {
                        let scroll = tab.scroll().1;
                        tab.reload(scroll);
                    }
                    TabUpdate::HistoryGo(delta) => {
                        let scroll = tab.scroll().1;
                        tab.go(delta, scroll);
                    }
                    TabUpdate::ScrollTo(x, y) => tab.scrolled(x, y),
                    // Nobody to ask.
                    TabUpdate::ConfirmLeaving { .. } => {
                        tab.user_answered(true);
                    }
                    TabUpdate::ReadClipboard(id) => tab.clipboard_data(id, None),
                    TabUpdate::PageRequest(
                        _,
                        PageRequest::Geolocation {
                            active,
                            high_accuracy,
                        },
                        _,
                    ) => {
                        let waker = self.waker.clone();
                        tab.watch_position(active, high_accuracy, &waker);
                    }
                    TabUpdate::PageRequest(id, request, _) if id != 0 => {
                        let reply = match request {
                            PageRequest::ChooseFiles { .. } => PageReply::Files(Vec::new()),
                            PageRequest::Permission { .. } => {
                                PageReply::Permission("denied".into())
                            }
                            PageRequest::Fullscreen { .. } => PageReply::Fullscreen(false),
                            PageRequest::EyeDropper => PageReply::EyeDropper(None),
                            PageRequest::PictureInPicture(_) => PageReply::PictureInPicture(
                                rustomium_renderer::protocol::PipEvent::Refused,
                            ),
                            PageRequest::PointerLock { .. } => PageReply::PointerLock(false),
                            PageRequest::Print | PageRequest::Notification { .. } => {
                                PageReply::Done
                            }
                            PageRequest::KeyboardLayout => PageReply::KeyboardLayout(
                                rustomium_renderer::system_info::keyboard_layout(),
                            ),
                            PageRequest::Battery => {
                                PageReply::Battery(rustomium_renderer::system_info::battery())
                            }
                            // Headless DevTools has no capture UI.
                            PageRequest::Media { .. } => PageReply::Media(Err(
                                rustomium_media::capture::request::CaptureError::denied(),
                            )),
                            PageRequest::Devices { .. } => PageReply::Devices(Vec::new()),
                            PageRequest::Share { .. } => PageReply::Shared(false),
                            PageRequest::PickEntries(_) => PageReply::Entries(Err((
                                "AbortError".into(),
                                "The user aborted a request.".into(),
                            ))),
                            PageRequest::FsWrite { .. } => PageReply::Permission("denied".into()),
                            PageRequest::WebAuthn { op, .. } => PageReply::no_authenticator(&op),
                            PageRequest::StopCapture { .. }
                            | PageRequest::MediaSession(_)
                            | PageRequest::WakeLock { .. }
                            | PageRequest::Gamepads { .. }
                            | PageRequest::Geolocation { .. }
                            | PageRequest::PictureInPictureState(_)
                            | PageRequest::Speech(_)
                            | PageRequest::EyeDropperStop
                            | PageRequest::IdleWatch { .. }
                            | PageRequest::IdleStop { .. }
                            | PageRequest::GamepadEffect(_)
                            | PageRequest::WebAuthnCancel => continue,
                        };
                        tab.page_reply(id, reply);
                    }
                    _ => {}
                }
            }
        }
        for (tab, renderer, reading) in crate::geolocation::poll() {
            if let Some(t) = self.tabs.iter_mut().find(|t| t.id == tab) {
                t.position(renderer, reading);
            }
        }
        for (url, by) in opens {
            self.new_tab(&url, by);
        }
    }
}

impl Browser for Headless {
    fn tab_ids(&self) -> Vec<u64> {
        self.tabs.iter().map(|t| t.id).collect()
    }

    fn tab(&self, id: u64) -> Option<&Tab> {
        self.tabs.iter().find(|t| t.id == id)
    }

    fn tab_mut(&mut self, id: u64) -> Option<&mut Tab> {
        self.tabs.iter_mut().find(|t| t.id == id)
    }

    fn create_tab(&mut self, url: &str, _background: bool) -> Option<u64> {
        self.new_tab(url, None)
    }

    fn close_tab(&mut self, id: u64) -> bool {
        let Some(i) = self.tabs.iter().position(|t| t.id == id) else {
            return false;
        };
        let tab = self.tabs.remove(i);
        if tab.is_devtools_frontend() {
            self.frontends_closed.push(id);
        }
        tab.close();
        true
    }

    fn activate_tab(&mut self, id: u64) -> bool {
        self.tabs.iter().any(|t| t.id == id)
    }

    fn emulate_viewport(&mut self, id: u64, size: Option<(f32, f32, f32)>) -> bool {
        let default = self.viewport;
        let Some(tab) = self.tab_mut(id) else {
            return false;
        };
        let viewport = match size {
            Some((width, height, scale)) => Viewport {
                width,
                height,
                scale,
                dark: default.dark,
            }
            .sanitized(),
            None => default,
        };
        tab.resize(viewport);
        true
    }

    fn close_browser(&mut self) {
        self.closing = true;
    }

    fn net(&mut self) -> Option<NetClient> {
        if self.net.is_none() {
            match crate::process::launch_network(NetConfig::default()) {
                Ok(n) => self.net = Some(n),
                Err(e) => eprintln!("rustomium: cannot start the network service: {e}"),
            }
        }
        self.net.clone()
    }
}

/// Hands the developer tools tabs' news to the hub.
fn frontends(devtools: &mut super::DevTools, browser: &mut Headless) {
    for (page, inspected) in std::mem::take(&mut browser.frontends_opened) {
        devtools.attach_frontend(page, inspected);
    }
    for (page, message) in std::mem::take(&mut browser.devtools_inbox) {
        match message {
            Some(data) => devtools.frontend_message(page, data),
            None => devtools.frontend_reloaded(page),
        }
    }
    for page in std::mem::take(&mut browser.frontends_closed) {
        devtools.detach_frontend(browser, page);
    }
}

/// Runs the headless browser until a client calls `Browser.close` (or the
/// process is ended).
pub(crate) fn run(options: HeadlessOptions) -> ExitCode {
    // No window, so no compositor device: WebGL gets one of its own.
    crate::webgl::use_headless_device();
    let signal = Arc::new((Mutex::new(false), Condvar::new()));
    let wake = signal.clone();
    let waker: Waker = Arc::new(move || {
        let (flag, cv) = &*wake;
        *flag.lock().unwrap_or_else(PoisonError::into_inner) = true;
        cv.notify_one();
    });
    let mut devtools = match super::start(&options.devtools, waker.clone()) {
        Ok(d) => d,
        Err(e) => {
            eprintln!("rustomium: {e}");
            return ExitCode::FAILURE;
        }
    };
    let mut browser = Headless {
        tabs: Vec::new(),
        net: None,
        waker,
        renderer: options.renderer,
        viewport: Viewport {
            width: options.width as f32,
            height: options.height as f32,
            scale: options.scale,
            dark: options.dark,
        }
        .sanitized(),
        next_id: 0,
        closing: false,
        auto_devtools: options.auto_open_devtools,
        frontends_opened: Vec::new(),
        frontends_closed: Vec::new(),
        devtools_inbox: Vec::new(),
    };
    let url = options.url.as_deref().unwrap_or("about:blank");
    if browser.new_tab(url, None).is_none() {
        return ExitCode::FAILURE;
    }
    // The first target is listed before clients are told where to connect.
    frontends(&mut devtools, &mut browser);
    devtools.run(&mut browser);
    devtools.announce();
    while !browser.closing {
        browser.poll();
        frontends(&mut devtools, &mut browser);
        devtools.run(&mut browser);
        // Tools whose tab closed close too.
        for page in devtools.take_closed_frontends() {
            browser.close_tab(page);
            browser.frontends_closed.retain(|p| *p != page);
        }
        if devtools.closing() {
            break;
        }
        // Sleep until something happens or a liveness probe is due.
        let next_probe = browser.tabs.iter().filter_map(Tab::next_probe).min();
        let timeout = next_probe
            .map_or(Duration::from_secs(1), |t| {
                t.saturating_duration_since(Instant::now())
            })
            .clamp(Duration::from_millis(5), Duration::from_secs(1));
        let (flag, cv) = &*signal;
        let mut woken = flag.lock().unwrap_or_else(PoisonError::into_inner);
        if !*woken {
            woken = cv
                .wait_timeout(woken, timeout)
                .unwrap_or_else(PoisonError::into_inner)
                .0;
        }
        *woken = false;
    }
    // Let the last replies go out.
    std::thread::sleep(Duration::from_millis(100));
    for tab in browser.tabs.drain(..) {
        tab.close();
    }
    if let Some(net) = browser.net.take() {
        net.flush_http_cache(Duration::from_secs(2));
    }
    ExitCode::SUCCESS
}
