//! IndexedDB storage (<https://w3c.github.io/IndexedDB/>): the SQLite
//! backend of one origin.
//!
//! Each origin has its own `indexeddb.sqlite`. Keys are stored in the
//! order-preserving encoding of [`key`], so key ranges and cursors are
//! plain `BLOB` comparisons; values are the renderer's structured clone
//! serialization ([`value`]), parsed here only to compute index keys.
//!
//! The functions here run inside a SQLite transaction opened by the
//! scheduler ([`crate::core`]): one IndexedDB transaction is one SQLite
//! transaction, so commit and abort are atomic and crash safe. Each
//! operation runs in a savepoint, so a failing request (a constraint error
//! the page handles with `preventDefault()`) leaves no partial writes.

pub mod key;
pub mod value;

use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};

use crate::protocol::{
    CursorRecord, Direction, Fetch, IdbOp, IndexSchema, KeyRange, OpResult, StoreSchema,
};

/// A key path (<https://w3c.github.io/IndexedDB/#key-path-construct>).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum KeyPath {
    /// A string (possibly empty: the value itself).
    String(String),
    /// A sequence of strings (an array key).
    Array(Vec<String>),
}

/// Schema of `indexeddb.sqlite`.
pub const MIGRATIONS: &[crate::db::Migration] = &["
CREATE TABLE databases(
    id INTEGER PRIMARY KEY,
    name TEXT NOT NULL UNIQUE,
    version INTEGER NOT NULL
);
CREATE TABLE stores(
    id INTEGER PRIMARY KEY,
    db INTEGER NOT NULL,
    name TEXT NOT NULL,
    key_path TEXT,
    auto_increment INTEGER NOT NULL,
    generator REAL NOT NULL DEFAULT 1,
    UNIQUE(db, name)
);
CREATE TABLE indexes(
    id INTEGER PRIMARY KEY,
    store INTEGER NOT NULL,
    name TEXT NOT NULL,
    key_path TEXT NOT NULL,
    is_unique INTEGER NOT NULL,
    multi_entry INTEGER NOT NULL,
    UNIQUE(store, name)
);
CREATE TABLE records(
    store INTEGER NOT NULL,
    key BLOB NOT NULL,
    value BLOB NOT NULL,
    PRIMARY KEY(store, key)
) WITHOUT ROWID;
CREATE TABLE index_records(
    idx INTEGER NOT NULL,
    key BLOB NOT NULL,
    pkey BLOB NOT NULL,
    PRIMARY KEY(idx, key, pkey)
) WITHOUT ROWID;
CREATE INDEX index_records_by_pkey ON index_records(idx, pkey);
"];

/// Largest key generator value (2^53).
const MAX_GENERATOR: f64 = 9_007_199_254_740_992.0;

/// A request failure (`DOMException` name and message).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OpError(pub String, pub String);

impl OpError {
    fn new(name: &str, message: impl Into<String>) -> OpError {
        OpError(name.to_owned(), message.into())
    }
}

impl From<rusqlite::Error> for OpError {
    fn from(e: rusqlite::Error) -> Self {
        OpError::new("UnknownError", format!("storage failure: {e}"))
    }
}

fn path_to_sql(p: &KeyPath) -> String {
    serde_json::to_string(p).unwrap_or_default()
}

fn path_from_sql(s: &str) -> Option<KeyPath> {
    serde_json::from_str(s).ok()
}

/// A store row.
#[derive(Debug, Clone)]
struct Store {
    id: i64,
    key_path: Option<KeyPath>,
    auto_increment: bool,
}

#[derive(Debug, Clone)]
struct Index {
    id: i64,
    key_path: KeyPath,
    unique: bool,
    multi_entry: bool,
}

/// The id and version of database `name`, if it exists.
pub fn database(conn: &Connection, name: &str) -> rusqlite::Result<Option<(i64, u64)>> {
    conn.query_row(
        "SELECT id, version FROM databases WHERE name = ?1",
        [name],
        |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)? as u64)),
    )
    .optional()
}

/// All databases (name, version).
pub fn databases(conn: &Connection) -> rusqlite::Result<Vec<(String, u64)>> {
    let mut st = conn.prepare("SELECT name, version FROM databases ORDER BY name")?;
    let rows = st.query_map([], |r| Ok((r.get(0)?, r.get::<_, i64>(1)? as u64)))?;
    rows.collect()
}

/// Creates database `name` at version 0 (an upgrade follows); returns its id.
pub fn create_database(conn: &Connection, name: &str) -> rusqlite::Result<i64> {
    conn.execute(
        "INSERT INTO databases(name, version) VALUES (?1, 0)",
        [name],
    )?;
    Ok(conn.last_insert_rowid())
}

