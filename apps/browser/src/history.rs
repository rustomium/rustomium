//! A tab's session history (back/forward list).
//!
//! The browser keeps the list; the documents change it through the
//! renderer's messages (`history.pushState`, fragments) and get it when they
//! are loaded ([`History::for_navigation`]).

use rustomium_net::SiteLock;
use rustomium_renderer::protocol::{
    HistoryStep, MAX_SESSION_ENTRIES, SessionEntry, SessionHistory,
};

/// One history entry.
#[derive(Debug, Clone, Default, PartialEq)]
pub(crate) struct Entry {
    /// The committed URL.
    pub(crate) url: String,
    /// The last known title.
    pub(crate) title: String,
    /// The vertical scroll offset when the entry was left.
    pub(crate) scroll_y: f32,
    /// The document that made it: going from one of its entries to another
    /// loads nothing.
    pub(crate) document: u64,
    /// What that document said of it (its state and so on), for the
    /// documents loaded later. Not saved with the session.
    pub(crate) data: Option<String>,
    /// Who started the navigation to it: loading it again says the same.
    pub(crate) initiator: rustomium_net::Initiator,
}

impl Entry {
    /// An entry at `url`, untitled and unscrolled.
    pub(crate) fn new(url: &str) -> Entry {
        Entry {
            url: url.to_owned(),
            ..Entry::default()
        }
    }
}

/// Most entries kept per tab.
const MAX_ENTRIES: usize = MAX_SESSION_ENTRIES;
/// Most bytes of [`Entry::data`] kept per tab.
const MAX_DATA: usize = 16 * 1024 * 1024;

/// Back/forward list with a current index.
#[derive(Debug, Default, Clone)]
pub(crate) struct History {
    entries: Vec<Entry>,
    index: Option<usize>,
    /// The last number given to a document.
    documents: u64,
}

impl History {
    /// The current entry.
    pub(crate) fn current(&self) -> Option<&Entry> {
        self.entries.get(self.index?)
    }

    /// The current entry, mutably.
    pub(crate) fn current_mut(&mut self) -> Option<&mut Entry> {
        self.entries.get_mut(self.index?)
    }

    /// The current index.
    pub(crate) fn index(&self) -> Option<usize> {
        self.index
    }

    /// The entry at `index`.
    pub(crate) fn get(&self, index: usize) -> Option<&Entry> {
        self.entries.get(index)
    }

    /// All entries (session saving).
    pub(crate) fn entries(&self) -> &[Entry] {
        &self.entries
    }

    /// Replaces the list (session restore); `current` is clamped.
    pub(crate) fn restore(&mut self, mut entries: Vec<Entry>, current: usize) {
        if entries.len() > MAX_ENTRIES {
            entries.drain(..entries.len() - MAX_ENTRIES);
        }
        // None of their documents is there any more.
        for e in &mut entries {
            e.document = self.new_document();
            e.data = None;
        }
        self.index = (!entries.is_empty()).then(|| current.min(entries.len() - 1));
        self.entries = entries;
    }

    fn new_document(&mut self) -> u64 {
        self.documents += 1;
        self.documents
    }

    /// Adds an entry for a new document after the current one, dropping the
    /// forward entries.
    pub(crate) fn push(&mut self, url: &str) {
        let document = self.new_document();
        self.push_entry(url, document);
    }

    /// Adds an entry of the current document (`history.pushState`, a
    /// fragment), which is scrolled to `scroll_y`.
    pub(crate) fn push_same_document(&mut self, url: &str, scroll_y: f32) {
        let document = match self.current_mut() {
            Some(e) => {
                e.scroll_y = scroll_y;
                e.document
            }
            None => self.new_document(),
        };
        self.push_entry(url, document);
    }

    fn push_entry(&mut self, url: &str, document: u64) {
        let keep = self.index.map_or(0, |i| i + 1);
        self.entries.truncate(keep);
        self.entries.push(Entry {
            document,
            ..Entry::new(url)
        });
        if self.entries.len() > MAX_ENTRIES {
            self.entries.remove(0);
        }
        self.index = Some(self.entries.len() - 1);
    }

