//! `--headless --remote-debugging-port=<port>`: the browser without
//! windows, driven only through the DevTools protocol (Puppeteer-style
//! clients, tests). Tabs are ordinary [`Tab`]s (renderer processes,
//! sandbox, site isolation, the network service); their pages count as
//! visible and render frames, which `Page.captureScreenshot` rasterizes
//! on the CPU. Nothing asks the user: file choosers are canceled and
//! permissions denied.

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
}

struct Headless {
    tabs: Vec<Tab>,
    net: Option<NetClient>,
    waker: Waker,
    renderer: RendererOptions,
    viewport: Viewport,
    next_id: u64,
    closing: bool,
}

impl Headless {
    fn new_tab(&mut self, url: &str) -> Option<u64> {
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
        tab.navigate(url, NavAction::Push, 0.0);
        self.tabs.push(tab);
        Some(id)
    }

    /// Reads the renderers' messages and acts on what needs the browser.
    fn poll(&mut self) {
        let mut opens = Vec::new();
        for tab in &mut self.tabs {
            for update in tab.poll() {
                match update {
                    TabUpdate::Open(url, Disposition::CurrentTab)
                    | TabUpdate::Navigate(url, false) => {
                        let scroll = tab.scroll().1;
                        tab.navigate(&url, NavAction::Push, scroll);
                    }
                    TabUpdate::Navigate(url, true) => {
                        let scroll = tab.scroll().1;
                        tab.navigate(&url, NavAction::Replace, scroll);
                    }
                    TabUpdate::Open(url, _) => opens.push(url),
                    TabUpdate::Reload => {
                        let scroll = tab.scroll().1;
                        tab.reload(scroll);
                    }
                    TabUpdate::HistoryGo(delta) => {
                        let scroll = tab.scroll().1;
                        tab.go(delta, scroll);
                    }
                    TabUpdate::ScrollTo(x, y) => tab.scrolled(x, y),
                    TabUpdate::ReadClipboard(id) => tab.clipboard_text(id, None),
                    TabUpdate::PageRequest(id, request, _) if id != 0 => {
                        let reply = match request {
                            PageRequest::ChooseFiles { .. } => PageReply::Files(Vec::new()),
                            PageRequest::Permission { .. } => {
                                PageReply::Permission("denied".into())
                            }
                            PageRequest::Fullscreen { .. } => PageReply::Fullscreen(false),
                            PageRequest::Print | PageRequest::Notification { .. } => {
                                PageReply::Done
                            }
                        };
                        tab.page_reply(id, reply);
                    }
                    _ => {}
                }
            }
        }
        for url in opens {
            self.new_tab(&url);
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
        self.new_tab(url)
    }

    fn close_tab(&mut self, id: u64) -> bool {
        let Some(i) = self.tabs.iter().position(|t| t.id == id) else {
            return false;
        };
        self.tabs.remove(i).close();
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

/// Runs the headless browser until a client calls `Browser.close` (or the
/// process is ended).
pub(crate) fn run(options: HeadlessOptions) -> ExitCode {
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
    };
    let url = options.url.as_deref().unwrap_or("about:blank");
    if browser.new_tab(url).is_none() {
        return ExitCode::FAILURE;
    }
    // The first target is listed before clients are told where to connect.
    devtools.run(&mut browser);
    devtools.announce();
    while !browser.closing {
        browser.poll();
        devtools.run(&mut browser);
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
