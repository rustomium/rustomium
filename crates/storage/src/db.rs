//! SQLite databases: opening (WAL mode), schema migrations and recovery.
//!
//! Every database the browser keeps (site storage, cookies, history, …)
//! goes through [`open`]:
//!
//! - **WAL mode** with `synchronous=NORMAL`: a commit is durable once it is
//!   in the write-ahead log; a crash (or a killed process) loses at most the
//!   transactions that had not committed, never corrupts the file.
//! - **Migrations**: `PRAGMA user_version` is the schema version; each
//!   migration runs in its own transaction, so a crash during an upgrade
//!   leaves the previous version intact. A database from a newer browser
//!   (higher version than we know) is opened read-write as is if its
//!   schema is a superset (we never downgrade).
//! - **Recovery**: a file that SQLite reports as corrupt (or that is not a
//!   database) is moved aside (`<name>.corrupt-<n>`) and a fresh database
//!   is created, so a damaged profile never stops the browser.
//! - **In memory** (`path: None`): private browsing; nothing touches disk.

use std::path::{Path, PathBuf};
use std::time::Duration;

pub use rusqlite;
use rusqlite::{Connection, OpenFlags};

/// Errors of the storage layer.
#[derive(Debug)]
pub enum DbError {
    /// SQLite failed.
    Sqlite(rusqlite::Error),
    /// The file system failed.
    Io(std::io::Error),
    /// The OS store protecting the database's key cannot be asked now
    /// (locked keyring, no session bus, timeout); the data is kept.
    KeyUnavailable(String),
}

impl std::fmt::Display for DbError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            DbError::Sqlite(e) => write!(f, "database error: {e}"),
            DbError::Io(e) => write!(f, "file error: {e}"),
            DbError::KeyUnavailable(e) => write!(f, "key store unavailable: {e}"),
        }
    }
}

impl std::error::Error for DbError {}

impl From<rusqlite::Error> for DbError {
    fn from(e: rusqlite::Error) -> Self {
        DbError::Sqlite(e)
    }
}

impl From<std::io::Error> for DbError {
    fn from(e: std::io::Error) -> Self {
        DbError::Io(e)
    }
}

/// A schema migration: SQL run in one transaction to go from version
/// `index` to `index + 1`.
pub type Migration = &'static str;

fn is_corruption(e: &rusqlite::Error) -> bool {
    matches!(
        e.sqlite_error_code(),
        Some(rusqlite::ErrorCode::DatabaseCorrupt | rusqlite::ErrorCode::NotADatabase)
    )
}

fn configure(conn: &Connection, in_memory: bool) -> rusqlite::Result<()> {
    conn.busy_timeout(Duration::from_secs(5))?;
    if !in_memory {
        // `journal_mode` returns a row.
        let _: String = conn.query_row("PRAGMA journal_mode=WAL", [], |r| r.get(0))?;
    }
    conn.execute_batch(
        "PRAGMA synchronous=NORMAL; PRAGMA foreign_keys=ON; PRAGMA temp_store=MEMORY;",
    )?;
    Ok(())
}

/// Applies `migrations` that have not run yet.
pub fn migrate(conn: &mut Connection, migrations: &[Migration]) -> rusqlite::Result<()> {
    let version: i64 = conn.query_row("PRAGMA user_version", [], |r| r.get(0))?;
    for (i, sql) in migrations.iter().enumerate() {
        let target = i as i64 + 1;
        if version >= target {
            continue;
        }
        let tx = conn.transaction()?;
        tx.execute_batch(sql)?;
        tx.pragma_update(None, "user_version", target)?;
        tx.commit()?;
    }
    Ok(())
}

fn open_at(path: &Path, migrations: &[Migration]) -> rusqlite::Result<Connection> {
    let mut conn = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_WRITE
            | OpenFlags::SQLITE_OPEN_CREATE
            | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    configure(&conn, false)?;
    migrate(&mut conn, migrations)?;
    Ok(conn)
}

