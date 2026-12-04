//! Browsing history (FEA-001): visits with title and time, searchable,
//! deletable by time range. `History.sqlite`, or in memory for private
//! profiles.

use std::path::Path;

use rusqlite::{Connection, params};
use rustomium_storage::db::{self, DbError, rusqlite};

const MIGRATIONS: &[db::Migration] = &["
CREATE TABLE urls(
    id INTEGER PRIMARY KEY,
    url TEXT NOT NULL UNIQUE,
    title TEXT NOT NULL DEFAULT '',
    visit_count INTEGER NOT NULL DEFAULT 0,
    last_visit INTEGER NOT NULL DEFAULT 0
);
CREATE TABLE visits(
    id INTEGER PRIMARY KEY,
    url INTEGER NOT NULL,
    time INTEGER NOT NULL
);
CREATE INDEX visits_by_time ON visits(time);
CREATE INDEX urls_by_last_visit ON urls(last_visit);
"];

/// One history entry (a URL with its latest visit).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    /// URL.
    pub url: String,
    /// Title (may be empty).
    pub title: String,
    /// Last visit (ms since the epoch).
    pub last_visit: i64,
    /// Number of visits.
    pub visits: i64,
}

/// The history database.
#[derive(Debug)]
pub struct History {
    conn: Connection,
}

/// Whether `url` belongs in the history (not internal or blank pages).
pub fn recordable(url: &str) -> bool {
    let scheme = url.split(':').next().unwrap_or("").to_ascii_lowercase();
    matches!(scheme.as_str(), "http" | "https" | "file") && url.len() <= 8192
}

impl History {
    /// Opens `<dir>/History.sqlite` (`None`: in memory).
    pub fn open(dir: Option<&Path>) -> Result<History, DbError> {
        let path = dir.map(|d| d.join("History.sqlite"));
        Ok(History {
            conn: db::open(path.as_deref(), MIGRATIONS)?,
        })
    }

    /// Records a visit to `url` at `time` (ms since the epoch).
    pub fn record_visit(&self, url: &str, title: &str, time: i64) -> Result<(), DbError> {
        if !recordable(url) {
            return Ok(());
        }
        self.conn.execute(
            "INSERT INTO urls(url, title, visit_count, last_visit) VALUES (?1, ?2, 1, ?3)
             ON CONFLICT(url) DO UPDATE SET visit_count = visit_count + 1, last_visit = ?3,
             title = CASE WHEN ?2 = '' THEN title ELSE ?2 END",
            params![url, title, time],
        )?;
        self.conn.execute(
            "INSERT INTO visits(url, time) SELECT id, ?2 FROM urls WHERE url = ?1",
            params![url, time],
        )?;
        Ok(())
    }

    /// Updates the title of `url`.
    pub fn set_title(&self, url: &str, title: &str) -> Result<(), DbError> {
        if !title.is_empty() {
            self.conn.execute(
                "UPDATE urls SET title = ?2 WHERE url = ?1",
                params![url, title],
            )?;
        }
        Ok(())
    }