/// Sets a database's version.
pub fn set_version(conn: &Connection, db: i64, version: u64) -> rusqlite::Result<()> {
    conn.execute(
        "UPDATE databases SET version = ?2 WHERE id = ?1",
        params![db, version as i64],
    )?;
    Ok(())
}

/// Deletes a database and everything in it.
pub fn delete_database(conn: &Connection, db: i64) -> rusqlite::Result<()> {
    let stores: Vec<i64> = {
        let mut st = conn.prepare("SELECT id FROM stores WHERE db = ?1")?;
        st.query_map([db], |r| r.get(0))?
            .collect::<Result<_, _>>()?
    };
    for s in stores {
        delete_store_rows(conn, s)?;
    }
    conn.execute("DELETE FROM databases WHERE id = ?1", [db])?;
    Ok(())
}

fn delete_store_rows(conn: &Connection, store: i64) -> rusqlite::Result<()> {
    conn.execute(
        "DELETE FROM index_records WHERE idx IN (SELECT id FROM indexes WHERE store = ?1)",
        [store],
    )?;
    conn.execute("DELETE FROM indexes WHERE store = ?1", [store])?;
    conn.execute("DELETE FROM records WHERE store = ?1", [store])?;
    conn.execute("DELETE FROM stores WHERE id = ?1", [store])?;
    Ok(())
}

/// The schema of database `db`.
pub fn schema(conn: &Connection, db: i64) -> rusqlite::Result<Vec<StoreSchema>> {
    let mut st = conn.prepare(
        "SELECT id, name, key_path, auto_increment FROM stores WHERE db = ?1 ORDER BY name",
    )?;
    let stores: Vec<(i64, String, Option<String>, bool)> = st
        .query_map([db], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?
        .collect::<Result<_, _>>()?;
    let mut out = Vec::new();
    for (id, name, kp, ai) in stores {
        let mut ist = conn.prepare(
            "SELECT name, key_path, is_unique, multi_entry FROM indexes WHERE store = ?1 ORDER BY name",
        )?;
        let indexes = ist
            .query_map([id], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, bool>(2)?,
                    r.get::<_, bool>(3)?,
                ))
            })?
            .collect::<Result<Vec<_>, _>>()?
            .into_iter()
            .filter_map(|(name, kp, unique, multi_entry)| {
                Some(IndexSchema {
                    name,
                    key_path: path_from_sql(&kp)?,
                    unique,
                    multi_entry,
                })
            })
            .collect();
        out.push(StoreSchema {
            name,
            key_path: kp.as_deref().and_then(path_from_sql),
            auto_increment: ai,
            indexes,
        });
    }
    Ok(out)
}

fn store(conn: &Connection, db: i64, name: &str) -> Result<Store, OpError> {
    conn.query_row(
        "SELECT id, key_path, auto_increment FROM stores WHERE db = ?1 AND name = ?2",
        params![db, name],
        |r| {
            Ok(Store {
                id: r.get(0)?,
                key_path: r
                    .get::<_, Option<String>>(1)?
                    .as_deref()
                    .and_then(path_from_sql),
                auto_increment: r.get(2)?,
            })
        },
    )
    .optional()?
    .ok_or_else(|| OpError::new("NotFoundError", format!("No object store named '{name}'.")))
}

fn indexes(conn: &Connection, store: i64) -> rusqlite::Result<Vec<Index>> {
    let mut st =
        conn.prepare("SELECT id, key_path, is_unique, multi_entry FROM indexes WHERE store = ?1")?;
    let rows = st.query_map([store], |r| {
        Ok((
            r.get::<_, i64>(0)?,
            r.get::<_, String>(1)?,
            r.get::<_, bool>(2)?,
            r.get::<_, bool>(3)?,
        ))
    })?;
    Ok(rows
        .filter_map(Result::ok)
        .filter_map(|(id, kp, unique, multi_entry)| {
            Some(Index {
                id,
                key_path: path_from_sql(&kp)?,
                unique,
                multi_entry,
            })
        })
        .collect())
}

fn index(conn: &Connection, store: i64, name: &str) -> Result<Index, OpError> {
    conn.query_row(
        "SELECT id, key_path, is_unique, multi_entry FROM indexes WHERE store = ?1 AND name = ?2",
        params![store, name],
        |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, bool>(2)?,
                r.get::<_, bool>(3)?,
            ))
        },
    )
    .optional()?
    .and_then(|(id, kp, unique, multi_entry)| {
        Some(Index {
            id,
            key_path: path_from_sql(&kp)?,
            unique,
            multi_entry,
        })
    })
    .ok_or_else(|| OpError::new("NotFoundError", format!("No index named '{name}'.")))
}

