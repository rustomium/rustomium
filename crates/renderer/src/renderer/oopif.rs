//! Out-of-process iframes in the renderer (docs/design-oopif.md, D-26).
//!
//! Two roles, possibly at once:
//!
//! - **Embedder.** After [`ToRenderer::FrameSetup`], cross-site frames of
//!   this renderer's documents go to other processes: the script side
//!   (`rustomium_bindings::oopif`) queues requests ([`OopifOut`]) that are
//!   sent here after each task, and the frame paints a placeholder.
//! - **Frame.** With a [`ToRenderer::FrameContext`], this renderer's
//!   document is a frame of a document in another process: its windows
//!   see their parent and top as remote proxies, its background is
//!   transparent, unused wheel input goes back to the browser, and
//!   `X-Frame-Options` is checked against the top-level origin.

use rustomium_bindings::oopif::{self as bind, FrameElement, OopifOut};

use super::Renderer;
use crate::protocol::{CrossMessage, FrameContext, FromRenderer, ReplicatedFrame, ToRenderer};

/// What the browser told this renderer about out-of-process iframes.
#[derive(Debug, Default, Clone)]
pub(crate) struct OopifState {
    /// The first window id of this renderer's range (`None`: OOPIF off).
    pub(crate) id_base: Option<u64>,
    /// This renderer runs a frame of a document in another process.
    pub(crate) context: Option<FrameContext>,
    /// The tab's out-of-process frames.
    pub(crate) tree: Vec<ReplicatedFrame>,
    /// The visible part of this frame (see [`ToRenderer::FrameVisibility`];
    /// `None`: not reported yet): IntersectionObserver's implicit root for
    /// this frame's document.
    pub(crate) visibility: Option<Option<[f32; 4]>>,
}

/// What a new page needs (see `Document::new`).
#[derive(Debug, Clone)]
pub(crate) struct PageOopif {
    pub(crate) id_base: u64,
    pub(crate) site: Option<String>,
    pub(crate) context: Option<FrameContext>,
    pub(crate) tree: Vec<ReplicatedFrame>,
}

fn bind_context(c: &FrameContext) -> bind::FrameContext {
    bind::FrameContext {
        window: c.window,
        parent: c.parent,
        top: c.top,
        name: c.name.clone(),
        sandbox: c.sandbox.clone(),
        allow: c.allow.clone(),
        top_origin: c.top_origin.clone(),
        ancestors: c.ancestors.clone(),
    }
}

fn bind_tree(tree: &[ReplicatedFrame]) -> Vec<bind::ReplicatedFrame> {
    tree.iter()
        .map(|f| bind::ReplicatedFrame {
            window: f.window,
            parent: f.parent,
            name: f.name.clone(),
            origin: f.origin.clone(),
        })
        .collect()
}

/// Sets up a new page of a renderer with OOPIF on (before its scripts run).
pub(crate) fn setup_page(page: &mut rustomium_script::Page, o: &PageOopif) {
    page.with_vm(|vm| {
        let env = rustomium_bindings::state::env(vm);
        bind::enable(&env, o.id_base, o.site.clone());
        if let Some(c) = &o.context {
            bind::set_context(vm, bind_context(c));
        }
        bind::set_tree(&env, bind_tree(&o.tree));
    });
}

/// Whether a frame's `sandbox` attribute keeps its scripts from running.
pub(crate) fn sandbox_blocks_scripts(c: &FrameContext) -> bool {
    sandbox_stops_scripts(c.sandbox.as_deref())
}

/// The same for a sandbox with these flags (`None`: no sandbox).
pub(crate) fn sandbox_stops_scripts(flags: Option<&str>) -> bool {
    let s = rustomium_bindings::state::Sandbox::parse(flags);
    s.active && !s.allows_scripts()
}

/// Whether a frame at `c` with a document from `url` were mixed content:
/// one of the pages it is in came over HTTPS, and it did not.
pub(crate) fn is_mixed(c: &FrameContext, url: &rustomium_url::Url) -> bool {
    url.scheme() == "http"
        && !rustomium_integrity::policy::trustworthy(url)
        && c.ancestors.iter().any(|a| a.starts_with("https:"))
}

