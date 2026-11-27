//! The persistent tier of the HTTP cache (NET-003), kept by the browser for
//! the sandboxed network service (see `rustomium_net::http_cache`):
//! `<profile>/Cache/http_cache.sqlite`.
//!
//! One row per cache key: the response metadata (status, headers, times,
//! `Vary` values) and the decoded body as blobs, its size, when it was
//! stored and when it was last used. The total size is bounded
//! ([`HttpCacheDb::set_max_bytes`], 512 MiB by default): after a write that
//! goes over the limit the least recently used rows are evicted down to
//! 90 % of it. Clearing browsing data deletes the rows stored in the time
//! range. Entries arrive from the network service (a sandboxed process),
//! so they are checked ([`CachedResponse::is_sane`]) on the way in and out.

use std::path::{Path, PathBuf};
use std::sync::{Mutex, PoisonError};

use rusqlite::{Connection, OptionalExtension, params};
use rustomium_net::http_cache::{CachedResponse, DEFAULT_DISK_CACHE_BYTES};

use crate::db::{self, DbError};

const MIGRATIONS: &[db::Migration] = &[
    "
CREATE TABLE entries(
    key TEXT PRIMARY KEY,
    meta BLOB NOT NULL,
    body BLOB NOT NULL,
    size INTEGER NOT NULL,
    stored INTEGER NOT NULL,
    used INTEGER NOT NULL
);
CREATE INDEX entries_by_used ON entries(used);
CREATE INDEX entries_by_stored ON entries(stored);
",
    // The sizes and the eviction order without reading the rows: `size` and
    // `used` come after the body blob, so a table scan walks every body's
    // overflow pages (the whole cache file) and every write paid for one.
    "
CREATE INDEX entries_lru ON entries(used, stored, size, key);
DROP INDEX entries_by_used;
",
];

/// The total size (a scan of `entries_lru`, not of the table).
const TOTAL_BYTES: &str = "SELECT COALESCE(SUM(size), 0) FROM entries";
/// The eviction order (from `entries_lru` alone).
const LRU_ORDER: &str = "SELECT key, size FROM entries ORDER BY used ASC, stored ASC";

/// Last use is only rewritten when older than this (reads stay cheap).
const USE_GRANULARITY_MS: i64 = 60_000;

/// The cache database.
pub struct HttpCacheDb {
    conn: Connection,
    max_bytes: u64,
}

impl std::fmt::Debug for HttpCacheDb {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HttpCacheDb")
            .field("max_bytes", &self.max_bytes)
            .finish_non_exhaustive()
    }
}

impl HttpCacheDb {
    /// Opens `<dir>/http_cache.sqlite` (`None`: in memory, for tests).
    pub fn open(dir: Option<&Path>, max_bytes: u64) -> Result<HttpCacheDb, DbError> {
        if let Some(d) = dir {
            std::fs::create_dir_all(d)?;
        }
        let path = dir.map(|d| d.join("http_cache.sqlite"));
        Ok(HttpCacheDb {
            conn: db::open(path.as_deref(), MIGRATIONS)?,
            max_bytes,
        })
    }

    /// The files of the database in `dir`.
    pub fn files(dir: &Path) -> Vec<PathBuf> {
        [
            "http_cache.sqlite",
            "http_cache.sqlite-wal",
            "http_cache.sqlite-shm",
        ]
        .iter()
        .map(|f| dir.join(f))
        .collect()
    }

    /// The size limit.
    pub fn max_bytes(&self) -> u64 {
        self.max_bytes
    }

    /// Changes the size limit (evicting as needed).
    pub fn set_max_bytes(&mut self, max_bytes: u64) -> Result<(), DbError> {
        self.max_bytes = max_bytes;
        self.evict()
    }

    /// Bytes stored.
    pub fn total_bytes(&self) -> Result<u64, DbError> {
        let n: i64 = self.conn.query_row(TOTAL_BYTES, [], |r| r.get(0))?;
        Ok(n.max(0) as u64)
    }

    /// Number of entries.
    pub fn len(&self) -> Result<usize, DbError> {
        let n: i64 = self
            .conn
            .query_row("SELECT COUNT(*) FROM entries", [], |r| r.get(0))?;
        Ok(n.max(0) as usize)
    }

    /// Whether the cache is empty.
    pub fn is_empty(&self) -> Result<bool, DbError> {
        Ok(self.len()? == 0)
    }

    /// The entry for `key` (a damaged one is deleted).
    pub fn get(&self, key: &str, now_ms: i64) -> Result<Option<CachedResponse>, DbError> {
        let row = self
            .conn
            .query_row(
                "SELECT meta, body, used FROM entries WHERE key = ?1",
                [key],
                |r| {
                    Ok((
                        r.get::<_, Vec<u8>>(0)?,
                        r.get::<_, Vec<u8>>(1)?,
                        r.get::<_, i64>(2)?,
                    ))
                },
            )
            .optional()?;
        let Some((meta, body, used)) = row else {
            return Ok(None);
        };
        let entry = rustomium_ipc::wire::decode::<CachedResponse>(&meta)
            .ok()
            .map(|mut e| {
                e.body = body;
                e
            })
            .filter(CachedResponse::is_sane);
        match entry {
            Some(e) => {
                if now_ms - used > USE_GRANULARITY_MS {
                    self.conn.execute(
                        "UPDATE entries SET used = ?2 WHERE key = ?1",
                        params![key, now_ms],
                    )?;
                }
                Ok(Some(e))
            }
            None => {
                self.remove(key)?;
                Ok(None)
            }
        }
    }