    /// The most recently visited entries matching `query` (in URL or
    /// title; empty: all), newest first.
    pub fn search(&self, query: &str, limit: usize) -> Result<Vec<Entry>, DbError> {
        let pattern = format!(
            "%{}%",
            query
                .trim()
                .replace('\\', "\\\\")
                .replace('%', "\\%")
                .replace('_', "\\_")
        );
        let mut st = self.conn.prepare(
            "SELECT url, title, last_visit, visit_count FROM urls
             WHERE visit_count > 0 AND (url LIKE ?1 ESCAPE '\\' OR title LIKE ?1 ESCAPE '\\')
             ORDER BY last_visit DESC LIMIT ?2",
        )?;
        let rows = st.query_map(params![pattern, limit as i64], |r| {
            Ok(Entry {
                url: r.get(0)?,
                title: r.get(1)?,
                last_visit: r.get(2)?,
                visits: r.get(3)?,
            })
        })?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    /// Deletes visits in `[since, until)` (ms; `None`: unbounded) and URLs
    /// left without visits.
    pub fn delete_range(&self, since: Option<i64>, until: Option<i64>) -> Result<(), DbError> {
        let since = since.unwrap_or(i64::MIN);
        let until = until.unwrap_or(i64::MAX);
        let tx = self.conn.unchecked_transaction()?;
        tx.execute(
            "DELETE FROM visits WHERE time >= ?1 AND time < ?2",
            params![since, until],
        )?;
        tx.execute_batch(
            "UPDATE urls SET
                visit_count = (SELECT COUNT(*) FROM visits WHERE visits.url = urls.id),
                last_visit = COALESCE((SELECT MAX(time) FROM visits WHERE visits.url = urls.id), 0);
             DELETE FROM urls WHERE visit_count = 0;",
        )?;
        tx.commit()?;
        Ok(())
    }

    /// Deletes one URL from the history.
    pub fn delete_url(&self, url: &str) -> Result<(), DbError> {
        self.conn.execute(
            "DELETE FROM visits WHERE url IN (SELECT id FROM urls WHERE url = ?1)",
            [url],
        )?;
        self.conn
            .execute("DELETE FROM urls WHERE url = ?1", [url])?;
        Ok(())
    }
}

/// Most history suggestions considered for the omnibox.
const SUGGEST_CANDIDATES: usize = 64;
/// Most words of omnibox input matched (the rest is ignored).
const SUGGEST_MAX_TERMS: usize = 8;
const DAY_MS: i64 = 24 * 60 * 60 * 1000;

/// A history entry suggested for omnibox input.
#[derive(Debug, Clone, PartialEq)]
pub struct Suggestion {
    /// The entry.
    pub entry: Entry,
    /// The input starts the entry's host (`exa` for
    /// `https://www.example.com/`): it can be completed inline.
    pub host_prefix: bool,
    /// The ranking score (higher first).
    pub score: f64,
}

/// What the omnibox offers from history for some input.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct OmniboxMatches {
    /// Matching entries, best first.
    pub suggestions: Vec<Suggestion>,
    /// The best entry's URL and the text completing the input inline
    /// (only for a host-prefix match ranked first).
    pub inline: Option<(String, String)>,
}

/// Escapes `%`, `_` and `\` for a `LIKE … ESCAPE '\'` pattern.
fn like_escape(s: &str) -> String {
    s.replace('\\', "\\\\")
        .replace('%', "\\%")
        .replace('_', "\\_")
}

/// The URL without its scheme (`https://`).
fn without_scheme(url: &str) -> &str {
    url.find("://").map_or(url, |i| &url[i + 3..])
}

/// How the omnibox shows a URL: no `http(s)://`, no `www.`, no `/` for
/// the root page (`https://www.example.com/` → `example.com`). Other
/// schemes (`file:`) are kept.
pub fn display_url(url: &str) -> &str {
    let lower = url.get(..8).unwrap_or(url).to_ascii_lowercase();
    if !(lower.starts_with("http://") || lower.starts_with("https://")) {
        return url;
    }
    let rest = without_scheme(url);
    let rest = if rest.len() > 4 && rest[..4].eq_ignore_ascii_case("www.") {
        &rest[4..]
    } else {
        rest
    };
    match rest.find('/') {
        Some(i) if i + 1 == rest.len() => &rest[..i],
        _ => rest,
    }
}

/// The text completing `input` inline to `url` (Chrome's inline
/// autocompletion), if `input` starts `url`'s host: either as typed with
/// the scheme (`https://ex`) or against the shown form ([`display_url`],
/// or with `www.` when it was typed). Case-insensitive; `None` for input
/// with spaces or nothing left to complete.
pub fn inline_completion(input: &str, url: &str) -> Option<String> {
    if input.is_empty() || input.chars().any(char::is_whitespace) {
        return None;
    }
    let starts = |full: &str| {
        full.len() > input.len()
            && full.is_char_boundary(input.len())
            && full[..input.len()].eq_ignore_ascii_case(input)
    };
    let lower = url.get(..8).unwrap_or(url).to_ascii_lowercase();
    if !(lower.starts_with("http://") || lower.starts_with("https://")) {
        return None;
    }
    let shown = display_url(url);
    let rest = without_scheme(url);
    let with_www = match rest.find('/') {
        Some(i) if i + 1 == rest.len() => &rest[..i],
        _ => rest,
    };
    [url, with_www, shown]
        .into_iter()
        .find(|full| starts(full))
        .map(|full| full[input.len()..].to_owned())
}