impl Renderer {
    /// What a new page of this renderer needs for OOPIF.
    pub(crate) fn page_oopif(&self) -> Option<PageOopif> {
        let id_base = self.oopif.id_base?;
        let site = match self.resources.net.site_lock() {
            Some(rustomium_net::SiteLock::Site(s)) => Some(s.clone()),
            _ => None,
        };
        Some(PageOopif {
            id_base,
            site,
            context: self.oopif.context.clone(),
            tree: self.oopif.tree.clone(),
        })
    }

    /// Whether this renderer runs an out-of-process iframe.
    pub(crate) fn is_frame(&self) -> bool {
        self.oopif.context.is_some()
    }

    /// The element whose attributes this renderer's first document is
    /// loaded for, while there is none.
    fn loads_for(&self) -> Option<FrameElement> {
        let context = self.oopif.context.as_ref()?;
        self.doc.is_none().then_some(context.element)
    }

    /// Whether an answer that is an error, or none at all, is no document:
    /// an `<object>` has its own.
    pub(crate) fn has_fallback(&self) -> bool {
        self.loads_for() == Some(FrameElement::Object)
    }

    /// Whether the answer to a navigation may be downloaded: not one that
    /// an `<object>` or `<embed>` is to show, or in a sandbox without
    /// `allow-downloads`.
    pub(crate) fn may_download(&mut self) -> bool {
        if !self.is_frame() {
            return true;
        }
        if self.loads_for().is_some_and(|e| e != FrameElement::Frame) {
            return false;
        }
        let sandbox = self
            .oopif
            .context
            .as_ref()
            .and_then(|c| c.sandbox.as_deref());
        rustomium_bindings::state::Sandbox::parse(sandbox).allows_downloads()
            && self.doc.as_mut().is_none_or(|d| d.may_download(None))
    }

    /// Handles the OOPIF messages of the browser; returns the message if it
    /// is another one.
    pub(crate) fn oopif_message(&mut self, msg: ToRenderer) -> Option<ToRenderer> {
        match msg {
            ToRenderer::FrameSetup { id_base } => {
                self.oopif.id_base = Some(id_base);
            }
            ToRenderer::FrameContext(c) => {
                self.oopif.context = Some(c.clone());
                if let Some(doc) = self.doc.as_mut() {
                    doc.with_page(|p| p.with_vm(|vm| bind::set_context(vm, bind_context(&c))));
                }
            }
            ToRenderer::FrameTree(tree) => {
                let t = bind_tree(&tree);
                self.oopif.tree = tree;
                if let Some(doc) = self.doc.as_mut() {
                    doc.with_page(|p| bind::set_tree(p.env(), t));
                }
            }
            ToRenderer::FrameMessage(m) => {
                let m = bind::CrossMessage {
                    target: m.target,
                    source: m.source,
                    source_origin: m.source_origin,
                    target_origin: m.target_origin,
                    payload: m.payload,
                    links: m.links,
                };
                self.oopif_task(move |vm| bind::deliver(vm, m));
            }
            ToRenderer::RemoteFrameLoaded { frame } => {
                self.oopif_task(move |vm| bind::remote_loaded(vm, frame));
            }
            ToRenderer::RemoteFrameBusy { frame, asked, busy } => {
                self.oopif_task(move |vm| bind::remote_busy(vm, frame, asked, busy));
            }
            ToRenderer::RemoteFrameEmpty { frame } => {
                self.oopif_task(move |vm| bind::remote_empty(vm, frame));
            }
            ToRenderer::RemoteFrameRefused { frame, submission } => {
                self.oopif_task(move |vm| bind::remote_refused(vm, frame, submission));
            }
            ToRenderer::FrameNavigateLocal {
                frame,
                url,
                submission,
            } => {
                self.oopif_task(move |vm| bind::navigate_local(vm, frame, &url, submission));
            }
            ToRenderer::FrameVisibility { intersection } => {
                self.oopif.visibility = Some(intersection);
                self.apply_frame_visibility();
            }
            other => return Some(other),
        }
        None
    }