    /// Makes `index` current (after a back/forward navigation or a reload
    /// committed) and updates its URL. The new document takes the place of
    /// the one that made the entry, in its other entries too.
    pub(crate) fn go_to(&mut self, index: usize, url: &str) {
        let Some(old) = self.entries.get(index).map(|e| e.document) else {
            return;
        };
        let document = self.new_document();
        for e in self.entries.iter_mut().filter(|e| e.document == old) {
            e.document = document;
        }
        let e = &mut self.entries[index];
        if !crate::tab::same_origin(&e.url, url) {
            e.data = None;
        }
        e.url = url.to_owned();
        self.index = Some(index);
    }

    /// A new document at `url` takes the current entry's place.
    pub(crate) fn replace(&mut self, url: &str) {
        let document = self.new_document();
        match self.current_mut() {
            Some(e) => {
                e.url = url.to_owned();
                e.document = document;
                e.data = None;
            }
            None => self.push(url),
        }
    }

    /// The current document, scrolled to `scroll_y`, went to its entry
    /// `index`, now at `url`.
    pub(crate) fn traversed(&mut self, index: usize, url: &str, scroll_y: f32) {
        if !self.same_document(index) {
            return;
        }
        if let Some(e) = self.current_mut() {
            e.scroll_y = scroll_y;
        }
        self.entries[index].url = url.to_owned();
        self.index = Some(index);
    }

    /// The document of entry `index` is back, at that entry.
    pub(crate) fn restored(&mut self, index: usize) {
        if index < self.entries.len() {
            self.index = Some(index);
        }
    }

    /// Whether the current document made entry `index`.
    pub(crate) fn same_document(&self, index: usize) -> bool {
        match (self.current(), self.entries.get(index)) {
            (Some(a), Some(b)) => a.document == b.document,
            _ => false,
        }
    }

    /// Keeps what the current document says of its entry (empty: nothing).
    /// The entries furthest from it give way when that is too much.
    pub(crate) fn set_data(&mut self, data: String) {
        let Some(current) = self.index else { return };
        self.entries[current].data = (!data.is_empty()).then_some(data);
        let len = |e: &Entry| e.data.as_ref().map_or(0, String::len);
        let mut total: usize = self.entries.iter().map(len).sum();
        while total > MAX_DATA {
            let Some(furthest) = (0..self.entries.len())
                .filter(|&i| i != current && self.entries[i].data.is_some())
                .max_by_key(|&i| i.abs_diff(current))
            else {
                return;
            };
            total -= len(&self.entries[furthest]);
            self.entries[furthest].data = None;
        }
    }

    /// The list for the document a navigation to `url` loads. Of other
    /// sites' entries it only learns that they exist.
    pub(crate) fn for_navigation(&self, url: &str, step: HistoryStep) -> SessionHistory {
        let site = SiteLock::for_url_str(url);
        let entries = self.entries.iter().map(|e| {
            if SiteLock::for_url_str(&e.url) == site {
                SessionEntry {
                    url: e.url.clone(),
                    document: e.document,
                    data: e.data.clone(),
                }
            } else {
                SessionEntry {
                    document: e.document,
                    ..SessionEntry::default()
                }
            }
        });
        SessionHistory {
            entries: entries.collect(),
            active: self.index.unwrap_or(0) as u32,
            step,
        }
    }

    /// The index one step back, if any.
    pub(crate) fn back_index(&self) -> Option<usize> {
        self.index.and_then(|i| i.checked_sub(1))
    }

    /// The index one step forward, if any.
    pub(crate) fn forward_index(&self) -> Option<usize> {
        self.index
            .map(|i| i + 1)
            .filter(|&i| i < self.entries.len())
    }

    /// Whether back is possible.
    pub(crate) fn can_go_back(&self) -> bool {
        self.back_index().is_some()
    }

