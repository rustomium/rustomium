//! The back/forward cache: documents the tab left, kept as they were for
//! Back and Forward.
//!
//! The browser says with each navigation what the tab's history is
//! ([`SessionHistory`]), and which document made each entry. So the
//! renderer keeps and finds documents by itself: going back to an entry
//! whose document is kept shows it again instead of loading it, and the
//! browser hears of it with [`FromRenderer::Committed`] (`restored`).
//!
//! A kept document runs nothing. One that holds something others wait for,
//! or that goes on outside of it, is not kept (`rustomium_bindings::bfcache`).

use std::time::{Duration, Instant};

use rustomium_script::Page;
use rustomium_text::KeptWebFonts;
use rustomium_url::Url;

use super::{InputState, Renderer};
use crate::document::Document;
use crate::protocol::{FromRenderer, HistoryStep, NavigationId, SessionHistory};

/// Documents kept at most...
const MAX_KEPT: usize = 6;
/// ...for this long at most...
const MAX_AGE: Duration = Duration::from_secs(600);
/// ...and while the memory of the renderer's process stays below this.
const MAX_MEMORY: usize = 512 << 20;

fn enabled() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("RUSTOMIUM_BFCACHE").is_none_or(|v| v != "0"))
}

fn trace(what: &str, url: &Url, why: &str) {
    if std::env::var_os("RUSTOMIUM_TRACE_RENDERER").is_some() {
        eprintln!("rustomium-renderer: bfcache: {what} {}: {why}", url.href());
    }
}

/// What a history entry is known by: its document, URL and data.
type Entry = (u64, String, Option<String>);

fn entry(h: &SessionHistory, index: usize) -> Option<Entry> {
    let e = h.entries.get(index)?;
    Some((e.document, e.url.clone(), e.data.clone()))
}

struct Kept {
    /// The entry the document was left at.
    entry: Entry,
    doc: Document,
    fonts: KeptWebFonts,
    since: Instant,
    /// Its caches were given back.
    trimmed: bool,
}

/// The kept documents, the oldest first.
#[derive(Default)]
pub(super) struct Cache {
    kept: Vec<Kept>,
    /// Bumped by changes that kept documents did not see (the screen).
    pub(super) screen: u64,
    /// The document being left, as [`Renderer::leave`] decided to keep it.
    leaving: Option<Entry>,
    /// The documents the browser knows are kept.
    told: Vec<u64>,
    /// It waits to hear which are, even if they are the same.
    tell: bool,
    /// No document is shown until the next navigation, or until the frame
    /// is back.
    parked: bool,
}

impl Cache {
    /// Whether the document being left is kept.
    pub(super) fn keeps_leaving(&self) -> bool {
        self.leaving.is_some()
    }
}

