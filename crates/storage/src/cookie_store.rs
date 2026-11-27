//! The profile's cookie database (`Cookies.sqlite`): persistent cookies
//! with values encrypted at rest (docs/03-architecture-spec.md §7).
//!
//! Values are sealed with AES-256-GCM (ring). The 256-bit key is random,
//! created on first use and stored in `Cookies.key`, itself protected by a
//! pluggable [`KeyProtector`]:
//!
//! - Windows: DPAPI (`CryptProtectData`, user scope), supplied by the
//!   browser (`rustomium_sandbox::keystore`): the key file is useless to
//!   other users and on other machines.
//! - Elsewhere today: [`FileProtector`], the key stored as is in a file
//!   readable only by the user (mode 0600 on Unix). Secret Service (Linux)
//!   and the Keychain (macOS) can plug in through the same trait.
//!
//! If the key cannot be unprotected (profile copied to another account or
//! machine), stored cookies are unreadable: they are dropped and a new key
//! is made, so the user is signed out rather than locked out.

use std::path::{Path, PathBuf};

use ring::aead::{AES_256_GCM, Aad, LessSafeKey, NONCE_LEN, Nonce, UnboundKey};
use ring::rand::{SecureRandom, SystemRandom};
use rusqlite::{Connection, params};
use rustomium_net::cookies::PersistentCookie;

use crate::db::{self, DbError};

/// Protects the cookie key at rest.
pub trait KeyProtector: Send + Sync {
    /// A short name for diagnostics (`dpapi`, `file`).
    fn name(&self) -> &'static str;
    /// Wraps `key` for storage.
    fn protect(&self, key: &[u8]) -> Result<Vec<u8>, String>;
    /// Unwraps a stored key.
    fn unprotect(&self, data: &[u8]) -> Result<Vec<u8>, String>;
}

/// Stores the key unwrapped in a user-only file (the fallback).
#[derive(Debug, Default, Clone, Copy)]
pub struct FileProtector;

impl KeyProtector for FileProtector {
    fn name(&self) -> &'static str {
        "file"
    }
    fn protect(&self, key: &[u8]) -> Result<Vec<u8>, String> {
        Ok(key.to_vec())
    }
    fn unprotect(&self, data: &[u8]) -> Result<Vec<u8>, String> {
        Ok(data.to_vec())
    }
}

const MIGRATIONS: &[db::Migration] = &["
CREATE TABLE cookies(
    name TEXT NOT NULL,
    domain TEXT NOT NULL,
    host_only INTEGER NOT NULL,
    path TEXT NOT NULL,
    value BLOB NOT NULL,
    expires INTEGER NOT NULL,
    secure INTEGER NOT NULL,
    http_only INTEGER NOT NULL,
    same_site INTEGER NOT NULL,
    creation INTEGER NOT NULL,
    last_access INTEGER NOT NULL,
    PRIMARY KEY(name, domain, host_only, path)
) WITHOUT ROWID;
CREATE INDEX cookies_by_expiry ON cookies(expires);
", "
-- Partitioned (CHIPS) cookies: the top-level site they were set under.
CREATE TABLE cookies2(
    name TEXT NOT NULL,
    domain TEXT NOT NULL,
    host_only INTEGER NOT NULL,
    path TEXT NOT NULL,
    partition TEXT NOT NULL DEFAULT '',
    value BLOB NOT NULL,
    expires INTEGER NOT NULL,
    secure INTEGER NOT NULL,
    http_only INTEGER NOT NULL,
    same_site INTEGER NOT NULL,
    creation INTEGER NOT NULL,
    last_access INTEGER NOT NULL,
    PRIMARY KEY(name, domain, host_only, path, partition)
) WITHOUT ROWID;
INSERT INTO cookies2(name, domain, host_only, path, value, expires, secure, http_only, same_site, creation, last_access)
    SELECT name, domain, host_only, path, value, expires, secure, http_only, same_site, creation, last_access FROM cookies;
DROP TABLE cookies;
ALTER TABLE cookies2 RENAME TO cookies;
CREATE INDEX cookies_by_expiry ON cookies(expires);
"];

/// The associated data of a sealed value: the domain and name, and the
/// partition of a partitioned cookie (unpartitioned cookies keep the
/// original form, so existing values still open).
fn sealed_label(domain: &str, name: &str, partition: &str) -> String {
    if partition.is_empty() {
        format!("{domain}\n{name}")
    } else {
        format!("{domain}\n{name}\n{partition}")
    }
}

/// Format byte of sealed values.
const SEALED_V1: u8 = 1;

/// The cookie database of a profile.
pub struct CookieStore {
    conn: Connection,
    key: LessSafeKey,
    rng: SystemRandom,
}

impl std::fmt::Debug for CookieStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CookieStore").finish_non_exhaustive()
    }
}

