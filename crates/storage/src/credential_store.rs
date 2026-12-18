//! The profile's password database (`Login Data.sqlite`, FEA-007):
//! saved sign-ins with passwords encrypted at rest.
//!
//! Passwords are sealed with AES-256-GCM (ring) under a random 256-bit key
//! of their own (`Login Data.key`), protected like the cookie key by a
//! [`KeyProtector`]: DPAPI on Windows, a per-profile secret in the Secret
//! Service (Linux) or the Keychain (macOS) through
//! [`crate::safe_storage::SafeStorage`], a user-only file without one. The origin and username are the AEAD's
//! associated data, so a sealed password copied to another row does not
//! open. Usernames and origins are stored in the clear (they are shown in
//! lists and used for lookups, as in other browsers).
//!
//! Rows are keyed by origin (`https://accounts.example.com`) and username;
//! `site` is the scheme and registrable domain (`https://example.com`),
//! used for "other site" suggestions within the same site. Origins the
//! user chose "Never" for are kept in `never_save`.
//!
//! If the key is gone ([`KeyError::Lost`]: profile copied to another
//! account or machine, the keyring item deleted), the stored passwords are
//! unreadable and are dropped. If the OS store cannot be asked now
//! ([`KeyError::Unavailable`]: locked keyring, no session bus, timeout),
//! [`CredentialStore::open`] fails with [`DbError::KeyUnavailable`] and
//! nothing is dropped (docs/design-keystore.md).

use std::path::Path;

use ring::aead::{AES_256_GCM, Aad, LessSafeKey, NONCE_LEN, Nonce, UnboundKey};
use ring::rand::{SecureRandom, SystemRandom};
use rusqlite::{Connection, OptionalExtension, params};

#[cfg(doc)]
use crate::cookie_store::KeyError;
use crate::cookie_store::{KeyProtector, load_key};
use crate::db::{self, DbError};

const MIGRATIONS: &[db::Migration] = &["
CREATE TABLE logins(
    id INTEGER PRIMARY KEY,
    origin TEXT NOT NULL,
    site TEXT NOT NULL,
    username TEXT NOT NULL,
    password BLOB NOT NULL,
    created INTEGER NOT NULL,
    last_used INTEGER NOT NULL,
    times_used INTEGER NOT NULL DEFAULT 0,
    UNIQUE(origin, username)
);
CREATE INDEX logins_by_site ON logins(site);
CREATE TABLE never_save(origin TEXT PRIMARY KEY) WITHOUT ROWID;
"];

/// Format byte of sealed passwords.
const SEALED_V1: u8 = 1;
/// Longest username or password stored.
pub const MAX_CREDENTIAL_LEN: usize = 4096;

/// A saved sign-in, without its password.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Login {
    /// Row id.
    pub id: i64,
    /// The origin it was saved for.
    pub origin: String,
    /// Scheme and registrable domain of the origin.
    pub site: String,
    /// The username (may be empty).
    pub username: String,
    /// When it was saved (ms since the epoch).
    pub created: i64,
    /// When it was last filled or saved.
    pub last_used: i64,
    /// How often it was filled.
    pub times_used: i64,
}

/// The password database.
pub struct CredentialStore {
    conn: Connection,
    key: LessSafeKey,
    rng: SystemRandom,
}

impl std::fmt::Debug for CredentialStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CredentialStore").finish_non_exhaustive()
    }
}

fn aad(origin: &str, username: &str) -> String {
    format!("{origin}\u{0}{username}")
}

impl CredentialStore {
    /// Opens `<dir>/Login Data.sqlite` with its key in `<dir>/Login Data.key`.
    pub fn open(dir: &Path, protector: &dyn KeyProtector) -> Result<CredentialStore, DbError> {
        std::fs::create_dir_all(dir)?;
        let rng = SystemRandom::new();
        let (raw, fresh) = load_key(&dir.join("Login Data.key"), protector, &rng)?;
        let conn = db::open(Some(&dir.join("Login Data.sqlite")), MIGRATIONS)?;
        if fresh {
            // Passwords sealed with a lost key are unreadable.
            conn.execute("DELETE FROM logins", [])?;
        }
        Self::with_key(conn, &raw, rng)
    }

