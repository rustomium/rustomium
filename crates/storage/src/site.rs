//! Per-origin `site.sqlite`: `localStorage`, the Cache API and the tree of
//! the origin private file system ([`crate::fs`]).

use rusqlite::{Connection, OptionalExtension, params};

use crate::protocol::{CacheRequest, CacheResponse, QueryOptions, Reply};

/// Schema of `site.sqlite`.
pub(crate) const MIGRATIONS: &[crate::db::Migration] = &[
    "
CREATE TABLE local_storage(
    key TEXT PRIMARY KEY,
    value TEXT NOT NULL
) WITHOUT ROWID;
CREATE TABLE meta(
    key TEXT PRIMARY KEY,
    value TEXT NOT NULL
) WITHOUT ROWID;
CREATE TABLE caches(
    id INTEGER PRIMARY KEY,
    name TEXT NOT NULL UNIQUE
);
CREATE TABLE cache_entries(
    id INTEGER PRIMARY KEY,
    cache INTEGER NOT NULL,
    url TEXT NOT NULL,
    method TEXT NOT NULL,
    request_headers TEXT NOT NULL,
    status INTEGER NOT NULL,
    status_text TEXT NOT NULL,
    response_headers TEXT NOT NULL,
    kind TEXT NOT NULL,
    response_url TEXT NOT NULL,
    body BLOB NOT NULL
);
CREATE INDEX cache_entries_by_url ON cache_entries(cache, url);
",
    crate::fs::MIGRATION,
];

/// Web Storage quota per origin and area: 5 MiB of UTF-16 code units
/// (keys plus values), as the HTML standard suggests.
pub(crate) const WEB_STORAGE_QUOTA: usize = 5 * 1024 * 1024;

/// Size of an item for the quota (UTF-16 code units).
pub(crate) fn item_size(key: &str, value: &str) -> usize {
    key.encode_utf16().count() + value.encode_utf16().count()
}

/// Loads `localStorage`.
pub(crate) fn load_local(conn: &Connection) -> rusqlite::Result<Vec<(String, String)>> {
    let mut st = conn.prepare("SELECT key, value FROM local_storage")?;
    let rows = st.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?;
    rows.collect()
}

/// Writes one item (`None`: removes it).
pub(crate) fn write_local(
    conn: &Connection,
    key: &str,
    value: Option<&str>,
) -> rusqlite::Result<()> {
    match value {
        Some(v) => conn.execute(
            "INSERT OR REPLACE INTO local_storage(key, value) VALUES (?1, ?2)",
            params![key, v],
        )?,
        None => conn.execute("DELETE FROM local_storage WHERE key = ?1", [key])?,
    };
    Ok(())
}

/// Removes every item.
pub(crate) fn clear_local(conn: &Connection) -> rusqlite::Result<()> {
    conn.execute("DELETE FROM local_storage", [])?;
    Ok(())
}

/// Reads a metadata value.
pub(crate) fn meta(conn: &Connection, key: &str) -> rusqlite::Result<Option<String>> {
    conn.query_row("SELECT value FROM meta WHERE key = ?1", [key], |r| r.get(0))
        .optional()
}

/// Writes a metadata value.
pub(crate) fn set_meta(conn: &Connection, key: &str, value: &str) -> rusqlite::Result<()> {
    conn.execute(
        "INSERT OR REPLACE INTO meta(key, value) VALUES (?1, ?2)",
        params![key, value],
    )?;
    Ok(())
}

fn headers_to_sql(h: &[(String, String)]) -> String {
    serde_json::to_string(h).unwrap_or_else(|_| "[]".into())
}

fn headers_from_sql(s: &str) -> Vec<(String, String)> {
    serde_json::from_str(s).unwrap_or_default()
}

fn cache_id(conn: &Connection, name: &str) -> rusqlite::Result<Option<i64>> {
    conn.query_row("SELECT id FROM caches WHERE name = ?1", [name], |r| {
        r.get(0)
    })
    .optional()
}

fn strip_query(url: &str) -> &str {
    url.split('?').next().unwrap_or(url)
}

fn header<'a>(list: &'a [(String, String)], name: &str) -> Option<&'a str> {
    list.iter()
        .find(|(k, _)| k.eq_ignore_ascii_case(name))
        .map(|(_, v)| v.as_str())
}

/// <https://w3c.github.io/ServiceWorker/#request-matches-cached-item-algorithm>
fn matches(
    query: &CacheRequest,
    stored: &CacheRequest,
    response: Option<&CacheResponse>,
    options: QueryOptions,
) -> bool {
    if !options.ignore_method && query.method != "GET" {
        return false;
    }
    let (q, s) = if options.ignore_search {
        (strip_query(&query.url), strip_query(&stored.url))
    } else {
        (query.url.as_str(), stored.url.as_str())
    };
    if q != s {
        return false;
    }
    if options.ignore_vary {
        return true;
    }
    let Some(response) = response else {
        return true;
    };
    let Some(vary) = header(&response.headers, "vary") else {
        return true;
    };
    for field in vary.split(',').map(str::trim).filter(|f| !f.is_empty()) {
        if field == "*" {
            return false;
        }
        if header(&query.headers, field) != header(&stored.headers, field) {
            return false;
        }
    }
    true
}