    /// Whether forward is possible.
    pub(crate) fn can_go_forward(&self) -> bool {
        self.forward_index().is_some()
    }

    /// Number of entries.
    pub(crate) fn len(&self) -> usize {
        self.entries.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn push_back_forward() {
        let mut h = History::default();
        assert!(h.current().is_none());
        assert!(!h.can_go_back() && !h.can_go_forward());
        h.push("a");
        h.push("b");
        h.push("c");
        assert_eq!(h.current().map(|e| e.url.as_str()), Some("c"));
        assert_eq!(h.back_index(), Some(1));
        h.go_to(1, "b2");
        assert_eq!(h.current().map(|e| e.url.as_str()), Some("b2"));
        assert!(h.can_go_back() && h.can_go_forward());
        assert_eq!(h.forward_index(), Some(2));
        // A new navigation drops the forward entries.
        h.push("d");
        assert_eq!(h.len(), 3);
        assert!(!h.can_go_forward());
        assert_eq!(h.get(2).map(|e| e.url.as_str()), Some("d"));
        h.go_to(0, "a");
        h.go_to(99, "nope");
        assert_eq!(h.index(), Some(0));
        assert!(!h.can_go_back());
    }

    /// Entries of one document stay together: made by it, and when it is
    /// loaded again for any of them.
    #[test]
    fn documents() {
        let mut h = History::default();
        h.push("https://a.test/");
        h.push_same_document("https://a.test/1", 7.0);
        h.push("https://a.test/other");
        assert_eq!(h.get(0).map(|e| e.scroll_y), Some(7.0));
        assert!(!h.same_document(0) && !h.same_document(1));
        h.go_to(1, "https://a.test/1");
        assert!(h.same_document(0) && h.same_document(1) && !h.same_document(2));
        h.traversed(2, "https://a.test/other", 0.0);
        assert_eq!(h.index(), Some(1), "another document's entry");
        h.traversed(0, "https://a.test/", 3.0);
        assert_eq!(h.index(), Some(0));
        assert_eq!(h.get(1).map(|e| e.scroll_y), Some(3.0));
        h.replace("https://a.test/new");
        assert!(!h.same_document(1));
    }

    /// A document gets the state of its site's entries, nothing of others'.
    #[test]
    fn other_sites_entries_are_blank() {
        let mut h = History::default();
        h.push("https://a.test/");
        h.set_data("{\"state\":1}".into());
        h.push("https://b.test/");
        h.set_data("{\"state\":2}".into());
        let s = h.for_navigation("https://a.test/", HistoryStep::Traverse(0));
        assert_eq!(s.entries[0].url, "https://a.test/");
        assert_eq!(s.entries[0].data.as_deref(), Some("{\"state\":1}"));
        assert_eq!((s.entries[1].url.as_str(), &s.entries[1].data), ("", &None));
        assert_eq!(s.active, 1);
        // A redirect to another origin does not take the state there.
        h.go_to(0, "https://b.test/moved");
        let s = h.for_navigation("https://b.test/", HistoryStep::Push);
        assert_eq!(s.entries[0].data, None);
    }

    #[test]
    fn state_is_bounded() {
        let mut h = History::default();
        for i in 0..10 {
            h.push(&i.to_string());
            h.set_data("x".repeat(MAX_DATA / 5));
        }
        let kept: Vec<bool> = h.entries().iter().map(|e| e.data.is_some()).collect();
        assert_eq!(kept.iter().filter(|k| **k).count(), 5);
        assert!(kept[9] && !kept[0]);
    }

    #[test]
    fn bounded() {
        let mut h = History::default();
        for i in 0..150 {
            h.push(&i.to_string());
        }
        assert_eq!(h.len(), MAX_ENTRIES);
        assert_eq!(h.current().map(|e| e.url.as_str()), Some("149"));
        assert_eq!(h.get(0).map(|e| e.url.as_str()), Some("100"));
    }
}
