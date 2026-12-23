//! Service worker registrations (Service Workers §3.2 "registration map"),
//! persisted per origin in the origin's `site.sqlite`.
//!
//! A registration is stored with its active (or waiting) worker's script
//! and imported scripts, so that a renderer started later for the same site
//! can run the service worker without the network (an offline reload).
//! The table is created on first use by this module (kept separate from the
//! site database migrations).
//!
//! Requests arrive as [`crate::protocol::Call::ServiceWorkers`] and are
//! checked against the renderer's site lock like every other storage call.

use rusqlite::{Connection, params};
use serde::{Deserialize, Serialize};

use crate::protocol::Reply;

/// A stored registration.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct SwRecord {
    /// The scope URL.
    pub scope: String,
    /// The script URL.
    pub script_url: String,
    /// A module service worker.
    pub module: bool,
    /// `updateViaCache` (`imports`, `all`, `none`).
    pub update_via_cache: String,
    /// When the registration was last checked for updates (ms since the
    /// epoch).
    pub last_update_check: i64,
    /// The worker's script (final URL, content type, body).
    pub script: (String, String, String),
    /// Scripts imported with `importScripts()` (URL, content type, body).
    pub imported: Vec<(String, String, String)>,
    /// Navigation preload is enabled (`NavigationPreloadManager`).
    #[serde(default)]
    pub navigation_preload: bool,
    /// The `Service-Worker-Navigation-Preload` header value (empty: the
    /// default, `true`).
    #[serde(default)]
    pub preload_header: String,
    /// The Content Security Policies of the script's response, serialized
    /// by the renderer (empty: none).
    #[serde(default)]
    pub policies: String,
}

/// A service worker registration operation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum SwOp {
    /// Every registration of the origin (answered with
    /// [`Reply::Strings`] of JSON-encoded [`SwRecord`]s).
    List,
    /// Stores (or replaces) a registration.
    Put(Box<SwRecord>),
    /// Deletes the registration with this scope.
    Delete {
        /// The scope URL.
        scope: String,
    },
    /// Records an update check.
    Touch {
        /// The scope URL.
        scope: String,
        /// When (ms since the epoch).
        last_update_check: i64,
    },
}

impl SwOp {
    /// Approximate size in bytes (for validation).
    pub fn size(&self) -> usize {
        match self {
            SwOp::List => 0,
            SwOp::Put(r) => {
                r.scope.len()
                    + r.preload_header.len()
                    + r.script_url.len()
                    + r.script.0.len()
                    + r.script.2.len()
                    + r.imported
                        .iter()
                        .map(|(u, t, b)| u.len() + t.len() + b.len())
                        .sum::<usize>()
            }
            SwOp::Delete { scope } | SwOp::Touch { scope, .. } => scope.len(),
        }
    }
}

const SCHEMA: &str = "CREATE TABLE IF NOT EXISTS service_worker_registrations(
    scope TEXT PRIMARY KEY NOT NULL,
    record TEXT NOT NULL
)";

fn ensure(conn: &Connection) -> rusqlite::Result<()> {
    conn.execute_batch(SCHEMA)
}

fn error(e: impl std::fmt::Display) -> Reply {
    Reply::Error("UnknownError".into(), e.to_string())
}