    /// A store in memory with a random key (tests).
    pub fn in_memory() -> Result<CredentialStore, DbError> {
        let rng = SystemRandom::new();
        let mut raw = [0u8; 32];
        rng.fill(&mut raw)
            .map_err(|_| DbError::Io(std::io::Error::other("no randomness")))?;
        Self::with_key(db::open(None, MIGRATIONS)?, &raw, rng)
    }

    fn with_key(conn: Connection, raw: &[u8; 32], rng: SystemRandom) -> Result<Self, DbError> {
        let key = LessSafeKey::new(
            UnboundKey::new(&AES_256_GCM, raw)
                .map_err(|_| DbError::Io(std::io::Error::other("bad key")))?,
        );
        Ok(CredentialStore { conn, key, rng })
    }

    fn seal(&self, plain: &str, aad: &str) -> Result<Vec<u8>, DbError> {
        let fail = || DbError::Io(std::io::Error::other("cannot encrypt"));
        let mut nonce = [0u8; NONCE_LEN];
        self.rng.fill(&mut nonce).map_err(|_| fail())?;
        let mut buf = plain.as_bytes().to_vec();
        self.key
            .seal_in_place_append_tag(
                Nonce::assume_unique_for_key(nonce),
                Aad::from(aad.as_bytes()),
                &mut buf,
            )
            .map_err(|_| fail())?;
        let mut out = Vec::with_capacity(1 + NONCE_LEN + buf.len());
        out.push(SEALED_V1);
        out.extend_from_slice(&nonce);
        out.extend_from_slice(&buf);
        Ok(out)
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

    /// Saves a sign-in (or updates the password of the same origin and
    /// username); returns its id.
    pub fn save(
        &self,
        origin: &str,
        site: &str,
        username: &str,
        password: &str,
        now_ms: i64,
    ) -> Result<i64, DbError> {
        if username.len() > MAX_CREDENTIAL_LEN
            || password.len() > MAX_CREDENTIAL_LEN
            || password.is_empty()
            || origin.len() > 2048
        {
            return Err(DbError::Io(std::io::Error::other("invalid credential")));
        }
        let sealed = self.seal(password, &aad(origin, username))?;
        self.conn.execute(
            "INSERT INTO logins(origin, site, username, password, created, last_used) VALUES (?1, ?2, ?3, ?4, ?5, ?5)
             ON CONFLICT(origin, username) DO UPDATE SET password = ?4, last_used = ?5",
            params![origin, site, username, sealed, now_ms],
        )?;
        let id = self.conn.query_row(
            "SELECT id FROM logins WHERE origin = ?1 AND username = ?2",
            params![origin, username],
            |r| r.get(0),
        )?;
        Ok(id)
    }

    fn row(r: &rusqlite::Row<'_>) -> rusqlite::Result<Login> {
        Ok(Login {
            id: r.get(0)?,
            origin: r.get(1)?,
            site: r.get(2)?,
            username: r.get(3)?,
            created: r.get(4)?,
            last_used: r.get(5)?,
            times_used: r.get(6)?,
        })
    }

    const COLUMNS: &'static str = "id, origin, site, username, created, last_used, times_used";

    /// Every saved sign-in (by origin, then username).
    pub fn list(&self) -> Result<Vec<Login>, DbError> {
        let mut st = self.conn.prepare(&format!(
            "SELECT {} FROM logins ORDER BY origin, username",
            Self::COLUMNS
        ))?;
        let rows = st.query_map([], Self::row)?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    /// The sign-ins saved for origins of `site` (most recently used first).
    pub fn for_site(&self, site: &str) -> Result<Vec<Login>, DbError> {
        let mut st = self.conn.prepare(&format!(
            "SELECT {} FROM logins WHERE site = ?1 ORDER BY last_used DESC",
            Self::COLUMNS
        ))?;
        let rows = st.query_map([site], Self::row)?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    /// One sign-in.
    pub fn get(&self, id: i64) -> Result<Option<Login>, DbError> {
        Ok(self
            .conn
            .query_row(
                &format!("SELECT {} FROM logins WHERE id = ?1", Self::COLUMNS),
                [id],
                Self::row,
            )
            .optional()?)
    }

    /// The password of sign-in `id` (`None` if missing or unreadable).
    pub fn password(&self, id: i64) -> Result<Option<String>, DbError> {
        let row = self
            .conn
            .query_row(
                "SELECT origin, username, password FROM logins WHERE id = ?1",
                [id],
                |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, Vec<u8>>(2)?,
                    ))
                },
            )
            .optional()?;
        Ok(row.and_then(|(o, u, p)| self.open_sealed(&p, &aad(&o, &u))))
    }

