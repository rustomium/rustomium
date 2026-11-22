//! Download history (`Downloads.sqlite`, FEA-004): what was downloaded,
//! where to, and how far it got, so `rustomium://downloads` survives
//! restarts and interrupted downloads can be resumed. Private sessions keep
//! it in memory (their downloads are still saved to disk, but not recorded).

use std::path::Path;

use rusqlite::{Connection, OptionalExtension, params};

use crate::db::{self, DbError};

const MIGRATIONS: &[db::Migration] = &["
CREATE TABLE downloads(
    id INTEGER PRIMARY KEY,
    url TEXT NOT NULL,
    referrer TEXT,
    path TEXT NOT NULL,
    file_name TEXT NOT NULL,
    mime TEXT NOT NULL DEFAULT '',
    total INTEGER,
    received INTEGER NOT NULL DEFAULT 0,
    state INTEGER NOT NULL,
    dangerous INTEGER NOT NULL DEFAULT 0,
    start INTEGER NOT NULL,
    end INTEGER,
    etag TEXT,
    last_modified TEXT,
    error TEXT
);
CREATE INDEX downloads_by_start ON downloads(start);
"];

/// Where a download is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DownloadState {
    /// Receiving data.
    InProgress,
    /// Paused by the user (resumable).
    Paused,
    /// Finished; the file is at its path.
    Complete,
    /// Cancelled by the user (partial file deleted).
    Cancelled,
    /// The network or the disk failed (resumable with "Retry").
    Failed,
    /// Waiting for the user to keep or discard a dangerous file.
    Dangerous,
    /// The browser exited while it was running (resumable).
    Interrupted,
}

impl DownloadState {
    fn to_i64(self) -> i64 {
        match self {
            DownloadState::InProgress => 0,
            DownloadState::Paused => 1,
            DownloadState::Complete => 2,
            DownloadState::Cancelled => 3,
            DownloadState::Failed => 4,
            DownloadState::Dangerous => 5,
            DownloadState::Interrupted => 6,
        }
    }

    fn from_i64(v: i64) -> DownloadState {
        match v {
            0 => DownloadState::InProgress,
            1 => DownloadState::Paused,
            2 => DownloadState::Complete,
            3 => DownloadState::Cancelled,
            5 => DownloadState::Dangerous,
            6 => DownloadState::Interrupted,
            _ => DownloadState::Failed,
        }
    }

    /// Whether the download has stopped for good or for now (not receiving).
    pub fn is_finished(self) -> bool {
        matches!(
            self,
            DownloadState::Complete | DownloadState::Cancelled | DownloadState::Failed
        )
    }
}

/// One download.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DownloadRecord {
    /// Row id (0 before it is inserted).
    pub id: i64,
    /// The URL.
    pub url: String,
    /// The page it was started from.
    pub referrer: Option<String>,
    /// The final file path.
    pub path: String,
    /// The file name shown.
    pub file_name: String,
    /// The response's MIME type.
    pub mime: String,
    /// Expected size, if known.
    pub total: Option<u64>,
    /// Bytes written so far.
    pub received: u64,
    /// State.
    pub state: DownloadState,
    /// A potentially dangerous file type.
    pub dangerous: bool,
    /// Start (ms since the epoch).
    pub start_ms: i64,
    /// End (ms since the epoch).
    pub end_ms: Option<i64>,
    /// `ETag` of the response (for resuming with `If-Range`).
    pub etag: Option<String>,
    /// `Last-Modified` of the response.
    pub last_modified: Option<String>,
    /// Why it failed.
    pub error: Option<String>,
}

/// The download history database.
#[derive(Debug)]
pub struct DownloadStore {
    conn: Connection,
}

const COLUMNS: &str = "id, url, referrer, path, file_name, mime, total, received, state, dangerous, start, end, etag, last_modified, error";

fn row(r: &rusqlite::Row<'_>) -> rusqlite::Result<DownloadRecord> {
    Ok(DownloadRecord {
        id: r.get(0)?,
        url: r.get(1)?,
        referrer: r.get(2)?,
        path: r.get(3)?,
        file_name: r.get(4)?,
        mime: r.get(5)?,
        total: r.get::<_, Option<i64>>(6)?.map(|t| t.max(0) as u64),
        received: r.get::<_, i64>(7)?.max(0) as u64,
        state: DownloadState::from_i64(r.get(8)?),
        dangerous: r.get::<_, i64>(9)? != 0,
        start_ms: r.get(10)?,
        end_ms: r.get(11)?,
        etag: r.get(12)?,
        last_modified: r.get(13)?,
        error: r.get(14)?,
    })
}

impl DownloadStore {
    /// Opens `<dir>/Downloads.sqlite` (`None`: in memory, private sessions).
    /// Downloads that were running when the browser exited become
    /// [`DownloadState::Interrupted`].
    pub fn open(dir: Option<&Path>) -> Result<DownloadStore, DbError> {
        let path = dir.map(|d| d.join("Downloads.sqlite"));
        let conn = db::open(path.as_deref(), MIGRATIONS)?;
        conn.execute(
            "UPDATE downloads SET state = ?1 WHERE state = ?2",
            params![
                DownloadState::Interrupted.to_i64(),
                DownloadState::InProgress.to_i64()
            ],
        )?;
        Ok(DownloadStore { conn })
    }