    /// Stores (or replaces) `entry` under `key`, then evicts if over the
    /// limit. Entries larger than an eighth of the limit are not stored.
    pub fn put(&mut self, key: &str, entry: &CachedResponse, now_ms: i64) -> Result<(), DbError> {
        if !entry.is_sane() || key.len() > 4 * 1024 * 1024 {
            return Ok(());
        }
        let size = entry.size();
        if size > self.max_bytes / 8 {
            return self.remove(key);
        }
        let meta = {
            let mut m = entry.clone();
            m.body = Vec::new();
            rustomium_ipc::wire::encode(&m).map_err(|e| DbError::Io(std::io::Error::other(e)))?
        };
        self.conn.execute(
            "INSERT OR REPLACE INTO entries(key, meta, body, size, stored, used) VALUES (?1, ?2, ?3, ?4, ?5, ?5)",
            params![key, meta, entry.body, size as i64, now_ms],
        )?;
        self.evict()
    }

    /// Removes the entry for `key`.
    pub fn remove(&self, key: &str) -> Result<(), DbError> {
        self.conn
            .execute("DELETE FROM entries WHERE key = ?1", [key])?;
        Ok(())
    }

    /// Removes entries stored at or after `since_ms` (`None`: everything,
    /// and the file is compacted).
    pub fn clear_since(&self, since_ms: Option<i64>) -> Result<(), DbError> {
        match since_ms {
            None => {
                self.conn.execute("DELETE FROM entries", [])?;
                let _ = self.conn.execute_batch("VACUUM");
            }
            Some(t) => {
                self.conn
                    .execute("DELETE FROM entries WHERE stored >= ?1", [t])?;
            }
        }
        Ok(())
    }

    /// Evicts least recently used entries down to 90 % of the limit when
    /// over it.
    fn evict(&mut self) -> Result<(), DbError> {
        let mut total = self.total_bytes()?;
        if total <= self.max_bytes {
            return Ok(());
        }
        let target = self.max_bytes / 10 * 9;
        let victims: Vec<(String, i64)> = {
            let mut st = self.conn.prepare(LRU_ORDER)?;
            let rows = st.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?;
            let mut out = Vec::new();
            for row in rows {
                let (key, size): (String, i64) = row?;
                if total <= target {
                    break;
                }
                total = total.saturating_sub(size.max(0) as u64);
                out.push((key, size));
            }
            out
        };
        let tx = self.conn.transaction()?;
        for (key, _) in victims {
            tx.execute("DELETE FROM entries WHERE key = ?1", [key])?;
        }
        tx.commit()?;
        Ok(())
    }
}

/// The store the browser hands to the network client
/// ([`rustomium_net::NetClient::enable_http_cache`]).
#[derive(Debug)]
pub struct SharedHttpCache {
    db: Mutex<HttpCacheDb>,
}

impl SharedHttpCache {
    /// Wraps an open database.
    pub fn new(db: HttpCacheDb) -> SharedHttpCache {
        SharedHttpCache { db: Mutex::new(db) }
    }

    /// Opens the profile's cache (`<profile>/Cache`) with the default
    /// limit.
    pub fn open_default(cache_dir: &Path) -> Result<SharedHttpCache, DbError> {
        Ok(SharedHttpCache::new(HttpCacheDb::open(
            Some(cache_dir),
            DEFAULT_DISK_CACHE_BYTES,
        )?))
    }

    /// Runs `f` with the database.
    pub fn with<R>(&self, f: impl FnOnce(&mut HttpCacheDb) -> R) -> R {
        f(&mut self.db.lock().unwrap_or_else(PoisonError::into_inner))
    }
}

impl rustomium_net::HttpCacheStore for SharedHttpCache {
    fn get(&self, key: &str) -> Option<CachedResponse> {
        self.with(|db| db.get(key, db::now_ms()).ok().flatten())
    }

    fn put(&self, key: &str, entry: CachedResponse) {
        self.with(|db| {
            if let Err(e) = db.put(key, &entry, db::now_ms()) {
                eprintln!("rustomium: cannot write the HTTP cache: {e}");
            }
        });
    }

    fn remove(&self, key: &str) {
        self.with(|db| {
            let _ = db.remove(key);
        });
    }
}

#[cfg(test)]
mod tests {
    use rustomium_net::Headers;

    use super::*;

    fn entry(body: usize) -> CachedResponse {
        let mut headers = Headers::new();
        headers.append("cache-control", "max-age=60");
        CachedResponse {
            url: "https://a.example/x".into(),
            status: 200,
            status_text: "OK".into(),
            headers,
            http_version: "HTTP/1.1".into(),
            body: vec![7; body],
            request_time_ms: 1,
            response_time_ms: 2,
            vary: vec![("accept".into(), Some("*/*".into()))],
        }
    }