    /// Hands the frame's visible part to the document's engine (a new
    /// document gets it too) and lets intersection observers run.
    pub(crate) fn apply_frame_visibility(&mut self) {
        if self.oopif.context.is_none() {
            return;
        }
        // Until the browser placed the frame, nothing of it shows.
        let v = self.oopif.visibility.unwrap_or(None);
        let Some(doc) = self.doc.as_mut() else {
            return;
        };
        let rect = v.map(|[x, y, w, h]| rustomium_layout::Rect::new(x, y, w, h));
        let changed = {
            let mut engine = doc.engine.borrow_mut();
            let changed = engine.frame_visibility != Some(rect);
            engine.frame_visibility = Some(rect);
            changed
        };
        if changed {
            doc.with_page(|p| p.set_observations_due());
        }
    }

    /// Runs an OOPIF event in the page, then sends what it queued.
    fn oopif_task(&mut self, f: impl FnOnce(&mut rustomium_script::Vm)) {
        let Some(doc) = self.doc.as_mut() else {
            return;
        };
        doc.with_page(|p| p.oopif_task(f));
        doc.after_script();
        self.process_outbox();
    }

    /// Sends the page's OOPIF requests to the browser.
    pub(crate) fn send_oopif(&mut self) {
        let Some(doc) = self.doc.as_ref() else {
            return;
        };
        for out in doc.oopif_out() {
            self.send(match out {
                OopifOut::CreateFrame {
                    frame,
                    element,
                    parent,
                    url,
                    name,
                    sandbox,
                    allow,
                    ancestors,
                    csp,
                    submission,
                } => FromRenderer::CreateRemoteFrame {
                    frame,
                    element,
                    parent,
                    url,
                    name,
                    sandbox,
                    allow,
                    ancestors,
                    csp,
                    submission,
                },
                OopifOut::Navigate {
                    target,
                    url,
                    replace,
                    submission,
                } => FromRenderer::NavigateWindow {
                    target,
                    url,
                    replace,
                    submission,
                },
                OopifOut::Detach { frame } => FromRenderer::RemoteFrameDetached { frame },
                OopifOut::Post(m) => FromRenderer::FrameMessage(CrossMessage {
                    target: m.target,
                    source: m.source,
                    // A frame of another site that stays in this process
                    // (beyond the limit of frame processes) is opaque to
                    // the others, as in its requests: the browser ends a
                    // renderer that claims an origin outside its lock.
                    source_origin: match self.resources.net.site_lock() {
                        Some(lock) if !lock.allows_origin(&m.source_origin) => "null".into(),
                        _ => m.source_origin,
                    },
                    target_origin: m.target_origin,
                    payload: m.payload,
                    links: m.links,
                }),
            });
        }
    }

    /// A link or form of a frame renderer targets `_top` or `_parent`:
    /// that window is in another process. Returns whether it was sent.
    pub(crate) fn navigate_ancestor(&mut self, target: &str, url: &str) -> bool {
        let Some(c) = &self.oopif.context else {
            return false;
        };
        let window = match target.to_ascii_lowercase().as_str() {
            "_top" => c.top,
            "_parent" => c.parent,
            _ => return false,
        };
        // A link the user activated: transient activation; the sandbox
        // may still forbid it (D-26/Q4).
        if window == c.top && !bind::top_navigation_allowed(c.sandbox.as_deref(), true, true) {
            let message = bind::top_navigation_blocked_message(
                &c.top_origin,
                &self.doc.as_ref().map(|d| d.url.href()).unwrap_or_default(),
            );
            if let Some(doc) = self.doc.as_mut() {
                doc.with_page(|p| {
                    p.with_vm(|vm| {
                        rustomium_bindings::dom::window::console_message(vm, "error", &message)
                    })
                });
            }
            return true;
        }
        self.send(FromRenderer::NavigateWindow {
            target: window,
            url: url.to_owned(),
            replace: false,
            submission: None,
        });
        true
    }
}
