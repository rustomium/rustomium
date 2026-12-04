//! Omnibox suggestions: the row for the typed text (a search or an
//! address, as the URL fixup decides) and the history matches, with the
//! inline completion. Private sessions get no history rows.

use rustomium_features::history::{OmniboxMatches, display_url};
use rustomium_features::search::name_for_template;
use rustomium_ui::{
    BrowserShell, MAX_SUGGESTIONS, OmniboxQuery, OmniboxSuggestion, SuggestionKind,
};

use crate::fixup;

/// Builds the dropdown rows for `query` from the history `matches`; with
/// an inline completion the completed page comes first, else the typed
/// text's row does.
pub(crate) fn build_rows(
    query: &OmniboxQuery,
    matches: OmniboxMatches,
    search_template: &str,
    cwd: Option<&std::path::Path>,
) -> (Vec<OmniboxSuggestion>, Option<String>) {
    let text = query.text.trim();
    let typed = fixup::fixup(text, search_template, cwd).map(|url| {
        if url == fixup::search_url(search_template, text) {
            OmniboxSuggestion {
                kind: SuggestionKind::Search,
                title: text.to_owned(),
                detail: name_for_template(search_template)
                    .map_or_else(|| "Search".to_owned(), |n| format!("Search with {n}")),
                url,
                fill: query.text.clone(),
            }
        } else {
            OmniboxSuggestion {
                kind: SuggestionKind::Url,
                title: display_url(&url).to_owned(),
                detail: String::new(),
                fill: query.text.clone(),
                url,
            }
        }
    });
    let inline = matches.inline.filter(|_| query.allow_inline);
    let mut out: Vec<OmniboxSuggestion> = Vec::new();
    let mut history = matches.suggestions.into_iter().map(|s| {
        let shown = display_url(&s.entry.url).to_owned();
        OmniboxSuggestion {
            kind: SuggestionKind::History,
            title: if s.entry.title.is_empty() {
                shown.clone()
            } else {
                s.entry.title
            },
            detail: shown.clone(),
            url: s.entry.url,
            fill: shown,
        }
    });
    let inline = match inline {
        Some((url, completion)) => {
            // The completed page is the best match: first.
            if let Some(first) = history.next().filter(|h| h.url == url) {
                out.push(first);
                Some(completion)
            } else {
                None
            }
        }
        None => None,
    };
    if let Some(t) = typed {
        out.push(t);
    }
    for h in history {
        if out.len() >= MAX_SUGGESTIONS {
            break;
        }
        if !out.iter().any(|o| o.url == h.url) {
            out.push(h);
        }
    }
    (out, inline)
}

/// Answers the shell's pending suggestion query, if one is due
/// (`fallback_template`: the search template without a profile).
pub(crate) fn answer(shell: &mut BrowserShell, fallback_template: &str) {
    let Some(query) = shell.take_omnibox_query() else {
        return;
    };
    // The profile's choice can change in rustomium://settings.
    let search_template = crate::profile::search_template(fallback_template);
    let search_template = search_template.as_str();
    let start = std::time::Instant::now();
    let matches = crate::profile::omnibox_matches(&query.text, MAX_SUGGESTIONS - 1);
    let cwd = std::env::current_dir().ok();
    let (rows, inline) = build_rows(&query, matches, search_template, cwd.as_deref());
    if std::env::var_os("RUSTOMIUM_TRACE_OMNIBOX").is_some() {
        eprintln!(
            "rustomium: omnibox {:?}: {} rows in {:?}",
            query.text,
            rows.len(),
            start.elapsed()
        );
    }
    shell.set_omnibox_suggestions(query.id, rows, inline);
}

#[cfg(test)]
mod tests {
    use rustomium_features::history::History;

    use super::*;

    const DDG: &str = "https://duckduckgo.com/?q=%s";

    fn query(text: &str, allow_inline: bool) -> OmniboxQuery {
        OmniboxQuery {
            id: 1,
            text: text.into(),
            allow_inline,
        }
    }

    fn history() -> History {
        let h = History::open(None).unwrap();
        h.record_visit("https://www.example.com/", "Example Domain", 1000)
            .unwrap();
        h.record_visit("https://docs.example.org/guide", "", 900)
            .unwrap();
        h
    }

    #[test]
    fn inline_completed_page_first() {
        let h = history();
        let q = query("exa", true);
        let m = h.omnibox_matches(&q.text, false, 2000, 7).unwrap();
        let (rows, inline) = build_rows(&q, m, DDG, None);
        assert_eq!(inline.as_deref(), Some("mple.com"));
        let kinds: Vec<SuggestionKind> = rows.iter().map(|r| r.kind).collect();
        assert_eq!(
            kinds,
            [
                SuggestionKind::History,
                SuggestionKind::Search,
                SuggestionKind::History
            ]
        );
        assert_eq!(rows[0].url, "https://www.example.com/");
        assert_eq!(rows[0].detail, "example.com");
        // "exa" is no host: the fixup searches for it.
        let q = query("exa", false);
        let m = h.omnibox_matches(&q.text, false, 2000, 7).unwrap();
        let (rows, inline) = build_rows(&q, m, DDG, None);
        assert_eq!(inline, None);
        assert_eq!(rows[0].kind, SuggestionKind::Search);
        assert_eq!(rows[0].detail, "Search with DuckDuckGo");
        assert_eq!(rows[0].url, "https://duckduckgo.com/?q=exa");
        // A title-less page shows its address.
        assert_eq!(rows[2].title, "docs.example.org/guide");
    }

    #[test]
    fn addresses_go_there() {
        let h = history();
        let q = query("example.com", true);
        let m = h.omnibox_matches(&q.text, false, 2000, 7).unwrap();
        let (rows, inline) = build_rows(&q, m, DDG, None);
        assert_eq!(inline, None, "nothing left to complete");
        assert_eq!(rows[0].kind, SuggestionKind::Url);
        assert_eq!(rows[0].url, "https://example.com/");
        assert_eq!(rows[0].title, "example.com");
    }

    #[test]
    fn private_sessions_only_get_the_typed_row() {
        let h = history();
        let q = query("exa", true);
        let m = h.omnibox_matches(&q.text, true, 2000, 7).unwrap();
        let (rows, inline) = build_rows(&q, m, DDG, None);
        assert_eq!(inline, None);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].kind, SuggestionKind::Search);
    }
}