/// SQL conditions for a range on `col`, appended to `sql` with parameters.
fn range_sql(col: &str, range: &KeyRange, sql: &mut String, args: &mut Vec<Vec<u8>>) {
    if let Some(l) = &range.lower {
        sql.push_str(&format!(
            " AND {col} {} ?",
            if range.lower_open { ">" } else { ">=" }
        ));
        args.push(l.clone());
    }
    if let Some(u) = &range.upper {
        sql.push_str(&format!(
            " AND {col} {} ?",
            if range.upper_open { "<" } else { "<=" }
        ));
        args.push(u.clone());
    }
}

/// Index keys of a value for each index of a store (parsing it once).
fn index_entries(
    store: &Store,
    indexes: &[Index],
    value: &[u8],
    primary: &[u8],
) -> Vec<(i64, Vec<Vec<u8>>, bool)> {
    if indexes.is_empty() {
        return Vec::new();
    }
    let Ok(mut parsed) = value::Value::parse(value) else {
        return Vec::new();
    };
    if store.auto_increment
        && let Some(KeyPath::String(p)) = &store.key_path
        && let Some(n) = key::as_number(primary)
    {
        parsed.inject(p, n);
    }
    indexes
        .iter()
        .map(|ix| {
            (
                ix.id,
                parsed.index_keys(&ix.key_path, ix.multi_entry),
                ix.unique,
            )
        })
        .collect()
}

fn generator(conn: &Connection, store: i64) -> rusqlite::Result<f64> {
    conn.query_row("SELECT generator FROM stores WHERE id = ?1", [store], |r| {
        r.get(0)
    })
}

fn set_generator(conn: &Connection, store: i64, v: f64) -> rusqlite::Result<()> {
    conn.execute(
        "UPDATE stores SET generator = ?2 WHERE id = ?1",
        params![store, v],
    )?;
    Ok(())
}

fn put(
    conn: &Connection,
    db: i64,
    store_name: &str,
    value: &[u8],
    key: Option<&[u8]>,
    overwrite: bool,
) -> Result<OpResult, OpError> {
    let st = store(conn, db, store_name)?;
    let key = match key {
        Some(k) => {
            if st.auto_increment
                && let Some(n) = key::as_number(k)
            {
                let current = generator(conn, st.id)?;
                if n >= current {
                    set_generator(conn, st.id, (n.floor() + 1.0).min(MAX_GENERATOR + 1.0))?;
                }
            }
            k.to_vec()
        }
        None => {
            if !st.auto_increment {
                return Err(OpError::new(
                    "DataError",
                    "The object store uses out-of-line keys and has no key generator.",
                ));
            }
            let current = generator(conn, st.id)?;
            if current > MAX_GENERATOR {
                return Err(OpError::new(
                    "ConstraintError",
                    "The key generator has reached its maximum.",
                ));
            }
            set_generator(conn, st.id, current + 1.0)?;
            key::Key::number(current)
        }
    };
    let exists = conn
        .query_row(
            "SELECT 1 FROM records WHERE store = ?1 AND key = ?2",
            params![st.id, key],
            |_| Ok(()),
        )
        .optional()?
        .is_some();
    if exists && !overwrite {
        return Err(OpError::new(
            "ConstraintError",
            "A record with the key already exists in the object store.",
        ));
    }
    let ixs = indexes(conn, st.id)?;
    let entries = index_entries(&st, &ixs, value, &key);
    for (ix, keys, unique) in &entries {
        if !unique {
            continue;
        }
        for k in keys {
            let clash = conn
                .query_row(
                    "SELECT 1 FROM index_records WHERE idx = ?1 AND key = ?2 AND pkey != ?3",
                    params![ix, k, key],
                    |_| Ok(()),
                )
                .optional()?
                .is_some();
            if clash {
                return Err(OpError::new(
                    "ConstraintError",
                    "Unable to add the record: a unique index already contains its key.",
                ));
            }
        }
    }
    if exists {
        for ix in &ixs {
            conn.execute(
                "DELETE FROM index_records WHERE idx = ?1 AND pkey = ?2",
                params![ix.id, key],
            )?;
        }
    }
    conn.execute(
        "INSERT OR REPLACE INTO records(store, key, value) VALUES (?1, ?2, ?3)",
        params![st.id, key, value],
    )?;
    for (ix, keys, _) in entries {
        for k in keys {
            conn.execute(
                "INSERT OR IGNORE INTO index_records(idx, key, pkey) VALUES (?1, ?2, ?3)",
                params![ix, k, key],
            )?;
        }
    }
    Ok(OpResult::Key(key))
}