/// Whether `input` starts the host of `url` (see [`inline_completion`];
/// also true when it is the whole host or URL).
fn is_host_prefix(input: &str, url: &str) -> bool {
    if input.is_empty() || input.chars().any(char::is_whitespace) {
        return false;
    }
    let rest = without_scheme(url);
    let bare = if rest.len() > 4 && rest[..4].eq_ignore_ascii_case("www.") {
        &rest[4..]
    } else {
        rest
    };
    [url, rest, bare].into_iter().any(|full| {
        full.len() >= input.len()
            && full.is_char_boundary(input.len())
            && full[..input.len()].eq_ignore_ascii_case(input)
    })
}

impl History {
    /// History entries matching omnibox `input`, best first (at most
    /// `limit`). Every word of the input must occur in the URL's host and
    /// path or in the title (case-insensitive). The rank is a simple
    /// frecency, the visit count weighted by the age of the last visit
    /// (`now`, ms), boosted when the input starts the host.
    pub fn suggest(&self, input: &str, now: i64, limit: usize) -> Result<Vec<Suggestion>, DbError> {
        let input = input.trim();
        let terms: Vec<String> = input
            .split_whitespace()
            .take(SUGGEST_MAX_TERMS)
            .map(|t| format!("%{}%", like_escape(t)))
            .collect();
        if terms.is_empty() || limit == 0 {
            return Ok(Vec::new());
        }
        // ?1: now, ?2: limit, ?3: the whole input as a prefix, ?4.. terms.
        let mut filter = String::new();
        for i in 0..terms.len() {
            filter.push_str(&format!(
                " AND (substr(url, instr(url, '://') + 3) LIKE ?{n} ESCAPE '\\' \
                 OR title LIKE ?{n} ESCAPE '\\')",
                n = i + 4
            ));
        }
        let sql = format!(
            "SELECT url, title, last_visit, visit_count,
                visit_count * (CASE
                    WHEN ?1 - last_visit < 4 * {DAY_MS} THEN 100
                    WHEN ?1 - last_visit < 14 * {DAY_MS} THEN 70
                    WHEN ?1 - last_visit < 31 * {DAY_MS} THEN 50
                    WHEN ?1 - last_visit < 90 * {DAY_MS} THEN 30
                    ELSE 10 END)
                * (CASE WHEN url LIKE ?3 ESCAPE '\\'
                    OR substr(url, instr(url, '://') + 3) LIKE ?3 ESCAPE '\\'
                    OR substr(url, instr(url, '://') + 3) LIKE 'www.' || ?3 ESCAPE '\\'
                    THEN 4 ELSE 1 END) AS score
             FROM urls WHERE visit_count > 0{filter}
             ORDER BY score DESC, last_visit DESC LIMIT ?2"
        );
        let prefix = if input.contains(char::is_whitespace) {
            // Never a host prefix.
            "\u{1}".to_owned()
        } else {
            format!("{}%", like_escape(input))
        };
        let mut params: Vec<Box<dyn rusqlite::ToSql>> = vec![
            Box::new(now),
            Box::new(limit.min(SUGGEST_CANDIDATES) as i64),
            Box::new(prefix),
        ];
        for t in terms {
            params.push(Box::new(t));
        }
        let mut st = self.conn.prepare(&sql)?;
        let rows = st.query_map(rusqlite::params_from_iter(params.iter()), |r| {
            Ok((
                Entry {
                    url: r.get(0)?,
                    title: r.get(1)?,
                    last_visit: r.get(2)?,
                    visits: r.get(3)?,
                },
                r.get::<_, f64>(4)?,
            ))
        })?;
        let mut out = Vec::new();
        for row in rows {
            let (entry, score) = row?;
            out.push(Suggestion {
                host_prefix: is_host_prefix(input, &entry.url),
                entry,
                score,
            });
        }
        Ok(out)
    }