    /// Records that sign-in `id` was filled.
    pub fn mark_used(&self, id: i64, now_ms: i64) -> Result<(), DbError> {
        self.conn.execute(
            "UPDATE logins SET last_used = ?2, times_used = times_used + 1 WHERE id = ?1",
            params![id, now_ms],
        )?;
        Ok(())
    }

    /// Changes the username and password of sign-in `id`.
    pub fn update(&self, id: i64, username: &str, password: &str) -> Result<(), DbError> {
        let Some(login) = self.get(id)? else {
            return Ok(());
        };
        if username.len() > MAX_CREDENTIAL_LEN
            || password.len() > MAX_CREDENTIAL_LEN
            || password.is_empty()
        {
            return Err(DbError::Io(std::io::Error::other("invalid credential")));
        }
        let sealed = self.seal(password, &aad(&login.origin, username))?;
        self.conn.execute(
            "UPDATE logins SET username = ?2, password = ?3 WHERE id = ?1",
            params![id, username, sealed],
        )?;
        Ok(())
    }

    /// Deletes sign-in `id`.
    pub fn remove(&self, id: i64) -> Result<(), DbError> {
        self.conn
            .execute("DELETE FROM logins WHERE id = ?1", [id])?;
        Ok(())
    }

    /// Never offer to save passwords for `origin`.
    pub fn set_never_save(&self, origin: &str) -> Result<(), DbError> {
        self.conn.execute(
            "INSERT OR IGNORE INTO never_save(origin) VALUES (?1)",
            [origin],
        )?;
        Ok(())
    }

    /// Whether the user chose "Never" for `origin`.
    pub fn is_never_save(&self, origin: &str) -> Result<bool, DbError> {
        Ok(self
            .conn
            .query_row(
                "SELECT 1 FROM never_save WHERE origin = ?1",
                [origin],
                |_| Ok(()),
            )
            .optional()?
            .is_some())
    }