fn delete_range(conn: &Connection, st: &Store, range: &KeyRange) -> Result<(), OpError> {
    let ixs = indexes(conn, st.id)?;
    let mut cond = String::new();
    let mut args = Vec::new();
    range_sql("key", range, &mut cond, &mut args);
    let params_of = |first: i64| {
        let mut p: Vec<Box<dyn rusqlite::ToSql>> = vec![Box::new(first)];
        for a in &args {
            p.push(Box::new(a.clone()));
        }
        p
    };
    for ix in &ixs {
        let sql = format!(
            "DELETE FROM index_records WHERE idx = ? AND pkey IN (SELECT key FROM records WHERE store = {}{cond})",
            st.id
        );
        let p = params_of(ix.id);
        conn.execute(
            &sql,
            rusqlite::params_from_iter(p.iter().map(|b| b.as_ref())),
        )?;
    }
    let sql = format!("DELETE FROM records WHERE store = ?{cond}");
    let p = params_of(st.id);
    conn.execute(
        &sql,
        rusqlite::params_from_iter(p.iter().map(|b| b.as_ref())),
    )?;
    Ok(())
}

/// Rows of (key, primary key, value or empty).
type Rows = Vec<(Vec<u8>, Vec<u8>, Vec<u8>)>;

fn query_list(
    conn: &Connection,
    sql: &str,
    first: i64,
    args: &[Vec<u8>],
) -> rusqlite::Result<Rows> {
    let mut p: Vec<&dyn rusqlite::ToSql> = vec![&first];
    for a in args {
        p.push(a);
    }
    let mut st = conn.prepare(sql)?;
    let rows = st.query_map(rusqlite::params_from_iter(p), |r| {
        Ok((
            r.get::<_, Vec<u8>>(0)?,
            r.get::<_, Vec<u8>>(1)?,
            r.get::<_, Vec<u8>>(2)?,
        ))
    })?;
    rows.collect()
}

#[allow(clippy::too_many_arguments)]
fn get_all(
    conn: &Connection,
    db: i64,
    store_name: &str,
    index_name: Option<&str>,
    range: &KeyRange,
    count: u32,
    fetch: Fetch,
    direction: Direction,
) -> Result<Rows, OpError> {
    let st = store(conn, db, store_name)?;
    let desc = matches!(direction, Direction::Prev | Direction::PrevUnique);
    let order = if desc { "DESC" } else { "ASC" };
    let limit = if count == 0 {
        String::new()
    } else {
        format!(" LIMIT {count}")
    };
    let mut args = Vec::new();
    let mut cond = String::new();
    match index_name {
        None => {
            range_sql("key", range, &mut cond, &mut args);
            let col = if fetch == Fetch::Keys {
                "key, key, X''"
            } else {
                "key, key, value"
            };
            let sql = format!(
                "SELECT {col} FROM records WHERE store = ?{cond} ORDER BY key {order}{limit}"
            );
            Ok(query_list(conn, &sql, st.id, &args)?)
        }
        Some(name) => {
            let ix = index(conn, st.id, name)?;
            range_sql("i.key", range, &mut cond, &mut args);
            let col = if fetch == Fetch::Keys {
                "i.key, i.pkey, X''"
            } else {
                "i.key, i.pkey, r.value"
            };
            let unique = matches!(direction, Direction::NextUnique | Direction::PrevUnique);
            let sql = if unique {
                format!(
                    "SELECT {col} FROM index_records i JOIN records r ON r.store = {} AND r.key = i.pkey \
                     WHERE i.idx = ?{cond} AND i.pkey = (SELECT MIN(j.pkey) FROM index_records j WHERE j.idx = i.idx AND j.key = i.key) \
                     ORDER BY i.key {order}{limit}",
                    st.id
                )
            } else {
                format!(
                    "SELECT {col} FROM index_records i JOIN records r ON r.store = {} AND r.key = i.pkey \
                     WHERE i.idx = ?{cond} ORDER BY i.key {order}, i.pkey {order}{limit}",
                    st.id
                )
            };
            Ok(query_list(conn, &sql, ix.id, &args)?)
        }
    }
}

fn count(
    conn: &Connection,
    db: i64,
    store_name: &str,
    index_name: Option<&str>,
    range: &KeyRange,
) -> Result<u64, OpError> {
    let st = store(conn, db, store_name)?;
    let mut args = Vec::new();
    let mut cond = String::new();
    let (sql, first) = match index_name {
        None => {
            range_sql("key", range, &mut cond, &mut args);
            (
                format!("SELECT COUNT(*) FROM records WHERE store = ?{cond}"),
                st.id,
            )
        }
        Some(name) => {
            let ix = index(conn, st.id, name)?;
            range_sql("key", range, &mut cond, &mut args);
            (
                format!("SELECT COUNT(*) FROM index_records WHERE idx = ?{cond}"),
                ix.id,
            )
        }
    };
    let mut p: Vec<&dyn rusqlite::ToSql> = vec![&first];
    for a in &args {
        p.push(a);
    }
    let n: i64 = conn.query_row(&sql, rusqlite::params_from_iter(p), |r| r.get(0))?;
    Ok(n as u64)
}

