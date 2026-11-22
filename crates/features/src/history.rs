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
}