    /// Adds a download; returns its id.
    pub fn insert(&self, d: &DownloadRecord) -> Result<i64, DbError> {
        self.conn.execute(
            &format!("INSERT INTO downloads({}) VALUES (NULL, ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14)", COLUMNS),
            params![
                d.url,
                d.referrer,
                d.path,
                d.file_name,
                d.mime,
                d.total.map(|t| t as i64),
                d.received as i64,
                d.state.to_i64(),
                i64::from(d.dangerous),
                d.start_ms,
                d.end_ms,
                d.etag,
                d.last_modified,
                d.error
            ],
        )?;
        Ok(self.conn.last_insert_rowid())
    }

    /// Updates a download.
    pub fn update(&self, d: &DownloadRecord) -> Result<(), DbError> {
        self.conn.execute(
            "UPDATE downloads SET url = ?2, referrer = ?3, path = ?4, file_name = ?5, mime = ?6, total = ?7, received = ?8,
             state = ?9, dangerous = ?10, start = ?11, end = ?12, etag = ?13, last_modified = ?14, error = ?15 WHERE id = ?1",
            params![
                d.id,
                d.url,
                d.referrer,
                d.path,
                d.file_name,
                d.mime,
                d.total.map(|t| t as i64),
                d.received as i64,
                d.state.to_i64(),
                i64::from(d.dangerous),
                d.start_ms,
                d.end_ms,
                d.etag,
                d.last_modified,
                d.error
            ],
        )?;
        Ok(())
    }

    /// One download.
    pub fn get(&self, id: i64) -> Result<Option<DownloadRecord>, DbError> {
        Ok(self
            .conn
            .query_row(
                &format!("SELECT {COLUMNS} FROM downloads WHERE id = ?1"),
                [id],
                row,
            )
            .optional()?)
    }

    /// The newest `limit` downloads, newest first.
    pub fn list(&self, limit: usize) -> Result<Vec<DownloadRecord>, DbError> {
        let mut st = self.conn.prepare(&format!(
            "SELECT {COLUMNS} FROM downloads ORDER BY start DESC, id DESC LIMIT ?1"
        ))?;
        let rows = st.query_map([limit as i64], row)?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    /// Removes a download from the history (not the file).
    pub fn remove(&self, id: i64) -> Result<(), DbError> {
        self.conn
            .execute("DELETE FROM downloads WHERE id = ?1", [id])?;
        Ok(())
    }

    /// Removes every download that is not running, paused or waiting.
    pub fn clear_finished(&self) -> Result<(), DbError> {
        self.conn.execute(
            "DELETE FROM downloads WHERE state IN (?1, ?2, ?3, ?4)",
            params![
                DownloadState::Complete.to_i64(),
                DownloadState::Cancelled.to_i64(),
                DownloadState::Failed.to_i64(),
                DownloadState::Interrupted.to_i64()
            ],
        )?;
        Ok(())
    }

    /// Removes downloads started at or after `since_ms` (`None`: all) that
    /// are not running (clearing browsing history).
    pub fn clear_since(&self, since_ms: Option<i64>) -> Result<(), DbError> {
        self.conn.execute(
            "DELETE FROM downloads WHERE start >= ?1 AND state NOT IN (?2, ?3, ?4)",
            params![
                since_ms.unwrap_or(i64::MIN),
                DownloadState::InProgress.to_i64(),
                DownloadState::Paused.to_i64(),
                DownloadState::Dangerous.to_i64()
            ],
        )?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn record(url: &str, start: i64, state: DownloadState) -> DownloadRecord {
        DownloadRecord {
            id: 0,
            url: url.into(),
            referrer: Some("https://a.test/page".into()),
            path: "/tmp/x.zip".into(),
            file_name: "x.zip".into(),
            mime: "application/zip".into(),
            total: Some(100),
            received: 10,
            state,
            dangerous: false,
            start_ms: start,
            end_ms: None,
            etag: Some("\"e\"".into()),
            last_modified: None,
            error: None,
        }
    }

    #[test]
    fn records_round_trip_and_survive_restart() {
        let dir = crate::test_dir("downloads");
        let id = {
            let s = DownloadStore::open(Some(&dir)).unwrap();
            let mut r = record("https://a.test/x.zip", 1, DownloadState::InProgress);
            r.id = s.insert(&r).unwrap();
            assert_eq!(s.get(r.id).unwrap(), Some(r.clone()));
            r.received = 50;
            s.update(&r).unwrap();
            assert_eq!(s.get(r.id).unwrap().unwrap().received, 50);
            r.id
        };
        // Running downloads are interrupted by a restart.
        let s = DownloadStore::open(Some(&dir)).unwrap();
        assert_eq!(
            s.get(id).unwrap().unwrap().state,
            DownloadState::Interrupted
        );
        drop(s);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn list_remove_and_clear() {
        let s = DownloadStore::open(None).unwrap();
        let a = s
            .insert(&record("https://a.test/1", 1, DownloadState::Complete))
            .unwrap();
        let b = s
            .insert(&record("https://a.test/2", 2, DownloadState::Paused))
            .unwrap();
        let c = s
            .insert(&record("https://a.test/3", 3, DownloadState::Failed))
            .unwrap();
        let list = s.list(10).unwrap();
        assert_eq!(list.iter().map(|d| d.id).collect::<Vec<_>>(), [c, b, a]);
        s.remove(c).unwrap();
        s.clear_finished().unwrap();
        let list = s.list(10).unwrap();
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].id, b);
        s.clear_since(None).unwrap();
        assert_eq!(s.list(10).unwrap().len(), 1, "paused downloads stay");
    }
}
