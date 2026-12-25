//! Parsed stylesheets kept from one page to the next.
//!
//! A reload, or the next page of a site, asks for the stylesheets of the
//! last one again. Whether they may be answered from the HTTP cache, and
//! what they say, is up to the network service as always; but a response
//! with the same text from the same URL need not be parsed again (a web
//! application's sheet of 3 MB takes about 100 ms, which the first paint
//! waits for).
//!
//! The sheets of a document are kept while it is shown and until the next
//! one came to rest: they share their memory with the document's.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError};

use rustomium_integrity::Algorithm;
use rustomium_style::stylesheet::{Origin, Stylesheet};

/// Shorter sheets are parsed again: they take less than a millisecond.
const MIN_TEXT: usize = 16 * 1024;
/// Most text whose sheets are kept.
const MAX_TEXT: usize = 32 * 1024 * 1024;

/// Whether a sheet with `text` bytes of text is kept.
pub(crate) fn worth_keeping(text: usize) -> bool {
    text >= MIN_TEXT
}

#[derive(Debug)]
struct Entry {
    digest: Vec<u8>,
    /// Set once it is parsed.
    sheet: Arc<OnceLock<Arc<Stylesheet>>>,
    /// The length of its text.
    text: usize,
    /// The load generation that used it last.
    used: u64,
}

/// The sheets by the URL of their response (their base URL).
#[derive(Debug, Default)]
pub(crate) struct SheetCache(Mutex<HashMap<String, Entry>>);

impl SheetCache {
    fn entries(&self) -> MutexGuard<'_, HashMap<String, Entry>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The author sheet `text` from `url`, parsed now or before (or being
    /// parsed by another thread, which this one waits for then).
    pub(crate) fn parse(&self, generation: u64, url: &str, text: &str) -> Arc<Stylesheet> {
        let parse = || Arc::new(Stylesheet::parse(text, Origin::Author, Some(url)));
        if !worth_keeping(text.len()) {
            return parse();
        }
        let digest = Algorithm::Sha256.digest(text.as_bytes());
        let sheet = {
            let mut entries = self.entries();
            match entries.get_mut(url).filter(|e| e.digest == digest) {
                Some(e) => {
                    e.used = e.used.max(generation);
                    e.sheet.clone()
                }
                None => {
                    entries.remove(url);
                    if entries.values().map(|e| e.text).sum::<usize>() + text.len() > MAX_TEXT {
                        drop(entries);
                        return parse();
                    }
                    let sheet = Arc::<OnceLock<Arc<Stylesheet>>>::default();
                    entries.insert(
                        url.to_owned(),
                        Entry {
                            digest,
                            sheet: sheet.clone(),
                            text: text.len(),
                            used: generation,
                        },
                    );
                    sheet
                }
            }
        };
        let parsed = sheet.get_or_init(parse);
        // (Each use of a sheet has anonymous layers of its own, named by
        // the parser.)
        if parsed.has_anonymous_layer() {
            return Arc::new(parsed.with_new_anonymous_layers());
        }
        parsed.clone()
    }

    /// Forgets the sheets that no load since `generation` used.
    pub(crate) fn forget_before(&self, generation: u64) {
        self.entries().retain(|_, e| e.used >= generation);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rustomium_style::stylesheet::{CssRule, LayerName};

    const URL: &str = "https://example.com/a.css";

    fn css(rule: &str) -> String {
        format!("{rule}/*{}*/", "x".repeat(MIN_TEXT))
    }

    #[test]
    fn the_same_text_from_the_same_url_is_parsed_once() {
        let cache = SheetCache::default();
        let text = css("p { color: red }");
        let first = cache.parse(1, URL, &text);
        assert!(Arc::ptr_eq(&first, &cache.parse(2, URL, &text)));
        // Another base URL: relative URLs mean something else.
        let other = cache.parse(2, "https://example.com/b/a.css", &text);
        assert!(!Arc::ptr_eq(&first, &other));
        // The response changed.
        let changed = cache.parse(3, URL, &css("p { color: tan }"));
        assert!(!Arc::ptr_eq(&first, &changed));
        assert!(!Arc::ptr_eq(&first, &cache.parse(3, URL, &text)));
    }

    #[test]
    fn threads_that_want_the_same_sheet_parse_it_once() {
        let cache = SheetCache::default();
        let text = css("p { color: red }");
        let parse = || cache.parse(1, URL, &text);
        let (a, b) = std::thread::scope(|s| {
            let (a, b) = (s.spawn(parse), s.spawn(parse));
            (a.join().expect("parsed"), b.join().expect("parsed"))
        });
        assert!(Arc::ptr_eq(&a, &b));
    }

    #[test]
    fn sheets_go_once_a_later_page_did_not_use_them() {
        let cache = SheetCache::default();
        let text = css("p { color: red }");
        let first = cache.parse(1, URL, &text);
        cache.forget_before(1);
        assert!(Arc::ptr_eq(&first, &cache.parse(1, URL, &text)));
        cache.forget_before(2);
        assert!(!Arc::ptr_eq(&first, &cache.parse(2, URL, &text)));
    }

    /// The names of the layers of `sheet`.
    fn layers(sheet: &Stylesheet) -> Vec<LayerName> {
        let mut names: Vec<LayerName> = sheet
            .imports
            .iter()
            .filter_map(|i| i.layer.clone())
            .collect();
        for r in &sheet.rules {
            match r {
                CssRule::LayerBlock(name, _) => names.push(name.clone()),
                CssRule::Media(_, inner) => {
                    names.extend(inner.iter().filter_map(|r| match r {
                        CssRule::LayerBlock(name, _) => Some(name.clone()),
                        _ => None,
                    }));
                }
                _ => {}
            }
        }
        names
    }

    #[test]
    fn anonymous_layers_are_not_shared() {
        let cache = SheetCache::default();
        for rule in [
            "@layer { p { color: red } }",
            "@media all { @layer { p { color: red } } }",
            "@import url(b.css) layer;",
        ] {
            let text = css(rule);
            let first = cache.parse(1, URL, &text);
            let second = cache.parse(1, URL, &text);
            assert!(second.has_anonymous_layer(), "{rule}");
            assert_ne!(layers(&first), layers(&second), "{rule}");
            assert_eq!(first.rules.len(), second.rules.len(), "{rule}");
        }
        let named = css("@layer a { p { color: red } }");
        let first = cache.parse(1, URL, &named);
        assert!(Arc::ptr_eq(&first, &cache.parse(1, URL, &named)));
    }
}