/// Runs `op` on an origin's site database. Records must belong to
/// `origin` (their scope's origin), which the caller checked against the
/// site lock.
pub(crate) fn call(conn: &Connection, origin: &str, op: SwOp) -> Reply {
    if let Err(e) = ensure(conn) {
        return error(e);
    }
    let same_origin = |url: &str| {
        rustomium_url::Url::parse(url)
            .map(|u| u.origin().ascii_serialization() == origin)
            .unwrap_or(false)
    };
    match op {
        SwOp::List => {
            let mut stmt = match conn
                .prepare("SELECT record FROM service_worker_registrations ORDER BY scope")
            {
                Ok(s) => s,
                Err(e) => return error(e),
            };
            let rows = stmt.query_map([], |r| r.get::<_, String>(0));
            match rows {
                Ok(rows) => Reply::Strings(rows.filter_map(Result::ok).collect()),
                Err(e) => error(e),
            }
        }
        SwOp::Put(record) => {
            if !same_origin(&record.scope) || !same_origin(&record.script_url) {
                return Reply::Error(
                    "SecurityError".into(),
                    "The registration does not belong to this origin.".into(),
                );
            }
            let json = match serde_json::to_string(&*record) {
                Ok(j) => j,
                Err(e) => return error(e),
            };
            match conn.execute(
                "INSERT OR REPLACE INTO service_worker_registrations(scope, record) VALUES (?1, ?2)",
                params![record.scope, json],
            ) {
                Ok(_) => Reply::Ok,
                Err(e) => error(e),
            }
        }
        SwOp::Delete { scope } => match conn.execute(
            "DELETE FROM service_worker_registrations WHERE scope = ?1",
            params![scope],
        ) {
            Ok(_) => Reply::Ok,
            Err(e) => error(e),
        },
        SwOp::Touch {
            scope,
            last_update_check,
        } => {
            let record: Option<String> = conn
                .query_row(
                    "SELECT record FROM service_worker_registrations WHERE scope = ?1",
                    params![scope],
                    |r| r.get(0),
                )
                .ok();
            let Some(mut r) = record.and_then(|j| serde_json::from_str::<SwRecord>(&j).ok()) else {
                return Reply::Ok;
            };
            r.last_update_check = last_update_check;
            match serde_json::to_string(&r) {
                Ok(j) => match conn.execute(
                    "UPDATE service_worker_registrations SET record = ?2 WHERE scope = ?1",
                    params![scope, j],
                ) {
                    Ok(_) => Reply::Ok,
                    Err(e) => error(e),
                },
                Err(e) => error(e),
            }
        }
    }
}

/// Decodes the records of a [`SwOp::List`] reply.
pub fn records(reply: &Reply) -> Vec<SwRecord> {
    match reply {
        Reply::Strings(list) => list
            .iter()
            .filter_map(|j| serde_json::from_str(j).ok())
            .collect(),
        _ => Vec::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn record(scope: &str) -> SwRecord {
        SwRecord {
            policies: String::new(),
            scope: scope.into(),
            script_url: "https://a.test/sw.js".into(),
            module: false,
            update_via_cache: "imports".into(),
            last_update_check: 1,
            script: (
                "https://a.test/sw.js".into(),
                "text/javascript".into(),
                "self.oninstall = () => {};".into(),
            ),
            imported: vec![(
                "https://a.test/lib.js".into(),
                "text/javascript".into(),
                "var x;".into(),
            )],
            navigation_preload: true,
            preload_header: "v1".into(),
        }
    }

    #[test]
    fn registrations_persist_per_origin() {
        let conn = Connection::open_in_memory().expect("db");
        let o = "https://a.test";
        assert_eq!(records(&call(&conn, o, SwOp::List)), Vec::new());
        assert_eq!(
            call(&conn, o, SwOp::Put(Box::new(record("https://a.test/")))),
            Reply::Ok
        );
        assert_eq!(
            call(&conn, o, SwOp::Put(Box::new(record("https://a.test/app/")))),
            Reply::Ok
        );
        let all = records(&call(&conn, o, SwOp::List));
        assert_eq!(all.len(), 2);
        assert_eq!(all[0], record("https://a.test/"));
        assert_eq!(
            call(
                &conn,
                o,
                SwOp::Touch {
                    scope: "https://a.test/".into(),
                    last_update_check: 99
                }
            ),
            Reply::Ok
        );
        assert_eq!(
            records(&call(&conn, o, SwOp::List))[0].last_update_check,
            99
        );
        assert_eq!(
            call(
                &conn,
                o,
                SwOp::Delete {
                    scope: "https://a.test/".into()
                }
            ),
            Reply::Ok
        );
        assert_eq!(records(&call(&conn, o, SwOp::List)).len(), 1);
        // Another origin's registration is refused.
        let mut other = record("https://b.test/");
        other.script_url = "https://b.test/sw.js".into();
        assert!(matches!(
            call(&conn, o, SwOp::Put(Box::new(other))),
            Reply::Error(n, _) if n == "SecurityError"
        ));
    }
}