pub(crate) fn write_private(path: &Path, data: &[u8]) -> std::io::Result<()> {
    let tmp = path.with_extension("tmp");
    std::fs::write(&tmp, data)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600))?;
    }
    std::fs::rename(&tmp, path)
}

/// Loads (or creates) the key in `key_path`; `Ok((key, fresh))`.
pub(crate) fn load_key(
    key_path: &Path,
    protector: &dyn KeyProtector,
    rng: &SystemRandom,
) -> Result<([u8; 32], bool), DbError> {
    if let Ok(data) = std::fs::read(key_path)
        && let Ok(raw) = protector.unprotect(&data)
        && raw.len() == 32
    {
        let mut k = [0u8; 32];
        k.copy_from_slice(&raw);
        return Ok((k, false));
    }
    let mut k = [0u8; 32];
    rng.fill(&mut k)
        .map_err(|_| DbError::Io(std::io::Error::other("no randomness")))?;
    let wrapped = protector
        .protect(&k)
        .map_err(|e| DbError::Io(std::io::Error::other(e)))?;
    write_private(key_path, &wrapped)?;
    Ok((k, true))
}

impl CookieStore {
    /// Opens `<dir>/Cookies.sqlite` with its key in `<dir>/Cookies.key`.
    pub fn open(dir: &Path, protector: &dyn KeyProtector) -> Result<CookieStore, DbError> {
        std::fs::create_dir_all(dir)?;
        let rng = SystemRandom::new();
        let (raw, fresh) = load_key(&dir.join("Cookies.key"), protector, &rng)?;
        let conn = db::open(Some(&dir.join("Cookies.sqlite")), MIGRATIONS)?;
        if fresh {
            // Values sealed with a lost key are unreadable.
            conn.execute("DELETE FROM cookies", [])?;
        }
        let key = LessSafeKey::new(
            UnboundKey::new(&AES_256_GCM, &raw)
                .map_err(|_| DbError::Io(std::io::Error::other("bad key")))?,
        );
        Ok(CookieStore { conn, key, rng })
    }

    /// The paths the store uses in `dir` (for tests and data clearing).
    pub fn files(dir: &Path) -> Vec<PathBuf> {
        [
            "Cookies.sqlite",
            "Cookies.sqlite-wal",
            "Cookies.sqlite-shm",
            "Cookies.key",
        ]
        .iter()
        .map(|f| dir.join(f))
        .collect()
    }

    fn seal(&self, plain: &str, aad: &str) -> Option<Vec<u8>> {
        let mut nonce = [0u8; NONCE_LEN];
        self.rng.fill(&mut nonce).ok()?;
        let mut buf = plain.as_bytes().to_vec();
        self.key
            .seal_in_place_append_tag(
                Nonce::assume_unique_for_key(nonce),
                Aad::from(aad.as_bytes()),
                &mut buf,
            )
            .ok()?;
        let mut out = Vec::with_capacity(1 + NONCE_LEN + buf.len());
        out.push(SEALED_V1);
        out.extend_from_slice(&nonce);
        out.extend_from_slice(&buf);
        Some(out)
    }