/// One cursor step over a store or an index.
#[allow(clippy::too_many_arguments)]
fn cursor(
    conn: &Connection,
    db: i64,
    store_name: &str,
    index_name: Option<&str>,
    range: &KeyRange,
    direction: Direction,
    keys_only: bool,
    position: Option<(Vec<u8>, Vec<u8>)>,
    target: Option<Vec<u8>>,
    target_pk: Option<Vec<u8>>,
    advance: u32,
) -> Result<Option<CursorRecord>, OpError> {
    let st = store(conn, db, store_name)?;
    let ix = match index_name {
        Some(n) => Some(index(conn, st.id, n)?),
        None => None,
    };
    let forward = matches!(direction, Direction::Next | Direction::NextUnique);
    let unique = matches!(direction, Direction::NextUnique | Direction::PrevUnique);
    let (gt, ge, order) = if forward {
        (">", ">=", "ASC")
    } else {
        ("<", "<=", "DESC")
    };
    let mut pos = position;
    let mut target = target;
    let mut target_pk = target_pk;
    let mut remaining = advance.max(1);
    loop {
        // Build one query for the next record.
        let mut cond = String::new();
        let mut args: Vec<Vec<u8>> = Vec::new();
        let (table, kcol, pcol, first) = match &ix {
            None => ("records", "key", "key", st.id),
            Some(ix) => ("index_records", "key", "pkey", ix.id),
        };
        let scope = if ix.is_some() { "idx" } else { "store" };
        range_sql(kcol, range, &mut cond, &mut args);
        if let Some((k, pk)) = &pos {
            if ix.is_none() || unique {
                cond.push_str(&format!(" AND {kcol} {gt} ?"));
                args.push(k.clone());
            } else {
                cond.push_str(&format!(
                    " AND ({kcol} {gt} ? OR ({kcol} = ? AND {pcol} {gt} ?))"
                ));
                args.push(k.clone());
                args.push(k.clone());
                args.push(pk.clone());
            }
        }
        if let Some(t) = &target {
            match (&target_pk, &ix) {
                (Some(tp), Some(_)) => {
                    cond.push_str(&format!(
                        " AND ({kcol} {gt} ? OR ({kcol} = ? AND {pcol} {ge} ?))"
                    ));
                    args.push(t.clone());
                    args.push(t.clone());
                    args.push(tp.clone());
                }
                _ => {
                    cond.push_str(&format!(" AND {kcol} {ge} ?"));
                    args.push(t.clone());
                }
            }
        }
        // For unique backwards iteration the record at the highest key is
        // the one with the lowest primary key.
        let pk_order = if unique { "ASC" } else { order };
        let skip = if !unique && remaining > 1 {
            let s = remaining - 1;
            remaining = 1;
            s
        } else {
            0
        };
        let sql = if ix.is_some() && unique && !forward {
            format!(
                "SELECT {kcol}, {pcol} FROM {table} WHERE {scope} = ?1 AND {kcol} = \
                 (SELECT MAX({kcol}) FROM {table} WHERE {scope} = ?1{cond}) ORDER BY {pcol} ASC LIMIT 1",
            )
        } else {
            format!(
                "SELECT {kcol}, {pcol} FROM {table} WHERE {scope} = ?1{cond} \
                 ORDER BY {kcol} {order}, {pcol} {pk_order} LIMIT 1 OFFSET {skip}"
            )
        };
        let mut p: Vec<&dyn rusqlite::ToSql> = vec![&first];
        for a in &args {
            p.push(a);
        }
        let row: Option<(Vec<u8>, Vec<u8>)> = conn
            .query_row(&sql, rusqlite::params_from_iter(p), |r| {
                Ok((r.get(0)?, r.get(1)?))
            })
            .optional()?;
        let Some((k, pk)) = row else {
            return Ok(None);
        };
        remaining -= 1;
        target = None;
        target_pk = None;
        if remaining == 0 {
            let value = if keys_only {
                None
            } else {
                conn.query_row(
                    "SELECT value FROM records WHERE store = ?1 AND key = ?2",
                    params![st.id, pk],
                    |r| r.get(0),
                )
                .optional()?
            };
            return Ok(Some(CursorRecord {
                key: k,
                primary_key: pk,
                value,
            }));
        }
        pos = Some((k, pk));
    }
}

