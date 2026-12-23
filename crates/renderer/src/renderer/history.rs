//! The renderer's side of the tab's session history: the browser keeps the
//! entries, a document's scripts change those it made (`History` and
//! `Navigation`, in the bindings' `prelude.js`) and see the others.

use rustomium_url::Url;

use super::Renderer;
use crate::protocol::{FromRenderer, HistoryStep, MAX_SESSION_DATA, SessionHistory};

impl SessionHistory {
    /// Whether the navigation may stay in the document when only the
    /// fragment differs: a reload loads the document again, and so does
    /// going back to an entry another document made.
    pub(super) fn may_stay(&self) -> bool {
        matches!(self.step, HistoryStep::Push | HistoryStep::Replace)
    }

    /// The history as the scripts of the new document at `url` get it (JSON,
    /// see `sessionFromSeed`): of other origins' entries only that they
    /// exist.
    pub(super) fn seed(&self, url: &Url) -> String {
        let origin = url.origin();
        let same = |u: &str| {
            Url::parse(u).is_ok_and(|u| {
                u.origin() == origin || u.without_fragment() == url.without_fragment()
            })
        };
        let entries: Vec<_> = self
            .entries
            .iter()
            .map(|e| {
                if same(&e.url) {
                    serde_json::json!({ "url": e.url, "doc": e.document, "data": e.data })
                } else {
                    serde_json::json!({ "url": "", "doc": e.document })
                }
            })
            .collect();
        let (step, index) = match self.step {
            HistoryStep::Push => ("push", None),
            HistoryStep::Replace => ("replace", None),
            HistoryStep::Reload => ("reload", None),
            HistoryStep::Traverse(i) => ("traverse", Some(i)),
        };
        serde_json::json!({
            "seed": true,
            "entries": entries,
            "active": self.active,
            "step": step,
            "index": index,
        })
        .to_string()
    }
}

impl Renderer {
    /// The browser's Back or Forward to entry `index` at `url`, one of this
    /// document's ([`crate::ToRenderer::Traverse`]).
    pub(super) fn traverse(&mut self, index: u32, url: String) {
        // Another page was being loaded: this one stays.
        if self.pending.is_some() {
            self.stop_loading();
        }
        let found = self
            .doc
            .as_mut()
            .and_then(|doc| {
                let found = doc.with_page(|p| p.traverse(index as usize, &url));
                doc.after_script();
                found
            })
            .unwrap_or(false);
        if found {
            self.process_outbox();
        } else {
            self.send(FromRenderer::TraverseFailed { index, url });
        }
    }

    /// The document went `delta` entries away, to `url`.
    pub(super) fn traversed(&mut self, url: String, delta: i32, restore_scroll: bool) {
        self.capture_credentials();
        if let Some(doc) = self.doc.as_mut()
            && let Ok(u) = Url::parse(&url)
        {
            doc.url = u;
        }
        self.send(FromRenderer::Traversed {
            url,
            delta,
            restore_scroll,
        });
    }

    /// What the document's scripts say of the current entry.
    pub(super) fn history_entry(&self, entry: String) {
        let entry = if entry.len() > MAX_SESSION_DATA {
            String::new()
        } else {
            entry
        };
        self.send(FromRenderer::HistoryEntry(entry));
    }
}