    fn open_sealed(&self, sealed: &[u8], aad: &str) -> Option<String> {
        if sealed.first() != Some(&SEALED_V1) || sealed.len() < 1 + NONCE_LEN {
            return None;
        }
        let mut nonce = [0u8; NONCE_LEN];
        nonce.copy_from_slice(&sealed[1..1 + NONCE_LEN]);
        let mut buf = sealed[1 + NONCE_LEN..].to_vec();
        let plain = self
            .key
            .open_in_place(
                Nonce::assume_unique_for_key(nonce),
                Aad::from(aad.as_bytes()),
                &mut buf,
            )
            .ok()?;
        String::from_utf8(plain.to_vec()).ok()
    }

    /// Unexpired cookies; expired ones (and undecryptable ones) are deleted.
    pub fn load(&self, now_ms: i64) -> Result<Vec<PersistentCookie>, DbError> {
        self.conn
            .execute("DELETE FROM cookies WHERE expires <= ?1", [now_ms])?;
        let mut st = self.conn.prepare(
            "SELECT name, domain, host_only, path, value, expires, secure, http_only, same_site, creation, last_access, partition FROM cookies",
        )?;
        let rows = st.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, bool>(2)?,
                r.get::<_, String>(3)?,
                r.get::<_, Vec<u8>>(4)?,
                r.get::<_, i64>(5)?,
                r.get::<_, bool>(6)?,
                r.get::<_, bool>(7)?,
                r.get::<_, i64>(8)?,
                r.get::<_, i64>(9)?,
                r.get::<_, i64>(10)?,
                r.get::<_, String>(11)?,
            ))
        })?;
        let mut out = Vec::new();
        for row in rows {
            let (
                name,
                domain,
                host_only,
                path,
                sealed,
                expires,
                secure,
                http_only,
                ss,
                c,
                a,
                partition,
            ) = row?;
            let Some(value) = self.open_sealed(&sealed, &sealed_label(&domain, &name, &partition))
            else {
                continue;
            };
            out.push(PersistentCookie {
                name,
                value,
                domain,
                host_only,
                path,
                expires_ms: expires,
                secure,
                http_only,
                same_site: ss.clamp(0, 3) as u8,
                creation_ms: c,
                last_access_ms: a,
                partition,
            });
        }
        Ok(out)
    }

    /// Replaces the stored cookies with `cookies` (a snapshot from the
    /// network service), atomically.
    pub fn replace_all(&mut self, cookies: &[PersistentCookie]) -> Result<(), DbError> {
        let sealed: Vec<(usize, Vec<u8>)> = cookies
            .iter()
            .enumerate()
            .filter(|(_, c)| c.is_sane())
            .filter_map(|(i, c)| {
                Some((
                    i,
                    self.seal(&c.value, &sealed_label(&c.domain, &c.name, &c.partition))?,
                ))
            })
            .collect();
        let tx = self.conn.transaction()?;
        tx.execute("DELETE FROM cookies", [])?;
        {
            let mut st = tx.prepare(
                "INSERT OR REPLACE INTO cookies(name, domain, host_only, path, value, expires, secure, http_only, same_site, creation, last_access, partition) \
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)",
            )?;
            for (i, value) in sealed {
                let c = &cookies[i];
                st.execute(params![
                    c.name,
                    c.domain,
                    c.host_only,
                    c.path,
                    value,
                    c.expires_ms,
                    c.secure,
                    c.http_only,
                    i64::from(c.same_site),
                    c.creation_ms,
                    c.last_access_ms,
                    c.partition
                ])?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    /// Deletes cookies created at or after `since_ms` (all for `None`).
    pub fn clear(&self, since_ms: Option<i64>) -> Result<(), DbError> {
        match since_ms {
            None => self.conn.execute("DELETE FROM cookies", [])?,
            Some(t) => self
                .conn
                .execute("DELETE FROM cookies WHERE creation >= ?1", [t])?,
        };
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cookie(name: &str, value: &str, expires_ms: i64) -> PersistentCookie {
        PersistentCookie {
            name: name.into(),
            value: value.into(),
            domain: "example.com".into(),
            host_only: true,
            path: "/".into(),
            expires_ms,
            secure: true,
            http_only: false,
            same_site: 2,
            creation_ms: 1,
            last_access_ms: 2,
            partition: String::new(),
        }
    }

    /// A protector that XORs (stands in for DPAPI in tests).
    struct Xor;
    impl KeyProtector for Xor {
        fn name(&self) -> &'static str {
            "xor"
        }
        fn protect(&self, key: &[u8]) -> Result<Vec<u8>, String> {
            Ok(key.iter().map(|b| b ^ 0x5A).collect())
        }
        fn unprotect(&self, data: &[u8]) -> Result<Vec<u8>, String> {
            self.protect(data)
        }
    }

    #[test]
    fn values_are_encrypted_and_round_trip() {
        let dir = crate::test_dir("cookies");
        {
            let mut store = CookieStore::open(&dir, &Xor).unwrap();
            store
                .replace_all(&[
                    cookie("sid", "top-secret-value", 10_000),
                    cookie("old", "x", 5),
                ])
                .unwrap();
        }
        let raw = std::fs::read(dir.join("Cookies.sqlite")).unwrap();
        let wal = std::fs::read(dir.join("Cookies.sqlite-wal")).unwrap_or_default();
        let hay = [raw, wal].concat();
        assert!(
            !hay.windows(16).any(|w| w == b"top-secret-value"),
            "cookie values must not be stored in clear text"
        );
        let store = CookieStore::open(&dir, &Xor).unwrap();
        let loaded = store.load(100).unwrap();
        assert_eq!(loaded, vec![cookie("sid", "top-secret-value", 10_000)]);
    }

    /// Partitioned (CHIPS) cookies keep their partition, beside an
    /// ordinary cookie of the same name, domain and path.
    #[test]
    fn partitioned_cookies_round_trip() {
        let dir = crate::test_dir("cookies-partition");
        let mut p = cookie("sid", "partitioned", 10_000);
        p.partition = "https://a.test".into();
        {
            let mut store = CookieStore::open(&dir, &Xor).unwrap();
            store
                .replace_all(&[cookie("sid", "plain", 10_000), p.clone()])
                .unwrap();
        }
        let mut loaded = CookieStore::open(&dir, &Xor).unwrap().load(1).unwrap();
        loaded.sort_by(|a, b| a.partition.cmp(&b.partition));
        assert_eq!(loaded.len(), 2);
        assert_eq!(
            (loaded[0].value.as_str(), loaded[0].partition.as_str()),
            ("plain", "")
        );
        assert_eq!(loaded[1], p);
    }

    #[test]
    fn unreadable_key_drops_cookies() {
        let dir = crate::test_dir("cookies-key");
        {
            let mut store = CookieStore::open(&dir, &Xor).unwrap();
            store.replace_all(&[cookie("sid", "v", 10_000)]).unwrap();
        }
        // A protector that cannot unwrap the key (another user/machine).
        struct Broken;
        impl KeyProtector for Broken {
            fn name(&self) -> &'static str {
                "broken"
            }
            fn protect(&self, key: &[u8]) -> Result<Vec<u8>, String> {
                Ok(key.to_vec())
            }
            fn unprotect(&self, _: &[u8]) -> Result<Vec<u8>, String> {
                Err("nope".into())
            }
        }
        let store = CookieStore::open(&dir, &Broken).unwrap();
        assert!(store.load(0).unwrap().is_empty());
    }
}