    #[test]
    fn round_trip_and_persistence() {
        let dir = crate::test_dir("http-cache");
        {
            let mut db = HttpCacheDb::open(Some(&dir), 1 << 20).unwrap();
            db.put("k", &entry(100), 10).unwrap();
            assert_eq!(db.get("k", 11).unwrap(), Some(entry(100)));
            assert_eq!(db.len().unwrap(), 1);
        }
        let db = HttpCacheDb::open(Some(&dir), 1 << 20).unwrap();
        assert_eq!(db.get("k", 12).unwrap(), Some(entry(100)));
        assert!(db.get("missing", 12).unwrap().is_none());
        db.remove("k").unwrap();
        assert!(db.is_empty().unwrap());
        drop(db);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn evicts_least_recently_used_over_the_limit() {
        let mut db = HttpCacheDb::open(None, 10_000).unwrap();
        for (i, k) in ["a", "b", "c", "d", "e"].iter().enumerate() {
            db.put(k, &entry(1000), i as i64 * 100_000).unwrap();
        }
        // "a" is used recently: it survives the next evictions.
        assert!(db.get("a", 1_000_000).unwrap().is_some());
        for (i, k) in ["f", "g", "h", "i", "j", "k"].iter().enumerate() {
            db.put(k, &entry(1000), 2_000_000 + i as i64).unwrap();
        }
        assert!(db.total_bytes().unwrap() <= 10_000);
        assert!(db.get("a", 3_000_000).unwrap().is_some());
        assert!(db.get("b", 3_000_000).unwrap().is_none());
        // Too large for the cache (over 1/8 of the limit).
        db.put("big", &entry(5000), 4_000_000).unwrap();
        assert!(db.get("big", 4_000_001).unwrap().is_none());
        db.set_max_bytes(2_000).unwrap();
        assert!(db.total_bytes().unwrap() <= 2_000);
    }

    #[test]
    fn clears_by_time_range() {
        let mut db = HttpCacheDb::open(None, 1 << 20).unwrap();
        db.put("old", &entry(10), 1_000).unwrap();
        db.put("new", &entry(10), 5_000).unwrap();
        db.clear_since(Some(2_000)).unwrap();
        assert!(db.get("old", 6_000).unwrap().is_some());
        assert!(db.get("new", 6_000).unwrap().is_none());
        db.clear_since(None).unwrap();
        assert!(db.is_empty().unwrap());
    }

    /// The query plan of `sql`, one detail line per step.
    fn plan(db: &HttpCacheDb, sql: &str) -> String {
        let mut st = db
            .conn
            .prepare(&format!("EXPLAIN QUERY PLAN {sql}"))
            .unwrap();
        let rows = st.query_map([], |r| r.get::<_, String>(3)).unwrap();
        rows.map(Result::unwrap).collect::<Vec<_>>().join("; ")
    }

    #[test]
    fn sizes_and_eviction_order_come_from_an_index() {
        // Scanning the table reads every body (its overflow pages): with a
        // full cache each write took over 100 ms and the lookups of the
        // page being loaded waited behind it.
        let check = |db: &HttpCacheDb| {
            for sql in [TOTAL_BYTES, LRU_ORDER] {
                let p = plan(db, sql);
                assert!(p.contains("COVERING INDEX entries_lru"), "{sql}: {p}");
                assert!(!p.contains("TEMP B-TREE"), "{sql}: {p}");
            }
        };
        check(&HttpCacheDb::open(None, 1 << 20).unwrap());
        // A cache created before the index gets it.
        let dir = crate::test_dir("http-cache-upgrade");
        {
            let path = dir.join("http_cache.sqlite");
            std::fs::create_dir_all(&dir).unwrap();
            let conn = db::open(Some(&path), &MIGRATIONS[..1]).unwrap();
            let meta = rustomium_ipc::wire::encode(&CachedResponse {
                body: Vec::new(),
                ..entry(0)
            })
            .unwrap();
            conn.execute(
                "INSERT INTO entries(key, meta, body, size, stored, used) VALUES ('k', ?1, x'07', 1, 5, 5)",
                [meta],
            )
            .unwrap();
        }
        let mut db = HttpCacheDb::open(Some(&dir), 1 << 20).unwrap();
        check(&db);
        assert_eq!(db.get("k", 6).unwrap().map(|e| e.body), Some(vec![7]));
        db.put("k2", &entry(10), 7).unwrap();
        assert_eq!(db.len().unwrap(), 2);
        drop(db);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn damaged_rows_are_dropped() {
        let db = HttpCacheDb::open(None, 1 << 20).unwrap();
        db.conn
            .execute(
                "INSERT INTO entries(key, meta, body, size, stored, used) VALUES ('x', x'00ff', x'', 1, 1, 1)",
                [],
            )
            .unwrap();
        assert!(db.get("x", 2).unwrap().is_none());
        assert!(db.is_empty().unwrap());
    }
}