/// Runs one operation of a transaction on database `db`.
pub fn run(conn: &Connection, db: i64, op: &IdbOp) -> Result<OpResult, OpError> {
    conn.execute_batch("SAVEPOINT op")?;
    let result = run_inner(conn, db, op);
    match &result {
        Ok(_) => conn.execute_batch("RELEASE op")?,
        Err(_) => conn.execute_batch("ROLLBACK TO op; RELEASE op")?,
    }
    result
}

fn run_inner(conn: &Connection, db: i64, op: &IdbOp) -> Result<OpResult, OpError> {
    match op {
        IdbOp::CreateStore {
            name,
            key_path,
            auto_increment,
        } => {
            let exists = conn
                .query_row(
                    "SELECT 1 FROM stores WHERE db = ?1 AND name = ?2",
                    params![db, name],
                    |_| Ok(()),
                )
                .optional()?
                .is_some();
            if exists {
                return Err(OpError::new("ConstraintError", "The object store exists."));
            }
            conn.execute(
                "INSERT INTO stores(db, name, key_path, auto_increment) VALUES (?1, ?2, ?3, ?4)",
                params![db, name, key_path.as_ref().map(path_to_sql), auto_increment],
            )?;
            Ok(OpResult::Done)
        }
        IdbOp::DeleteStore(name) => {
            let st = store(conn, db, name)?;
            delete_store_rows(conn, st.id)?;
            Ok(OpResult::Done)
        }
        IdbOp::RenameStore(from, to) => {
            let st = store(conn, db, from)?;
            if from != to {
                conn.execute(
                    "UPDATE stores SET name = ?2 WHERE id = ?1",
                    params![st.id, to],
                )
                .map_err(|_| OpError::new("ConstraintError", "An object store has that name."))?;
            }
            Ok(OpResult::Done)
        }
        IdbOp::CreateIndex {
            store: store_name,
            name,
            key_path,
            unique,
            multi_entry,
        } => {
            let st = store(conn, db, store_name)?;
            conn.execute(
                "INSERT INTO indexes(store, name, key_path, is_unique, multi_entry) VALUES (?1, ?2, ?3, ?4, ?5)",
                params![st.id, name, path_to_sql(key_path), unique, multi_entry],
            )
            .map_err(|_| OpError::new("ConstraintError", "The index exists."))?;
            let ix = Index {
                id: conn.last_insert_rowid(),
                key_path: key_path.clone(),
                unique: *unique,
                multi_entry: *multi_entry,
            };
            // Index the existing records.
            let mut stmt = conn.prepare("SELECT key, value FROM records WHERE store = ?1")?;
            let rows = stmt.query_map([st.id], |r| {
                Ok((r.get::<_, Vec<u8>>(0)?, r.get::<_, Vec<u8>>(1)?))
            })?;
            for row in rows {
                let (pk, value) = row?;
                for (_, keys, _) in index_entries(&st, std::slice::from_ref(&ix), &value, &pk) {
                    for k in keys {
                        if ix.unique {
                            let clash = conn
                                .query_row(
                                    "SELECT 1 FROM index_records WHERE idx = ?1 AND key = ?2",
                                    params![ix.id, k],
                                    |_| Ok(()),
                                )
                                .optional()?
                                .is_some();
                            if clash {
                                return Err(OpError::new(
                                    "ConstraintError",
                                    "Existing records violate the unique index.",
                                ));
                            }
                        }
                        conn.execute(
                            "INSERT OR IGNORE INTO index_records(idx, key, pkey) VALUES (?1, ?2, ?3)",
                            params![ix.id, k, pk],
                        )?;
                    }
                }
            }
            Ok(OpResult::Done)
        }
        IdbOp::DeleteIndex(store_name, name) => {
            let st = store(conn, db, store_name)?;
            let ix = index(conn, st.id, name)?;
            conn.execute("DELETE FROM index_records WHERE idx = ?1", [ix.id])?;
            conn.execute("DELETE FROM indexes WHERE id = ?1", [ix.id])?;
            Ok(OpResult::Done)
        }
        IdbOp::RenameIndex(store_name, from, to) => {
            let st = store(conn, db, store_name)?;
            let ix = index(conn, st.id, from)?;
            if from != to {
                conn.execute(
                    "UPDATE indexes SET name = ?2 WHERE id = ?1",
                    params![ix.id, to],
                )
                .map_err(|_| OpError::new("ConstraintError", "An index has that name."))?;
            }
            Ok(OpResult::Done)
        }
        IdbOp::Put {
            store: s,
            value,
            key,
            overwrite,
        } => {
            if value::Value::parse(value).is_err() {
                return Err(OpError::new(
                    "DataCloneError",
                    "Malformed serialized value.",
                ));
            }
            put(conn, db, s, value, key.as_deref(), *overwrite)
        }
        IdbOp::Delete(s, range) => {
            let st = store(conn, db, s)?;
            delete_range(conn, &st, range)?;
            Ok(OpResult::Done)
        }
        IdbOp::Clear(s) => {
            let st = store(conn, db, s)?;
            delete_range(conn, &st, &KeyRange::default())?;
            Ok(OpResult::Done)
        }
        IdbOp::Get {
            store: s,
            index: ix,
            range,
            fetch,
        } => {
            let first = get_all(
                conn,
                db,
                s,
                ix.as_deref(),
                range,
                1,
                *fetch,
                Direction::Next,
            )?
            .into_iter()
            .next();
            Ok(match fetch {
                Fetch::Keys => OpResult::Item(first.map(|(_, pk, _)| pk)),
                _ => OpResult::Record(first.map(|(_, pk, v)| (pk, v))),
            })
        }
        IdbOp::GetAll {
            store: s,
            index: ix,
            range,
            count,
            fetch,
            direction,
        } => {
            let rows = get_all(
                conn,
                db,
                s,
                ix.as_deref(),
                range,
                *count,
                *fetch,
                *direction,
            )?;
            Ok(match fetch {
                Fetch::Values => {
                    OpResult::Records(rows.into_iter().map(|(_, pk, v)| (pk, v)).collect())
                }
                Fetch::Keys => OpResult::List(rows.into_iter().map(|(_, pk, _)| pk).collect()),
                Fetch::Records => OpResult::Triples(rows),
            })
        }
        IdbOp::Count {
            store: s,
            index: ix,
            range,
        } => Ok(OpResult::Count(count(conn, db, s, ix.as_deref(), range)?)),
        IdbOp::Cursor {
            store: s,
            index: ix,
            range,
            direction,
            keys_only,
            position,
            key,
            primary_key,
            advance,
        } => Ok(OpResult::Cursor(cursor(
            conn,
            db,
            s,
            ix.as_deref(),
            range,
            *direction,
            *keys_only,
            position.clone(),
            key.clone(),
            primary_key.clone(),
            *advance,
        )?)),
    }
}

