//! Session history of a web view.

use std::sync::Arc;

/// One history entry.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Entry {
    pub(crate) url: String,
    /// The markup of a [`crate::WebView::load_html`] document (reloading
    /// or going back to the entry loads it again).
    pub(crate) html: Option<Arc<str>>,
    pub(crate) scroll_y: f32,
}

/// Entries and the current position.
#[derive(Debug, Default)]
pub(crate) struct History {
    entries: Vec<Entry>,
    index: Option<usize>,
}

/// Most entries kept (the oldest are dropped).
const MAX_ENTRIES: usize = 100;

impl History {
    /// Adds an entry after the current one, dropping forward entries.
    pub(crate) fn push(&mut self, entry: Entry) {
        let keep = self.index.map_or(0, |i| i + 1);
        self.entries.truncate(keep);
        self.entries.push(entry);
        if self.entries.len() > MAX_ENTRIES {
            self.entries.remove(0);
        }
        self.index = Some(self.entries.len() - 1);
    }

    pub(crate) fn current(&self) -> Option<&Entry> {
        self.entries.get(self.index?)
    }

    pub(crate) fn current_mut(&mut self) -> Option<&mut Entry> {
        self.entries.get_mut(self.index?)
    }

    pub(crate) fn get(&self, i: usize) -> Option<&Entry> {
        self.entries.get(i)
    }

    /// Makes entry `i` current with its final URL.
    pub(crate) fn go_to(&mut self, i: usize, url: &str) {
        if let Some(e) = self.entries.get_mut(i) {
            e.url = url.to_owned();
            self.index = Some(i);
        }
    }

    /// The entry `delta` steps from the current one, if it exists.
    pub(crate) fn offset(&self, delta: i32) -> Option<usize> {
        let target = self.index? as i64 + i64::from(delta);
        (delta != 0 && target >= 0 && (target as usize) < self.entries.len())
            .then_some(target as usize)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn e(url: &str) -> Entry {
        Entry {
            url: url.into(),
            html: None,
            scroll_y: 0.0,
        }
    }

    #[test]
    fn push_truncates_forward_entries() {
        let mut h = History::default();
        assert_eq!(h.offset(-1), None);
        h.push(e("a"));
        h.push(e("b"));
        h.push(e("c"));
        assert_eq!(h.offset(-2), Some(0));
        h.go_to(0, "a2");
        assert_eq!(h.current().map(|e| e.url.as_str()), Some("a2"));
        assert_eq!(h.offset(1), Some(1));
        h.push(e("d"));
        assert_eq!(h.offset(1), None);
        assert_eq!(h.offset(-1), Some(0));
        assert_eq!(h.get(1).map(|e| e.url.as_str()), Some("d"));
    }
}
