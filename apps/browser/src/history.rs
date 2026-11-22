//! A tab's session history (back/forward list).

/// One history entry.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Entry {
    /// The committed URL.
    pub(crate) url: String,
    /// The last known title.
    pub(crate) title: String,
    /// The vertical scroll offset when the entry was left.
    pub(crate) scroll_y: f32,
}

/// Most entries kept per tab.
const MAX_ENTRIES: usize = 100;

/// Back/forward list with a current index.
#[derive(Debug, Default, Clone)]
pub(crate) struct History {
    entries: Vec<Entry>,
    index: Option<usize>,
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
        self.index = (!entries.is_empty()).then(|| current.min(entries.len() - 1));
        self.entries = entries;
    }

    /// Adds an entry after the current one, dropping the forward entries.
    pub(crate) fn push(&mut self, url: &str) {
        let keep = self.index.map_or(0, |i| i + 1);
        self.entries.truncate(keep);
        self.entries.push(Entry {
            url: url.to_owned(),
            title: String::new(),
            scroll_y: 0.0,
        });
        if self.entries.len() > MAX_ENTRIES {
            self.entries.remove(0);
        }
        self.index = Some(self.entries.len() - 1);
    }

    /// Makes `index` current (after a back/forward navigation committed)
    /// and updates its URL.
    pub(crate) fn go_to(&mut self, index: usize, url: &str) {
        if let Some(e) = self.entries.get_mut(index) {
            e.url = url.to_owned();
            self.index = Some(index);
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

    #[test]
    fn bounded() {
        let mut h = History::default();
        for i in 0..150 {
            h.push(&i.to_string());
        }
        assert_eq!(h.len(), MAX_ENTRIES);
        assert_eq!(h.current().map(|e| e.url.as_str()), Some("149"));
        assert_eq!(h.get(0).map(|e| e.url.as_str()), Some("50"));
    }
}