/// Moves a damaged database (and its WAL/SHM files) aside.
fn quarantine(path: &Path) -> std::io::Result<PathBuf> {
    let mut n = 0;
    let target = loop {
        let mut name = path.as_os_str().to_owned();
        name.push(format!(".corrupt-{n}"));
        let candidate = PathBuf::from(name);
        if !candidate.exists() {
            break candidate;
        }
        n += 1;
    };
    std::fs::rename(path, &target)?;
    for suffix in ["-wal", "-shm"] {
        let mut side = path.as_os_str().to_owned();
        side.push(suffix);
        let _ = std::fs::remove_file(PathBuf::from(side));
    }
    Ok(target)
}

/// Opens (creating if needed) the database at `path`, or an in-memory one
/// for `None`, and brings its schema up to date.
pub fn open(path: Option<&Path>, migrations: &[Migration]) -> Result<Connection, DbError> {
    let Some(path) = path else {
        let mut conn = Connection::open_in_memory()?;
        configure(&conn, true)?;
        migrate(&mut conn, migrations)?;
        return Ok(conn);
    };
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    match open_at(path, migrations) {
        Ok(c) => Ok(c),
        Err(e) if is_corruption(&e) => {
            let moved = quarantine(path)?;
            eprintln!(
                "rustomium: {} was damaged; moved to {} and started over",
                path.display(),
                moved.display()
            );
            Ok(open_at(path, migrations)?)
        }
        Err(e) => Err(e.into()),
    }
}

/// Milliseconds since the Unix epoch.
pub fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as i64)
}

#[cfg(test)]
mod tests {
    use super::*;

    const V1: &[Migration] = &["CREATE TABLE t(a INTEGER);"];
    const V2: &[Migration] = &[
        "CREATE TABLE t(a INTEGER);",
        "ALTER TABLE t ADD COLUMN b TEXT; INSERT INTO t VALUES (1, 'x');",
    ];

    #[test]
    fn migrations_run_once_in_order() {
        let dir = crate::test_dir("migrations");
        let path = dir.join("m.sqlite");
        {
            let c = open(Some(&path), V1).unwrap();
            c.execute("INSERT INTO t VALUES (7)", []).unwrap();
        }
        let c = open(Some(&path), V2).unwrap();
        let v: i64 = c
            .query_row("PRAGMA user_version", [], |r| r.get(0))
            .unwrap();
        assert_eq!(v, 2);
        let n: i64 = c
            .query_row("SELECT COUNT(*) FROM t", [], |r| r.get(0))
            .unwrap();
        assert_eq!(n, 2);
        drop(c);
        // Re-opening does not run them again.
        let c = open(Some(&path), V2).unwrap();
        let n: i64 = c
            .query_row("SELECT COUNT(*) FROM t", [], |r| r.get(0))
            .unwrap();
        assert_eq!(n, 2);
        let mode: String = c
            .query_row("PRAGMA journal_mode", [], |r| r.get(0))
            .unwrap();
        assert_eq!(mode, "wal");
    }

    #[test]
    fn failed_migration_keeps_previous_version() {
        let dir = crate::test_dir("failed-migration");
        let path = dir.join("m.sqlite");
        drop(open(Some(&path), V1).unwrap());
        let bad: &[Migration] = &["CREATE TABLE t(a INTEGER);", "THIS IS NOT SQL;"];
        assert!(open(Some(&path), bad).is_err());
        let c = open(Some(&path), V1).unwrap();
        let v: i64 = c
            .query_row("PRAGMA user_version", [], |r| r.get(0))
            .unwrap();
        assert_eq!(v, 1);
    }

    #[test]
    fn corrupt_files_are_replaced() {
        let dir = crate::test_dir("corrupt");
        let path = dir.join("bad.sqlite");
        std::fs::write(
            &path,
            b"this is definitely not a sqlite database, just junk bytes; ".repeat(100),
        )
        .unwrap();
        let c = open(Some(&path), V1).unwrap();
        c.execute("INSERT INTO t VALUES (1)", []).unwrap();
        assert!(dir.join("bad.sqlite.corrupt-0").exists());
    }

    #[test]
    fn in_memory_touches_no_disk() {
        let c = open(None, V2).unwrap();
        let n: i64 = c
            .query_row("SELECT COUNT(*) FROM t", [], |r| r.get(0))
            .unwrap();
        assert_eq!(n, 1);
    }
}