impl Renderer {
    /// Whether the document can be kept: what stops it, else.
    fn cache_blocker(&mut self) -> Option<&'static str> {
        if !enabled() {
            return Some("turned off");
        }
        if self.devtools.attached() {
            return Some("DevTools");
        }
        if !self.media_state.is_empty() {
            return Some("media");
        }
        let doc = self.doc.as_mut()?;
        if !doc.cacheable {
            return Some("the response");
        }
        if !doc.loaded() {
            return Some("loading");
        }
        doc.with_page(Page::cache_blocker).flatten()
    }

    /// The document goes, for another in the tab's history `h`: it gets its
    /// last events, and [`Renderer::keep`] keeps it if it can come back.
    pub(super) fn leave(&mut self, h: Option<&SessionHistory>) {
        self.cache.leaving = None;
        let Some(url) = self.doc.as_ref().map(|d| d.url.clone()) else {
            self.unload();
            return;
        };
        let entry = h
            .filter(|h| matches!(h.step, HistoryStep::Push | HistoryStep::Traverse(_)))
            .and_then(|h| entry(h, h.active as usize))
            .filter(|e| e.1 == url.href());
        self.leave_as(entry, &url);
    }

    /// The document at `url` goes; it is kept as that of `entry`.
    fn leave_as(&mut self, entry: Option<Entry>, url: &Url) {
        let blocker = if entry.is_none() {
            Some("no history entry")
        } else {
            self.cache_blocker()
        };
        if let Some(why) = blocker {
            trace("not kept", url, why);
            self.unload();
            return;
        }
        self.leaving(Page::hide);
        self.leaving_state = Default::default();
        // (Its last events may have started something.)
        match self.cache_blocker() {
            Some(why) => trace("not kept", url, why),
            None => self.cache.leaving = entry,
        }
    }

    /// Whether the document being left is kept.
    pub(super) fn keeps(&self) -> bool {
        self.cache.leaving.is_some()
    }

    /// The document left goes, or is kept (see [`Renderer::leave`]).
    pub(super) fn keep(&mut self) {
        let entry = self.cache.leaving.take();
        self.cache.tell |= entry.is_some();
        let mut doc = self.doc.take();
        if entry.is_none()
            && let Some(old) = doc.take()
        {
            // (Freed when the next one shows.)
            self.retired = Some(old.engine.borrow_mut().retire());
        }
        let mut fonts = self.fonts.borrow_mut();
        if let (Some(entry), Some(doc)) = (entry, doc) {
            trace("kept", &doc.url, "");
            let fonts = fonts.keep_web_fonts();
            self.cache.kept.push(Kept {
                entry,
                doc,
                fonts,
                since: Instant::now(),
                trimmed: false,
            });
        } else {
            fonts.clear_web_fonts();
        }
    }

    /// The tab goes to another site ([`ToRenderer::Park`]).
    ///
    /// [`ToRenderer::Park`]: crate::protocol::ToRenderer::Park
    pub(super) fn park(&mut self, h: &SessionHistory) {
        self.navigation_starts();
        self.pending = None;
        self.session = None;
        self.new_generation();
        self.leave(Some(h));
        self.new_document_state();
        self.keep();
        self.forget_kept(h);
        self.stand_still();
    }

    /// Only kept documents are here now.
    fn stand_still(&mut self) {
        self.retired = None;
        for k in &mut self.cache.kept {
            if !std::mem::replace(&mut k.trimmed, true) {
                k.doc.trim_memory(true, true);
            }
        }
        rustomium_alloc::trim();
        self.cache.parked = true;
        self.cache.tell = true;
    }

    /// The page this is a frame of is kept ([`ToRenderer::Freeze`]).
    ///
    /// [`ToRenderer::Freeze`]: crate::protocol::ToRenderer::Freeze
    pub(super) fn freeze(&mut self) {
        if !self.is_frame() || self.cache.parked {
            return;
        }
        // (A document on its way would replace this one.)
        let entry = self.pending.is_none().then(|| (0, String::new(), None));
        self.navigation_starts();
        self.pending = None;
        self.new_generation();
        self.cache.leaving = None;
        if let Some(url) = self.doc.as_ref().map(|d| d.url.clone()) {
            self.leave_as(entry, &url);
        }
        self.new_document_state();
        self.keep();
        self.stand_still();
    }

    /// The page is back ([`ToRenderer::Thaw`]).
    ///
    /// [`ToRenderer::Thaw`]: crate::protocol::ToRenderer::Thaw
    pub(super) fn thaw(&mut self) {
        if !self.is_frame() || self.doc.is_some() {
            return;
        }
        if let Some(kept) = self.cache.kept.pop() {
            let generation = self.new_generation();
            self.bring_back(kept, generation, None);
            self.apply_frame_visibility();
            self.update();
        }
    }

    /// Forgets the kept document `document`.
    pub(super) fn forget_document(&mut self, document: u64) {
        self.retain_kept(|k| k.entry.0 != document);
    }

    /// Tells the browser which documents are kept.
    pub(super) fn report_kept(&mut self) {
        if self.doc.is_some() || self.pending.is_some() {
            self.cache.parked = false;
        }
        let kept = self.cache.kept.iter().map(|k| k.entry.0);
        if !self.cache.tell && self.cache.told.iter().copied().eq(kept.clone()) {
            return;
        }
        let documents: Vec<u64> = kept.collect();
        self.cache.told.clone_from(&documents);
        self.cache.tell = false;
        self.send(FromRenderer::Kept {
            documents,
            parked: self.cache.parked,
        });
    }

    /// Goes back or forward to a kept document, if the navigation `id` to
    /// `url` is one.
    pub(super) fn restore(&mut self, id: NavigationId, url: &Url) -> bool {
        let Some(h) = &self.session else { return false };
        let HistoryStep::Traverse(index) = h.step else {
            return false;
        };
        let wanted = entry(h, index as usize).filter(|e| e.1 == url.href());
        let Some(at) = self
            .cache
            .kept
            .iter()
            .position(|k| Some(&k.entry) == wanted.as_ref() && k.since.elapsed() < MAX_AGE)
        else {
            return false;
        };
        if self.devtools.attached() {
            self.drop_kept(0);
            return false;
        }
        let h = self.session.take().expect("checked");
        self.navigation_starts();
        self.pending = None;
        let generation = self.new_generation();
        let kept = self.cache.kept.remove(at);
        self.leave(Some(&h));
        self.send(FromRenderer::Committed {
            id,
            url: kept.doc.url.href(),
            error: false,
            same_document: false,
            restored: true,
            keeps: self.keeps(),
        });
        self.new_document_state();
        self.keep();
        self.bring_back(kept, generation, Some((id, &h)));
        self.forget_kept(&h);
        self.update();
        true
    }

    /// Shows the document `kept` again; `tab`: the navigation to it, in
    /// that history (`None`: a frame's).
    fn bring_back(
        &mut self,
        kept: Kept,
        generation: u64,
        tab: Option<(NavigationId, &SessionHistory)>,
    ) {
        let Kept {
            mut doc,
            fonts,
            since,
            ..
        } = kept;
        self.fonts.borrow_mut().restore_web_fonts(fonts);
        doc.loads = generation;
        doc.next_render_at = Instant::now();
        doc.dirty = true;
        if let Some((id, _)) = tab {
            doc.navigation = id;
            // The load is reported again, once the first frame is out.
            doc.interactive_sent = false;
            doc.complete_sent = false;
        }
        doc.settled_sent = false;
        {
            let mut engine = doc.engine.borrow_mut();
            if engine.viewport != self.viewport {
                engine.viewport = self.viewport;
                self.input.resized = true;
            }
            if doc.screen_seen != self.cache.screen {
                engine.invalidate_style();
                self.input.screen_resized = true;
            }
        }
        doc.screen_seen = self.cache.screen;
        let (away, hidden) = (since.elapsed().as_secs_f64() * 1000.0, self.hidden);
        let seed = tab.map(|(_, h)| h.seed(&doc.url));
        trace("restored", &doc.url, "");
        self.doc = Some(doc);
        if let Some(doc) = self.doc.as_mut() {
            let url = doc.url.href();
            doc.with_page(|p| {
                crate::workers::page_restored(p, generation, &url);
                p.show(away, hidden, seed.as_deref());
            });
            doc.after_script();
        }
        self.update_element_state();
    }

    /// The tab's history was `h` and its last step is done: documents of
    /// entries that are gone go too, and those above the limits.
    pub(super) fn forget_kept(&mut self, h: &SessionHistory) {
        let left = match h.step {
            HistoryStep::Push => h.active as usize + 1,
            _ => h.entries.len(),
        };
        let entries = &h.entries[..left.min(h.entries.len())];
        self.retain_kept(|k| entries.iter().any(|e| e.document == k.entry.0));
        self.drop_kept(MAX_KEPT);
        self.limit_kept_memory();
    }

    fn retain_kept(&mut self, keep: impl Fn(&Kept) -> bool) {
        let mut fonts = self.fonts.borrow_mut();
        for k in std::mem::take(&mut self.cache.kept) {
            if keep(&k) {
                self.cache.kept.push(k);
            } else {
                trace("dropped", &k.doc.url, "");
                drop(k.doc);
                fonts.drop_web_fonts(k.fonts);
            }
        }
    }

    /// Keeps the `max` documents left last.
    pub(super) fn drop_kept(&mut self, max: usize) {
        let extra = self.cache.kept.len().saturating_sub(max);
        if extra == 0 {
            return;
        }
        let last = self.cache.kept[extra - 1].since;
        self.retain_kept(|k| k.since > last);
    }

    /// When the oldest kept document has been kept long enough.
    pub(super) fn kept_deadline(&self) -> Option<Instant> {
        self.cache.kept.first().map(|k| k.since + MAX_AGE)
    }

    /// Drops the documents kept for too long.
    pub(super) fn expire_kept(&mut self) {
        if self.kept_deadline().is_some_and(|t| t <= Instant::now()) {
            self.retain_kept(|k| k.since.elapsed() < MAX_AGE);
        }
    }

    /// The renderer gives back memory (`full`: the page came to rest):
    /// kept documents give back what they can rebuild, and go if that is
    /// not enough.
    pub(super) fn trim_kept(&mut self, full: bool) {
        if !full || self.cache.kept.is_empty() {
            return;
        }
        if self.hidden {
            self.drop_kept(1);
        }
        for k in &mut self.cache.kept {
            if !std::mem::replace(&mut k.trimmed, true) {
                k.doc.trim_memory(true, true);
            }
        }
        self.limit_kept_memory();
    }

    fn limit_kept_memory(&mut self) {
        // (Renderers that are threads share one heap.)
        if !self.out.is_out_of_process() {
            return;
        }
        while !self.cache.kept.is_empty() {
            let a = rustomium_alloc::stats();
            if a.in_use.iter().sum::<usize>() + a.huge_live <= MAX_MEMORY {
                break;
            }
            self.drop_kept(self.cache.kept.len() - 1);
        }
    }

    /// The screen is now `info`: whether that is new.
    pub(super) fn screen_changed(&mut self, info: crate::protocol::ScreenInfo) -> bool {
        let changed = crate::view::set_screen(info.sanitized());
        self.cache.screen += u64::from(changed);
        changed
    }

    /// The state of the renderer that belongs to the document shown.
    pub(super) fn new_document_state(&mut self) {
        self.last_title = None;
        self.last_favicon = None;
        if self.hover.take().is_some() {
            self.send(FromRenderer::Hover(None));
        }
        self.input = InputState::default();
        self.features_new_document();
        self.trim_at = None;
        self.trim_full = false;
        self.trim_epoch = None;
        self.images_released = false;
        self.discovered = None;
        self.user_snap = None;
        // Media players belong to the previous document.
        self.media_new_document();
    }
}
