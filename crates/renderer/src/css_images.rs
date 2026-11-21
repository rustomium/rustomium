//! Loading of CSS images (`background-image`, `mask-image`).
//!
//! After each layout the engine lists the image URLs used by rendered
//! boxes ([`rustomium_paint::css_image_urls`]); only those are fetched,
//! so images of `display: none` elements and unmatched rules are never
//! requested. URLs arrive as computed: absolute when their stylesheet had
//! a base URL, otherwise as written (style attributes, `<style>` elements,
//! `var()` substitutions) and resolved here against the document base URL.
//! Decoded images are handed to the engine keyed by the computed URL, which
//! is what paint asks for; their arrival only repaints (backgrounds do not
//! affect layout). SVG images are not supported (no rasterizer yet).

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use rustomium_url::Url;

/// Bookkeeping of CSS image fetches for one document.
#[derive(Debug, Default)]
pub(crate) struct CssImageLoader {
    /// Computed URLs already handled (requested, shared or rejected).
    seen: HashSet<Arc<str>>,
    /// Absolute URL → resource key.
    by_url: HashMap<String, u64>,
    /// Resource key → computed URLs waiting for it.
    waiting: HashMap<u64, Vec<Arc<str>>>,
}

/// The result of [`CssImageLoader::wanted`].
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct Wanted {
    /// New fetches: resource key and absolute URL.
    pub(crate) fetch: Vec<(u64, Url)>,
    /// Computed URLs whose image is already requested under a key (copy
    /// the decoded image, if it already arrived).
    pub(crate) shared: Vec<(Arc<str>, u64)>,
}

impl CssImageLoader {
    /// Handles the URLs wanted by the last layout. `start` allocates a
    /// resource key for a new fetch, or returns `None` if the URL may not be
    /// fetched (scheme, limits).
    pub(crate) fn wanted(
        &mut self,
        urls: &[Arc<str>],
        base: &Url,
        mut start: impl FnMut(&Url) -> Option<u64>,
    ) -> Wanted {
        let mut out = Wanted::default();
        for u in urls {
            if !self.seen.insert(u.clone()) {
                continue;
            }
            let Ok(abs) = base.join(u.trim()) else {
                continue;
            };
            let href = abs.without_fragment().href();
            if let Some(&key) = self.by_url.get(&href) {
                self.waiting.entry(key).or_default().push(u.clone());
                out.shared.push((u.clone(), key));
                continue;
            }
            let Some(key) = start(&abs) else { continue };
            self.by_url.insert(href, key);
            self.waiting.entry(key).or_default().push(u.clone());
            out.fetch.push((key, abs));
        }
        out
    }

    /// Number of distinct images requested.
    pub(crate) fn len(&self) -> usize {
        self.by_url.len()
    }

    /// Whether `key` is a CSS image fetch.
    pub(crate) fn owns(&self, key: u64) -> bool {
        self.waiting.contains_key(&key)
    }

    /// The computed URLs that use the image fetched under `key`.
    pub(crate) fn targets(&self, key: u64) -> &[Arc<str>] {
        self.waiting.get(&key).map_or(&[], Vec::as_slice)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn urls_are_resolved_and_deduplicated() {
        let base = Url::parse("https://example.com/dir/page.html").expect("url");
        let mut l = CssImageLoader::default();
        let a: Arc<str> = "img/a.png".into();
        let abs: Arc<str> = "https://example.com/dir/img/a.png".into();
        let mut next = 7;
        let out = l.wanted(&[a.clone(), abs.clone(), a.clone()], &base, |_| {
            next += 1;
            Some(next)
        });
        assert_eq!(out.fetch.len(), 1);
        assert_eq!(out.fetch[0].1.href(), "https://example.com/dir/img/a.png");
        assert_eq!(out.shared, vec![(abs.clone(), 8)]);
        assert_eq!(l.targets(8), &[a, abs]);
        assert!(l.owns(8));
        assert_eq!(l.len(), 1);
        // Seen URLs are not reconsidered; rejected ones are skipped.
        let out = l.wanted(&["x.png".into()], &base, |_| None);
        assert!(out.fetch.is_empty() && out.shared.is_empty());
    }
}