    /// The omnibox's history matches for `input`: suggestions and the
    /// inline completion. Private sessions get none (nothing they visit is
    /// offered back, even from their in-memory history).
    pub fn omnibox_matches(
        &self,
        input: &str,
        private: bool,
        now: i64,
        limit: usize,
    ) -> Result<OmniboxMatches, DbError> {
        if private {
            return Ok(OmniboxMatches::default());
        }
        let suggestions = self.suggest(input, now, limit)?;
        let inline = suggestions
            .first()
            .filter(|s| s.host_prefix)
            .and_then(|s| inline_completion(input, &s.entry.url).map(|c| (s.entry.url.clone(), c)));
        Ok(OmniboxMatches {
            suggestions,
            inline,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn visits_search_and_delete_by_range() {
        let h = History::open(None).unwrap();
        h.record_visit("https://a.example/", "Alpha", 1000).unwrap();
        h.record_visit("https://b.example/", "Beta", 2000).unwrap();
        h.record_visit("https://a.example/", "", 3000).unwrap();
        h.record_visit("rustomium://newtab/", "New Tab", 3000)
            .unwrap();
        let all = h.search("", 10).unwrap();
        assert_eq!(all.len(), 2);
        assert_eq!(all[0].url, "https://a.example/");
        assert_eq!(all[0].title, "Alpha");
        assert_eq!(all[0].visits, 2);
        assert_eq!(h.search("beta", 10).unwrap().len(), 1);
        assert_eq!(h.search("100%", 10).unwrap().len(), 0);
        // Delete the last "hour": the newer a.example visit goes.
        h.delete_range(Some(2500), None).unwrap();
        let all = h.search("", 10).unwrap();
        assert_eq!(all[0].url, "https://b.example/");
        assert_eq!(all[1].last_visit, 1000);
        h.delete_range(None, None).unwrap();
        assert!(h.search("", 10).unwrap().is_empty());
    }

    #[test]
    fn history_persists() {
        let dir = crate::test_dir("history");
        History::open(Some(&dir))
            .unwrap()
            .record_visit("https://kept.example/", "Kept", 5)
            .unwrap();
        let h = History::open(Some(&dir)).unwrap();
        assert_eq!(h.search("kept", 5).unwrap()[0].title, "Kept");
    }

    #[test]
    fn display_and_inline_completion() {
        assert_eq!(display_url("https://www.example.com/"), "example.com");
        assert_eq!(display_url("http://example.com/a/b"), "example.com/a/b");
        assert_eq!(display_url("file:///C:/x.html"), "file:///C:/x.html");
        let url = "https://www.example.com/";
        assert_eq!(inline_completion("exa", url).as_deref(), Some("mple.com"));
        assert_eq!(inline_completion("EXA", url).as_deref(), Some("mple.com"));
        assert_eq!(
            inline_completion("www.ex", url).as_deref(),
            Some("ample.com")
        );
        assert_eq!(
            inline_completion("https://www.e", url).as_deref(),
            Some("xample.com/")
        );
        assert_eq!(
            inline_completion("example.com/d", "https://example.com/docs").as_deref(),
            Some("ocs")
        );
        // Not at the start of the host, complete already, or with spaces.
        assert_eq!(inline_completion("ample", url), None);
        assert_eq!(inline_completion("example.com", url), None);
        assert_eq!(inline_completion("exa mple", url), None);
        assert_eq!(inline_completion("", url), None);
        assert_eq!(inline_completion("fi", "file:///C:/x.html"), None);
    }

    #[test]
    fn suggestions_match_host_path_and_title() {
        let h = History::open(None).unwrap();
        let now = 100 * DAY_MS;
        h.record_visit("https://www.example.com/", "Example Domain", now)
            .unwrap();
        h.record_visit("https://docs.rs/serde/latest/serde/", "serde - Rust", now)
            .unwrap();
        h.record_visit("https://news.example.org/today", "Daily paper", now)
            .unwrap();
        let urls = |q: &str| -> Vec<String> {
            h.suggest(q, now, 8)
                .unwrap()
                .into_iter()
                .map(|s| s.entry.url)
                .collect()
        };
        assert_eq!(urls("serde"), ["https://docs.rs/serde/latest/serde/"]);
        assert_eq!(urls("PAPER"), ["https://news.example.org/today"]);
        assert_eq!(urls("today"), ["https://news.example.org/today"]);
        // Every word must match (in the URL or the title).
        assert_eq!(urls("example daily"), ["https://news.example.org/today"]);
        assert!(urls("example rust").is_empty());
        // The scheme is not matched.
        assert!(urls("https").is_empty());
        // LIKE wildcards are literal.
        assert!(urls("%").is_empty());
        assert!(urls("_").is_empty());
        assert!(urls("   ").is_empty());
    }

    #[test]
    fn ranking_by_frecency_and_host_prefix() {
        let h = History::open(None).unwrap();
        let now = 1000 * DAY_MS;
        // Often but long ago, rarely but recently, and a host match.
        for i in 0..10 {
            h.record_visit("https://old.test/rust", "rust old", now - 200 * DAY_MS + i)
                .unwrap();
        }
        h.record_visit("https://recent.test/rust", "rust recent", now - DAY_MS)
            .unwrap();
        h.record_visit("https://recent.test/rust", "", now - DAY_MS)
            .unwrap();
        h.record_visit("https://rustlang.test/", "The language", now - 20 * DAY_MS)
            .unwrap();
        let s = h.suggest("rust", now, 8).unwrap();
        let urls: Vec<&str> = s.iter().map(|s| s.entry.url.as_str()).collect();
        // rustlang: 1 × 50 × 4 = 200; recent: 2 × 100 = 200 (newer last
        // visit first); old: 10 × 10 = 100.
        assert_eq!(
            urls,
            [
                "https://recent.test/rust",
                "https://rustlang.test/",
                "https://old.test/rust"
            ]
        );
        assert!(s[1].host_prefix && !s[0].host_prefix);
        // Inline completion only when a host match ranks first.
        let m = h.omnibox_matches("rust", false, now, 8).unwrap();
        assert_eq!(m.inline, None);
        let m = h.omnibox_matches("rustl", false, now, 8).unwrap();
        assert_eq!(
            m.inline,
            Some(("https://rustlang.test/".into(), "ang.test".into()))
        );
        // A deleted URL is no longer suggested.
        h.delete_url("https://rustlang.test/").unwrap();
        assert!(
            h.omnibox_matches("rustl", false, now, 8)
                .unwrap()
                .suggestions
                .is_empty()
        );
        // The limit holds.
        assert_eq!(h.suggest("rust", now, 1).unwrap().len(), 1);
    }

    #[test]
    fn private_sessions_get_no_suggestions() {
        let h = History::open(None).unwrap();
        h.record_visit("https://secret.example/", "Secret", 5)
            .unwrap();
        let m = h.omnibox_matches("secret", true, 10, 8).unwrap();
        assert_eq!(m, OmniboxMatches::default());
        assert_eq!(
            h.omnibox_matches("secret", false, 10, 8)
                .unwrap()
                .suggestions
                .len(),
            1
        );
    }

    #[test]
    fn suggest_is_fast_on_ten_thousand_entries() {
        let dir = crate::test_dir("history-suggest");
        let h = History::open(Some(&dir)).unwrap();
        let now = 400 * DAY_MS;
        h.conn.execute_batch("BEGIN").unwrap();
        let words = [
            "alpha", "beta", "gamma", "delta", "news", "docs", "shop", "mail",
        ];
        for i in 0..10_000i64 {
            let w = words[(i % 8) as usize];
            let url = format!("https://{w}{}.example{}.com/page/{i}", i % 97, i % 13);
            let title = format!("{w} page number {i}");
            h.record_visit(&url, &title, now - (i % 365) * DAY_MS)
                .unwrap();
        }
        h.conn.execute_batch("COMMIT").unwrap();
        // Warm the page cache once, then time typical inputs: a
        // letter (most rows match), a host prefix, a title word, two
        // words, nothing matching.
        h.omnibox_matches("a", false, now, 8).unwrap();
        let mut worst = std::time::Duration::ZERO;
        for q in ["a", "ne", "news4", "docs page", "number 9999", "zzzz"] {
            let start = std::time::Instant::now();
            let m = h.omnibox_matches(q, false, now, 8).unwrap();
            let took = start.elapsed();
            eprintln!("suggest {q:?}: {} matches in {took:?}", m.suggestions.len());
            worst = worst.max(took);
            assert!(m.suggestions.len() <= 8);
        }
        assert!(
            h.omnibox_matches("news4", false, now, 8)
                .unwrap()
                .inline
                .is_some()
        );
        // One frame at 60 Hz, with room for a slow (debug, busy) machine.
        assert!(
            worst < std::time::Duration::from_millis(50),
            "slowest omnibox query took {worst:?}"
        );
        drop(h);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