type Entry = (i64, CacheRequest, CacheResponse);

fn entries(conn: &Connection, cache: i64, with_body: bool) -> rusqlite::Result<Vec<Entry>> {
    let body = if with_body { "body" } else { "X''" };
    let mut st = conn.prepare(&format!(
        "SELECT id, url, method, request_headers, status, status_text, response_headers, kind, response_url, {body} \
         FROM cache_entries WHERE cache = ?1 ORDER BY id"
    ))?;
    let rows = st.query_map([cache], |r| {
        Ok((
            r.get(0)?,
            CacheRequest {
                url: r.get(1)?,
                method: r.get(2)?,
                headers: headers_from_sql(&r.get::<_, String>(3)?),
            },
            CacheResponse {
                status: r.get::<_, i64>(4)? as u16,
                status_text: r.get(5)?,
                headers: headers_from_sql(&r.get::<_, String>(6)?),
                kind: r.get(7)?,
                url: r.get(8)?,
                body: r.get(9)?,
            },
        ))
    })?;
    rows.collect()
}

fn query(
    conn: &Connection,
    cache: i64,
    request: Option<&CacheRequest>,
    options: QueryOptions,
    with_body: bool,
) -> rusqlite::Result<Vec<Entry>> {
    let all = entries(conn, cache, with_body)?;
    Ok(all
        .into_iter()
        .filter(|(_, req, res)| request.is_none_or(|q| matches(q, req, Some(res), options)))
        .collect())
}

fn cache_ids(conn: &Connection) -> rusqlite::Result<Vec<(i64, String)>> {
    let mut st = conn.prepare("SELECT id, name FROM caches ORDER BY id")?;
    let rows = st.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?;
    rows.collect()
}

/// Runs a Cache API operation; `quota_left` bounds the bytes a `Put` may add.
pub(crate) fn cache_op(
    conn: &Connection,
    op: &crate::protocol::CacheOp,
    quota_left: u64,
) -> rusqlite::Result<Reply> {
    use crate::protocol::CacheOp;
    let not_found = || Reply::Error("NotFoundError".into(), "The cache was deleted.".into());
    Ok(match op {
        CacheOp::Open(name) => {
            conn.execute("INSERT OR IGNORE INTO caches(name) VALUES (?1)", [name])?;
            Reply::Ok
        }
        CacheOp::Has(name) => Reply::Bool(cache_id(conn, name)?.is_some()),
        CacheOp::Delete(name) => match cache_id(conn, name)? {
            Some(id) => {
                conn.execute("DELETE FROM cache_entries WHERE cache = ?1", [id])?;
                conn.execute("DELETE FROM caches WHERE id = ?1", [id])?;
                Reply::Bool(true)
            }
            None => Reply::Bool(false),
        },
        CacheOp::Names => Reply::Strings(cache_ids(conn)?.into_iter().map(|(_, n)| n).collect()),
        CacheOp::Match {
            cache,
            request,
            options,
            first,
        } => {
            let ids = match cache {
                Some(name) => match cache_id(conn, name)? {
                    Some(id) => vec![id],
                    None if *first && request.is_some() => Vec::new(),
                    None => return Ok(not_found()),
                },
                None => cache_ids(conn)?.into_iter().map(|(id, _)| id).collect(),
            };
            let mut out = Vec::new();
            for id in ids {
                for (_, req, res) in query(conn, id, request.as_ref(), *options, true)? {
                    out.push((req, res));
                    if *first {
                        return Ok(Reply::Responses(out));
                    }
                }
            }
            Reply::Responses(out)
        }
        CacheOp::Put { cache, entries } => {
            let Some(id) = cache_id(conn, cache)? else {
                return Ok(not_found());
            };
            let bytes: u64 = entries.iter().map(|(_, r)| r.body.len() as u64 + 512).sum();
            if bytes > quota_left {
                return Ok(Reply::Error(
                    "QuotaExceededError".into(),
                    "The origin's storage quota is exceeded.".into(),
                ));
            }
            conn.execute_batch("SAVEPOINT put")?;
            let result = (|| -> rusqlite::Result<()> {
                for (req, res) in entries {
                    for (eid, _, _) in query(conn, id, Some(req), QueryOptions::default(), false)? {
                        conn.execute("DELETE FROM cache_entries WHERE id = ?1", [eid])?;
                    }
                    conn.execute(
                        "INSERT INTO cache_entries(cache, url, method, request_headers, status, status_text, response_headers, kind, response_url, body) \
                         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
                        params![
                            id,
                            req.url,
                            req.method,
                            headers_to_sql(&req.headers),
                            i64::from(res.status),
                            res.status_text,
                            headers_to_sql(&res.headers),
                            res.kind,
                            res.url,
                            res.body
                        ],
                    )?;
                }
                Ok(())
            })();
            match result {
                Ok(()) => conn.execute_batch("RELEASE put")?,
                Err(e) => {
                    conn.execute_batch("ROLLBACK TO put; RELEASE put")?;
                    return Err(e);
                }
            }
            Reply::Ok
        }
        CacheOp::DeleteEntries {
            cache,
            request,
            options,
        } => {
            let Some(id) = cache_id(conn, cache)? else {
                return Ok(Reply::Bool(false));
            };
            let found = query(conn, id, Some(request), *options, false)?;
            for (eid, _, _) in &found {
                conn.execute("DELETE FROM cache_entries WHERE id = ?1", [eid])?;
            }
            Reply::Bool(!found.is_empty())
        }
        CacheOp::Keys {
            cache,
            request,
            options,
        } => {
            let Some(id) = cache_id(conn, cache)? else {
                return Ok(not_found());
            };
            Reply::Requests(
                query(conn, id, request.as_ref(), *options, false)?
                    .into_iter()
                    .map(|(_, req, _)| req)
                    .collect(),
            )
        }
    })
}