    /// The origins the user chose "Never" for.
    pub fn never_save_list(&self) -> Result<Vec<String>, DbError> {
        let mut st = self
            .conn
            .prepare("SELECT origin FROM never_save ORDER BY origin")?;
        let rows = st.query_map([], |r| r.get(0))?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    /// Removes `origin` from the "Never" list.
    pub fn remove_never_save(&self, origin: &str) -> Result<(), DbError> {
        self.conn
            .execute("DELETE FROM never_save WHERE origin = ?1", [origin])?;
        Ok(())
    }

    /// The raw sealed password of `id` (tests: it must not contain the
    /// plaintext).
    #[cfg(test)]
    fn sealed(&self, id: i64) -> Vec<u8> {
        self.conn
            .query_row("SELECT password FROM logins WHERE id = ?1", [id], |r| {
                r.get(0)
            })
            .unwrap()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cookie_store::FileProtector;

    #[test]
    fn passwords_are_encrypted_and_round_trip() {
        let dir = crate::test_dir("logins");
        let id = {
            let s = CredentialStore::open(&dir, &FileProtector).unwrap();
            let id = s
                .save(
                    "https://a.example.com",
                    "https://example.com",
                    "ann",
                    "hunter2!",
                    10,
                )
                .unwrap();
            assert!(!s.sealed(id).windows(8).any(|w| w == b"hunter2!"));
            id
        };
        let s = CredentialStore::open(&dir, &FileProtector).unwrap();
        assert_eq!(s.password(id).unwrap().as_deref(), Some("hunter2!"));
        // Same origin and username: the password is updated, not duplicated.
        let id2 = s
            .save(
                "https://a.example.com",
                "https://example.com",
                "ann",
                "new-pass",
                20,
            )
            .unwrap();
        assert_eq!(id, id2);
        assert_eq!(s.password(id).unwrap().as_deref(), Some("new-pass"));
        s.save(
            "https://b.example.com",
            "https://example.com",
            "bob",
            "pw",
            30,
        )
        .unwrap();
        s.save("https://other.test", "https://other.test", "eve", "pw", 40)
            .unwrap();
        assert_eq!(s.list().unwrap().len(), 3);
        let site = s.for_site("https://example.com").unwrap();
        assert_eq!(site.len(), 2);
        assert_eq!(site[0].username, "bob");
        s.update(id, "ann2", "pw3").unwrap();
        assert_eq!(s.password(id).unwrap().as_deref(), Some("pw3"));
        assert_eq!(s.get(id).unwrap().unwrap().username, "ann2");
        s.mark_used(id, 50).unwrap();
        assert_eq!(s.get(id).unwrap().unwrap().times_used, 1);
        s.remove(id).unwrap();
        assert!(s.password(id).unwrap().is_none());
        drop(s);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn swapped_ciphertext_does_not_open() {
        let s = CredentialStore::in_memory().unwrap();
        let a = s
            .save("https://a.test", "https://a.test", "u", "secret-a", 1)
            .unwrap();
        let b = s
            .save("https://b.test", "https://b.test", "u", "secret-b", 1)
            .unwrap();
        let sealed_a = s.sealed(a);
        s.conn
            .execute(
                "UPDATE logins SET password = ?1 WHERE id = ?2",
                params![sealed_a, b],
            )
            .unwrap();
        assert!(s.password(b).unwrap().is_none());
    }

    #[test]
    fn never_save_list() {
        let s = CredentialStore::in_memory().unwrap();
        assert!(!s.is_never_save("https://a.test").unwrap());
        s.set_never_save("https://a.test").unwrap();
        assert!(s.is_never_save("https://a.test").unwrap());
        assert_eq!(s.never_save_list().unwrap(), ["https://a.test"]);
        s.remove_never_save("https://a.test").unwrap();
        assert!(!s.is_never_save("https://a.test").unwrap());
        assert!(
            s.save("https://a.test", "https://a.test", "u", "", 1)
                .is_err()
        );
    }

    #[test]
    fn unreadable_key_drops_passwords() {
        struct Broken;
        impl KeyProtector for Broken {
            fn name(&self) -> &'static str {
                "broken"
            }
            fn protect(&self, key: &[u8]) -> Result<Vec<u8>, String> {
                Ok(key.to_vec())
            }
            fn unprotect(&self, _: &[u8]) -> Result<Vec<u8>, crate::cookie_store::KeyError> {
                Err(crate::cookie_store::KeyError::Lost("no".into()))
            }
        }
        let dir = crate::test_dir("logins-lost-key");
        CredentialStore::open(&dir, &FileProtector)
            .unwrap()
            .save("https://a.test", "https://a.test", "u", "p", 1)
            .unwrap();
        let s = CredentialStore::open(&dir, &Broken).unwrap();
        assert!(s.list().unwrap().is_empty());
        drop(s);
        let _ = std::fs::remove_dir_all(dir);
    }
}