/// Approximate bytes used by the origin's IndexedDB data.
pub fn usage(conn: &Connection) -> rusqlite::Result<u64> {
    let n: i64 = conn.query_row(
        "SELECT COALESCE(SUM(LENGTH(key) + LENGTH(value)), 0) FROM records",
        [],
        |r| r.get(0),
    )?;
    Ok(n.max(0) as u64)
}

#[cfg(test)]
mod tests {
    use super::key::Key;
    use super::value::Writer;
    use super::*;

    fn setup() -> (Connection, i64) {
        let c = crate::db::open(None, MIGRATIONS).unwrap();
        c.execute_batch("BEGIN").unwrap();
        let db = create_database(&c, "test").unwrap();
        (c, db)
    }

    fn obj(id: f64, tag: &str) -> Vec<u8> {
        let mut w = Writer::new();
        w.object(2)
            .str_payload("id")
            .number(id)
            .str_payload("tag")
            .string(tag);
        w.finish()
    }

    fn put_op(store: &str, value: Vec<u8>, key: Option<Vec<u8>>, overwrite: bool) -> IdbOp {
        IdbOp::Put {
            store: store.into(),
            value,
            key,
            overwrite,
        }
    }

    #[test]
    fn stores_records_indexes_and_cursors() {
        let (c, db) = setup();
        run(
            &c,
            db,
            &IdbOp::CreateStore {
                name: "s".into(),
                key_path: Some(KeyPath::String("id".into())),
                auto_increment: false,
            },
        )
        .unwrap();
        run(
            &c,
            db,
            &IdbOp::CreateIndex {
                store: "s".into(),
                name: "by_tag".into(),
                key_path: KeyPath::String("tag".into()),
                unique: false,
                multi_entry: false,
            },
        )
        .unwrap();
        for (i, tag) in [(1.0, "b"), (2.0, "a"), (3.0, "b")] {
            run(
                &c,
                db,
                &put_op("s", obj(i, tag), Some(Key::number(i)), false),
            )
            .unwrap();
        }
        // add() of an existing key fails and writes nothing.
        let err = run(
            &c,
            db,
            &put_op("s", obj(1.0, "z"), Some(Key::number(1.0)), false),
        );
        assert_eq!(err.unwrap_err().0, "ConstraintError");
        let count = run(
            &c,
            db,
            &IdbOp::Count {
                store: "s".into(),
                index: Some("by_tag".into()),
                range: KeyRange::only(Key::string("b")),
            },
        )
        .unwrap();
        assert_eq!(count, OpResult::Count(2));
        // Index cursor: (a,2), (b,1), (b,3).
        let mut pos = None;
        let mut seen = Vec::new();
        loop {
            let r = run(
                &c,
                db,
                &IdbOp::Cursor {
                    store: "s".into(),
                    index: Some("by_tag".into()),
                    range: KeyRange::default(),
                    direction: Direction::Next,
                    keys_only: true,
                    position: pos.clone(),
                    key: None,
                    primary_key: None,
                    advance: 1,
                },
            )
            .unwrap();
            let OpResult::Cursor(Some(rec)) = r else {
                break;
            };
            seen.push(key::as_number(&rec.primary_key).unwrap());
            pos = Some((rec.key, rec.primary_key));
        }
        assert_eq!(seen, vec![2.0, 1.0, 3.0]);
        // prevunique: b (lowest primary key 1), then a.
        let r = run(
            &c,
            db,
            &IdbOp::Cursor {
                store: "s".into(),
                index: Some("by_tag".into()),
                range: KeyRange::default(),
                direction: Direction::PrevUnique,
                keys_only: true,
                position: None,
                key: None,
                primary_key: None,
                advance: 1,
            },
        )
        .unwrap();
        let OpResult::Cursor(Some(rec)) = r else {
            panic!("no record")
        };
        assert_eq!(key::as_number(&rec.primary_key), Some(1.0));
        // Deleting a range removes index entries too.
        run(
            &c,
            db,
            &IdbOp::Delete(
                "s".into(),
                KeyRange {
                    lower: Some(Key::number(2.0)),
                    upper: None,
                    ..KeyRange::default()
                },
            ),
        )
        .unwrap();
        let count = run(
            &c,
            db,
            &IdbOp::Count {
                store: "s".into(),
                index: Some("by_tag".into()),
                range: KeyRange::default(),
            },
        )
        .unwrap();
        assert_eq!(count, OpResult::Count(1));
    }