/// Approximate bytes used by `localStorage` and the Cache API.
pub(crate) fn usage(conn: &Connection) -> rusqlite::Result<u64> {
    let local: i64 = conn.query_row(
        "SELECT COALESCE(SUM(LENGTH(key) + LENGTH(value)), 0) FROM local_storage",
        [],
        |r| r.get(0),
    )?;
    let cache: i64 = conn.query_row(
        "SELECT COALESCE(SUM(LENGTH(body) + 512), 0) FROM cache_entries",
        [],
        |r| r.get(0),
    )?;
    Ok((local + cache).max(0) as u64)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::CacheOp;

    fn req(url: &str) -> CacheRequest {
        CacheRequest {
            url: url.into(),
            method: "GET".into(),
            headers: vec![("accept".into(), "text/html".into())],
        }
    }

    fn res(body: &str, vary: Option<&str>) -> CacheResponse {
        CacheResponse {
            status: 200,
            status_text: "OK".into(),
            headers: vary
                .map(|v| vec![("vary".into(), v.into())])
                .unwrap_or_default(),
            kind: "basic".into(),
            url: String::new(),
            body: body.as_bytes().to_vec(),
        }
    }

    #[test]
    fn cache_put_match_delete() {
        let c = crate::db::open(None, MIGRATIONS).unwrap();
        cache_op(&c, &CacheOp::Open("v1".into()), u64::MAX).unwrap();
        let put = CacheOp::Put {
            cache: "v1".into(),
            entries: vec![
                (req("https://a.test/x?1"), res("one", None)),
                (req("https://a.test/y"), res("two", Some("Accept"))),
            ],
        };
        assert_eq!(cache_op(&c, &put, u64::MAX).unwrap(), Reply::Ok);
        let m = |url: &str, ignore_search: bool| {
            cache_op(
                &c,
                &CacheOp::Match {
                    cache: Some("v1".into()),
                    request: Some(req(url)),
                    options: QueryOptions {
                        ignore_search,
                        ..QueryOptions::default()
                    },
                    first: false,
                },
                u64::MAX,
            )
            .unwrap()
        };
        assert!(matches!(m("https://a.test/x?1", false), Reply::Responses(r) if r.len() == 1));
        assert!(matches!(m("https://a.test/x", false), Reply::Responses(r) if r.is_empty()));
        assert!(matches!(m("https://a.test/x", true), Reply::Responses(r) if r.len() == 1));
        // Vary: a different Accept header does not match.
        let mut other = req("https://a.test/y");
        other.headers = vec![("accept".into(), "image/png".into())];
        let r = cache_op(
            &c,
            &CacheOp::Match {
                cache: None,
                request: Some(other),
                options: QueryOptions::default(),
                first: true,
            },
            u64::MAX,
        )
        .unwrap();
        assert!(matches!(r, Reply::Responses(r) if r.is_empty()));
        // Quota.
        let big = CacheOp::Put {
            cache: "v1".into(),
            entries: vec![(req("https://a.test/z"), res("big", None))],
        };
        assert!(
            matches!(cache_op(&c, &big, 10).unwrap(), Reply::Error(n, _) if n == "QuotaExceededError")
        );
        assert_eq!(
            cache_op(&c, &CacheOp::Names, 0).unwrap(),
            Reply::Strings(vec!["v1".into()])
        );
        assert_eq!(
            cache_op(&c, &CacheOp::Delete("v1".into()), 0).unwrap(),
            Reply::Bool(true)
        );
        assert_eq!(
            cache_op(&c, &CacheOp::Has("v1".into()), 0).unwrap(),
            Reply::Bool(false)
        );
    }
}