    #[test]
    fn key_generator_and_unique_indexes() {
        let (c, db) = setup();
        run(
            &c,
            db,
            &IdbOp::CreateStore {
                name: "g".into(),
                key_path: Some(KeyPath::String("id".into())),
                auto_increment: true,
            },
        )
        .unwrap();
        run(
            &c,
            db,
            &IdbOp::CreateIndex {
                store: "g".into(),
                name: "u".into(),
                key_path: KeyPath::String("tag".into()),
                unique: true,
                multi_entry: false,
            },
        )
        .unwrap();
        let mut w = Writer::new();
        w.object(1).str_payload("tag").string("x");
        let r = run(&c, db, &put_op("g", w.finish(), None, false)).unwrap();
        assert_eq!(r, OpResult::Key(Key::number(1.0)));
        // An explicit key bumps the generator.
        run(
            &c,
            db,
            &put_op("g", obj(10.5, "y"), Some(Key::number(10.5)), false),
        )
        .unwrap();
        let mut w = Writer::new();
        w.object(1).str_payload("tag").string("z");
        let r = run(&c, db, &put_op("g", w.finish(), None, false)).unwrap();
        assert_eq!(r, OpResult::Key(Key::number(11.0)));
        // Unique violation.
        let err = run(
            &c,
            db,
            &put_op("g", obj(50.0, "x"), Some(Key::number(50.0)), true),
        );
        assert_eq!(err.unwrap_err().0, "ConstraintError");
        // The generated key was injected for indexing on the key path.
        run(
            &c,
            db,
            &IdbOp::CreateIndex {
                store: "g".into(),
                name: "by_id".into(),
                key_path: KeyPath::String("id".into()),
                unique: false,
                multi_entry: false,
            },
        )
        .unwrap();
        let count = run(
            &c,
            db,
            &IdbOp::Count {
                store: "g".into(),
                index: Some("by_id".into()),
                range: KeyRange::only(Key::number(1.0)),
            },
        )
        .unwrap();
        assert_eq!(count, OpResult::Count(1));
    }

    #[test]
    fn hostile_values_are_rejected() {
        let (c, db) = setup();
        run(
            &c,
            db,
            &IdbOp::CreateStore {
                name: "s".into(),
                key_path: None,
                auto_increment: false,
            },
        )
        .unwrap();
        let err = run(
            &c,
            db,
            &put_op("s", vec![9, 9, 9], Some(Key::number(1.0)), true),
        );
        assert_eq!(err.unwrap_err().0, "DataCloneError");
        let err = run(&c, db, &put_op("nope", obj(1.0, "x"), None, true));
        assert_eq!(err.unwrap_err().0, "NotFoundError");
    }
}
