//! Protecting the profile's keys with an OS secret store (Secret Service on
//! Linux, the Keychain on macOS; docs/design-keystore.md).
//!
//! The OS store holds one random 256-bit secret per profile, found by a
//! random profile id. The profile's keys (`Cookies.key`, `Login Data.key`)
//! stay random keys of their own and are *wrapped* under a key derived
//! from that secret (HKDF-SHA256, then AES-256-GCM), so their files are
//! useless without the OS store, and a file-stored key moves into the OS
//! store by rewriting one small file, without re-encrypting any data.
//!
//! Key file forms:
//!
//! - 32 bytes: the key itself, in a user-only file ([`FileProtector`]'s
//!   form; used when no OS store is reachable, and by `--password-store=basic`).
//! - [`WRAPPED_LEN`] bytes: `RKW1`, the profile id (32 hex digits), a
//!   96-bit nonce and the sealed key (with the magic and id as associated data).
//!
//! What happens when ([`SafeStorage`] as a [`KeyProtector`]):
//!
//! | Key file | OS store | Result |
//! |---|---|---|
//! | none | reachable | new key, wrapped (the profile secret is made on first use) |
//! | none | not reachable | new key in a user-only file |
//! | plain | reachable | the key; the file is rewritten wrapped once the OS copy reads back the same |
//! | plain | not reachable | the key; moved on a later run |
//! | wrapped | has the secret | the key |
//! | wrapped | answered: no such secret (every keyring unlocked), or the key does not open | [`KeyError::Lost`]: the data is dropped, as with DPAPI |
//! | wrapped | not reachable now, locked, prompt dismissed, timeout, or `basic` | [`KeyError::Unavailable`]: nothing opens, nothing is dropped |
//!
//! Every call to the OS store runs on its own thread and is given up after
//! a timeout; after one failure the store is not asked again in this run,
//! so a missing keyring costs one timeout at most.
//!
//! [`FileProtector`]: crate::cookie_store::FileProtector

use std::path::Path;
use std::sync::mpsc;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use ring::aead::{AES_256_GCM, Aad, LessSafeKey, NONCE_LEN, Nonce, UnboundKey};
use ring::hkdf;
use ring::rand::{SecureRandom, SystemRandom};

use crate::cookie_store::{KeyError, KeyProtector};

/// The magic of a wrapped key file.
const MAGIC: &[u8; 4] = b"RKW1";
/// Hex digits of a profile id.
const ID_LEN: usize = 32;
/// Length of a wrapped key file.
pub const WRAPPED_LEN: usize = MAGIC.len() + ID_LEN + NONCE_LEN + 32 + 16;
/// HKDF salt of the wrapping key.
const KDF_SALT: &[u8] = b"rustOmium safe storage v1";
/// How long one call to the OS store may take by default (an unlock prompt
/// counts: the user has this long to answer it).
pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(20);

/// An OS secret store holding small secrets by account (profile id).
///
/// Calls may block (D-Bus, prompts); [`SafeStorage`] runs them on a thread
/// of their own with a timeout.
pub trait SecretBackend: Send + Sync + 'static {
    /// A short name for diagnostics (`secret-service`, `keychain`).
    fn name(&self) -> &'static str;
    /// The secret stored for `account`: `Ok(None)` only when the store
    /// answered and certainly has none; `Err` when it cannot be asked now.
    fn get(&self, account: &str) -> Result<Option<Vec<u8>>, String>;
    /// Stores (or replaces) the secret for `account`.
    fn put(&self, account: &str, secret: &[u8]) -> Result<(), String>;
}

#[derive(Default)]
struct State {
    /// The profile id (from a wrapped key file, or made on first use).
    id: Option<String>,
    /// The profile secret, once read or made.
    secret: Option<[u8; 32]>,
    /// Why the OS store is not used in this run (sticky).
    unavailable: Option<String>,
    /// A key was stored wrapped (or unwrapped) in this run.
    used: bool,
    /// A key was stored in a file for want of the OS store.
    fell_back: bool,
}

/// The [`KeyProtector`] of Linux and macOS profiles: keys wrapped under a
/// per-profile secret in an OS store, or plain user-only files without one.
pub struct SafeStorage {
    backend: Option<Arc<dyn SecretBackend>>,
    timeout: Duration,
    rng: SystemRandom,
    state: Mutex<State>,
}

impl std::fmt::Debug for SafeStorage {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SafeStorage")
            .field("backend", &self.backend.as_ref().map(|b| b.name()))
            .finish_non_exhaustive()
    }
}

/// The profile id in a wrapped key file.
fn wrapped_id(data: &[u8]) -> Option<&str> {
    if data.len() != WRAPPED_LEN || !data.starts_with(MAGIC) {
        return None;
    }
    let id = std::str::from_utf8(&data[MAGIC.len()..MAGIC.len() + ID_LEN]).ok()?;
    id.bytes().all(|b| b.is_ascii_hexdigit()).then_some(id)
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn unhex32(text: &[u8]) -> Option<[u8; 32]> {
    let text = std::str::from_utf8(text).ok()?.trim();
    if text.len() != 64 {
        return None;
    }
    let mut out = [0u8; 32];
    for (i, o) in out.iter_mut().enumerate() {
        *o = u8::from_str_radix(text.get(i * 2..i * 2 + 2)?, 16).ok()?;
    }
    Some(out)
}

fn wrapping_key(secret: &[u8; 32], id: &str) -> LessSafeKey {
    let info = [id.as_bytes()];
    let prk = hkdf::Salt::new(hkdf::HKDF_SHA256, KDF_SALT).extract(secret);
    let okm = prk
        .expand(&info, &AES_256_GCM)
        .expect("AES-256-GCM key length is a valid HKDF output length");
    LessSafeKey::new(UnboundKey::from(okm))
}

fn header(id: &str) -> Vec<u8> {
    let mut h = MAGIC.to_vec();
    h.extend_from_slice(id.as_bytes());
    h
}

impl SafeStorage {
    /// Keys in plain user-only files (`--password-store=basic`, or no OS
    /// store on this platform). Wrapped keys are not read (unavailable).
    pub fn basic() -> SafeStorage {
        SafeStorage {
            backend: None,
            timeout: DEFAULT_TIMEOUT,
            rng: SystemRandom::new(),
            state: Mutex::new(State::default()),
        }
    }

    /// Keys wrapped under a profile secret in `backend`, each call given
    /// up after `timeout`.
    pub fn new(backend: Arc<dyn SecretBackend>, timeout: Duration) -> SafeStorage {
        SafeStorage {
            backend: Some(backend),
            timeout,
            ..SafeStorage::basic()
        }
    }

    /// Takes the profile id from the first of `key_files` that is wrapped,
    /// so keys made later in this profile share its secret.
    pub fn with_profile_id_from(self, key_files: &[&Path]) -> SafeStorage {
        let id = key_files
            .iter()
            .filter_map(|p| std::fs::read(p).ok())
            .find_map(|d| wrapped_id(&d).map(str::to_owned));
        if id.is_some() {
            self.lock().id = id;
        }
        self
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// One line for `--enable-logging`: which store protects the keys.
    pub fn describe(&self) -> String {
        let st = self.lock();
        match (&self.backend, &st.unavailable) {
            (None, _) => "basic (keys in user-only files)".to_owned(),
            (Some(b), None) => format!("{} (keys wrapped by a per-profile secret)", b.name()),
            (Some(b), Some(why)) => format!(
                "{} unavailable ({why}); {}",
                b.name(),
                if st.fell_back {
                    "new keys in user-only files"
                } else {
                    "keys it protects not opened, nothing dropped"
                }
            ),
        }
    }

    /// Whether the OS store failed in this run (its keys stay unopened).
    pub fn unavailable(&self) -> Option<String> {
        self.lock().unavailable.clone()
    }

    /// Runs `f` on the backend on a thread of its own, with the timeout.
    fn call<T: Send + 'static>(
        &self,
        backend: &Arc<dyn SecretBackend>,
        f: impl FnOnce(&dyn SecretBackend) -> Result<T, String> + Send + 'static,
    ) -> Result<T, String> {
        let (tx, rx) = mpsc::channel();
        let b = Arc::clone(backend);
        std::thread::Builder::new()
            .name("keystore".into())
            .spawn(move || {
                let _ = tx.send(f(&*b));
            })
            .map_err(|e| format!("no thread: {e}"))?;
        match rx.recv_timeout(self.timeout) {
            Ok(r) => r,
            // The thread is left to finish (or hang) on its own.
            Err(mpsc::RecvTimeoutError::Timeout) => {
                Err(format!("no answer within {} s", self.timeout.as_secs_f32()))
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => Err("the call failed".into()),
        }
    }

    /// Reads the secret of `id` (cached), or `Ok(None)` if the store has
    /// none (or an unusable one). `Err`: the store cannot be asked.
    fn read_secret(
        &self,
        st: &mut State,
        backend: &Arc<dyn SecretBackend>,
        id: &str,
    ) -> Result<Option<[u8; 32]>, String> {
        if st.id.as_deref() == Some(id)
            && let Some(s) = st.secret
        {
            return Ok(Some(s));
        }
        if let Some(why) = &st.unavailable {
            return Err(why.clone());
        }
        let account = id.to_owned();
        match self.call(backend, move |b| b.get(&account)) {
            Ok(found) => {
                let secret = found.as_deref().and_then(unhex32);
                if let Some(s) = secret {
                    st.id = Some(id.to_owned());
                    st.secret = Some(s);
                }
                Ok(secret)
            }
            Err(e) => {
                st.unavailable = Some(e.clone());
                Err(e)
            }
        }
    }

    /// The secret to wrap new keys with, made and stored (then read back)
    /// on first use. `Err`: the OS store cannot be used now.
    fn current_secret(
        &self,
        st: &mut State,
        backend: &Arc<dyn SecretBackend>,
    ) -> Result<(String, [u8; 32]), String> {
        let id = match &st.id {
            Some(id) => id.clone(),
            None => {
                let mut raw = [0u8; ID_LEN / 2];
                self.rng
                    .fill(&mut raw)
                    .map_err(|_| "no randomness".to_owned())?;
                let id = hex(&raw);
                st.id = Some(id.clone());
                id
            }
        };
        if let Some(s) = self.read_secret(st, backend, &id)? {
            return Ok((id, s));
        }
        let mut secret = [0u8; 32];
        self.rng
            .fill(&mut secret)
            .map_err(|_| "no randomness".to_owned())?;
        let text = hex(&secret);
        let account = id.clone();
        let stored = self.call(backend, move |b| {
            b.put(&account, text.as_bytes())?;
            // Verify the OS copy before any key depends on it.
            match b.get(&account)?.as_deref().and_then(unhex32) {
                Some(back) if back == secret => Ok(()),
                _ => Err("the stored secret does not read back".to_owned()),
            }
        });
        if let Err(e) = stored {
            st.unavailable = Some(e.clone());
            return Err(e);
        }
        st.secret = Some(secret);
        Ok((id, secret))
    }
}

impl KeyProtector for SafeStorage {
    fn name(&self) -> &'static str {
        self.backend.as_ref().map_or("file", |b| b.name())
    }

    fn protect(&self, key: &[u8]) -> Result<Vec<u8>, String> {
        let Some(backend) = &self.backend else {
            return Ok(key.to_vec());
        };
        let mut st = self.lock();
        let (id, secret) = match self.current_secret(&mut st, backend) {
            Ok(v) => v,
            Err(_) => {
                // No OS store now: a user-only file, moved later.
                st.fell_back = true;
                return Ok(key.to_vec());
            }
        };
        let aad = header(&id);
        let mut nonce = [0u8; NONCE_LEN];
        self.rng
            .fill(&mut nonce)
            .map_err(|_| "no randomness".to_owned())?;
        let mut sealed = key.to_vec();
        wrapping_key(&secret, &id)
            .seal_in_place_append_tag(
                Nonce::assume_unique_for_key(nonce),
                Aad::from(&aad[..]),
                &mut sealed,
            )
            .map_err(|_| "cannot wrap the key".to_owned())?;
        let mut out = aad;
        out.extend_from_slice(&nonce);
        out.extend_from_slice(&sealed);
        st.used = true;
        Ok(out)
    }

    fn unprotect(&self, data: &[u8]) -> Result<Vec<u8>, KeyError> {
        let Some(id) = wrapped_id(data) else {
            return if data.len() == 32 {
                Ok(data.to_vec())
            } else {
                Err(KeyError::Lost("unknown key file format".into()))
            };
        };
        let Some(backend) = &self.backend else {
            return Err(KeyError::Unavailable(
                "the key is kept in the OS key store, which --password-store=basic does not use"
                    .into(),
            ));
        };
        let mut st = self.lock();
        let secret = match self.read_secret(&mut st, backend, id) {
            Ok(Some(s)) => s,
            Ok(None) => {
                return Err(KeyError::Lost(format!(
                    "{} has no secret for this profile",
                    backend.name()
                )));
            }
            Err(e) => return Err(KeyError::Unavailable(e)),
        };
        let aad = header(id);
        let (nonce, sealed) = data[aad.len()..].split_at(NONCE_LEN);
        let mut buf = sealed.to_vec();
        let nonce = Nonce::try_assume_unique_for_key(nonce)
            .map_err(|_| KeyError::Lost("bad nonce".into()))?;
        let plain = wrapping_key(&secret, id)
            .open_in_place(nonce, Aad::from(&aad[..]), &mut buf)
            .map_err(|_| {
                KeyError::Lost(format!(
                    "the key does not open with the secret in {}",
                    backend.name()
                ))
            })?;
        st.used = true;
        Ok(plain.to_vec())
    }

    fn wants_rewrap(&self, data: &[u8]) -> bool {
        self.backend.is_some()
            && data.len() == 32
            && wrapped_id(data).is_none()
            && self.lock().unavailable.is_none()
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::*;
    use crate::cookie_store::FileProtector;
    use crate::credential_store::CredentialStore;
    use crate::db::DbError;

    #[derive(Clone, Copy, PartialEq, Eq, Debug)]
    enum Mode {
        Up,
        Down,
        Slow,
        /// Accepts writes but forgets them (verification must catch it).
        Forgetful,
    }

    /// An in-memory OS store whose availability the test switches.
    struct Fake {
        items: Mutex<HashMap<String, Vec<u8>>>,
        mode: Mutex<Mode>,
        calls: AtomicUsize,
    }

    impl Fake {
        fn new() -> Arc<Fake> {
            Arc::new(Fake {
                items: Mutex::new(HashMap::new()),
                mode: Mutex::new(Mode::Up),
                calls: AtomicUsize::new(0),
            })
        }
        fn set(&self, m: Mode) {
            *self.mode.lock().unwrap() = m;
        }
        fn mode(&self) -> Mode {
            *self.mode.lock().unwrap()
        }
        fn len(&self) -> usize {
            self.items.lock().unwrap().len()
        }
    }

    impl SecretBackend for Fake {
        fn name(&self) -> &'static str {
            "fake"
        }
        fn get(&self, account: &str) -> Result<Option<Vec<u8>>, String> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            match self.mode() {
                Mode::Down => Err("locked".into()),
                Mode::Slow => {
                    std::thread::sleep(Duration::from_millis(500));
                    Err("late".into())
                }
                Mode::Up | Mode::Forgetful => Ok(self.items.lock().unwrap().get(account).cloned()),
            }
        }
        fn put(&self, account: &str, secret: &[u8]) -> Result<(), String> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            match self.mode() {
                Mode::Down | Mode::Slow => Err("locked".into()),
                Mode::Forgetful => Ok(()),
                Mode::Up => {
                    self.items
                        .lock()
                        .unwrap()
                        .insert(account.to_owned(), secret.to_vec());
                    Ok(())
                }
            }
        }
    }

    fn storage(fake: &Arc<Fake>, dir: &Path) -> SafeStorage {
        SafeStorage::new(fake.clone(), Duration::from_millis(100))
            .with_profile_id_from(&[&dir.join("Login Data.key"), &dir.join("Cookies.key")])
    }

    fn save(dir: &Path, p: &dyn KeyProtector) {
        CredentialStore::open(dir, p)
            .unwrap()
            .save("https://a.test", "https://a.test", "u", "hunter2", 1)
            .unwrap();
    }

    fn password(dir: &Path, p: &dyn KeyProtector) -> Result<Option<String>, DbError> {
        let s = CredentialStore::open(dir, p)?;
        let id = s.list()?.first().map(|l| l.id);
        Ok(match id {
            Some(id) => s.password(id)?,
            None => None,
        })
    }

    fn key_file(dir: &Path) -> Vec<u8> {
        std::fs::read(dir.join("Login Data.key")).unwrap()
    }

    #[test]
    fn new_profile_wraps_keys_under_one_secret() {
        let dir = crate::test_dir("safe-new");
        let fake = Fake::new();
        let s = storage(&fake, &dir);
        save(&dir, &s);
        crate::cookie_store::CookieStore::open(&dir, &s).unwrap();
        assert!(s.describe().starts_with("fake (keys wrapped"));
        let lk = key_file(&dir);
        let ck = std::fs::read(dir.join("Cookies.key")).unwrap();
        assert_eq!(lk.len(), WRAPPED_LEN);
        assert_eq!(wrapped_id(&lk), wrapped_id(&ck), "one profile id");
        assert_eq!(fake.len(), 1, "one secret per profile");
        // A later run reads it back.
        let s = storage(&fake, &dir);
        assert_eq!(password(&dir, &s).unwrap().as_deref(), Some("hunter2"));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn file_key_moves_to_the_os_store() {
        let dir = crate::test_dir("safe-migrate");
        save(&dir, &FileProtector);
        assert_eq!(key_file(&dir).len(), 32);
        let fake = Fake::new();
        let s = storage(&fake, &dir);
        assert_eq!(password(&dir, &s).unwrap().as_deref(), Some("hunter2"));
        assert_eq!(key_file(&dir).len(), WRAPPED_LEN, "file now wrapped");
        assert_eq!(fake.len(), 1);
        // A later run opens the wrapped key.
        let s = storage(&fake, &dir);
        assert_eq!(password(&dir, &s).unwrap().as_deref(), Some("hunter2"));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn file_key_stays_until_the_os_copy_reads_back() {
        let dir = crate::test_dir("safe-migrate-verify");
        save(&dir, &FileProtector);
        let before = key_file(&dir);
        let fake = Fake::new();
        fake.set(Mode::Forgetful);
        let s = storage(&fake, &dir);
        assert_eq!(password(&dir, &s).unwrap().as_deref(), Some("hunter2"));
        assert_eq!(key_file(&dir), before, "unverified: plain file kept");
        // Store unreachable: also kept.
        fake.set(Mode::Down);
        let s = storage(&fake, &dir);
        assert_eq!(password(&dir, &s).unwrap().as_deref(), Some("hunter2"));
        assert_eq!(key_file(&dir), before);
        // Reachable on a later run: moved.
        fake.set(Mode::Up);
        let s = storage(&fake, &dir);
        assert_eq!(password(&dir, &s).unwrap().as_deref(), Some("hunter2"));
        assert_eq!(key_file(&dir).len(), WRAPPED_LEN);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn no_store_at_creation_falls_back_to_a_file() {
        let dir = crate::test_dir("safe-fallback");
        let fake = Fake::new();
        fake.set(Mode::Down);
        let s = storage(&fake, &dir);
        save(&dir, &s);
        assert_eq!(key_file(&dir).len(), 32);
        assert!(s.describe().contains("new keys in user-only files"));
        fake.set(Mode::Up);
        let s = storage(&fake, &dir);
        assert_eq!(password(&dir, &s).unwrap().as_deref(), Some("hunter2"));
        assert_eq!(key_file(&dir).len(), WRAPPED_LEN);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn unreachable_store_keeps_wrapped_passwords() {
        let dir = crate::test_dir("safe-unavailable");
        let fake = Fake::new();
        save(&dir, &storage(&fake, &dir));
        let before = key_file(&dir);
        fake.set(Mode::Down);
        let s = storage(&fake, &dir);
        assert!(matches!(
            password(&dir, &s),
            Err(DbError::KeyUnavailable(_))
        ));
        assert!(s.unavailable().is_some());
        assert_eq!(key_file(&dir), before, "nothing rewritten");
        // basic does not read the wrapped key either, and drops nothing.
        assert!(matches!(
            password(&dir, &SafeStorage::basic()),
            Err(DbError::KeyUnavailable(_))
        ));
        fake.set(Mode::Up);
        let s = storage(&fake, &dir);
        assert_eq!(password(&dir, &s).unwrap().as_deref(), Some("hunter2"));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn timeout_is_unavailable_and_paid_once() {
        let dir = crate::test_dir("safe-timeout");
        let fake = Fake::new();
        save(&dir, &storage(&fake, &dir));
        fake.set(Mode::Slow);
        let s = storage(&fake, &dir);
        let calls = fake.calls.load(Ordering::SeqCst);
        assert!(matches!(
            password(&dir, &s),
            Err(DbError::KeyUnavailable(_))
        ));
        assert!(s.unavailable().unwrap().contains("no answer"));
        // The cookie key is not asked for again in this run.
        let _ = crate::cookie_store::CookieStore::open(&dir, &s);
        assert_eq!(fake.calls.load(Ordering::SeqCst), calls + 1);
        fake.set(Mode::Up);
        let s = storage(&fake, &dir);
        assert_eq!(password(&dir, &s).unwrap().as_deref(), Some("hunter2"));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn secret_gone_from_the_store_drops_passwords() {
        let dir = crate::test_dir("safe-lost");
        let fake = Fake::new();
        save(&dir, &storage(&fake, &dir));
        // Another machine (or the keyring item deleted): the store answers
        // that it has no such secret.
        fake.items.lock().unwrap().clear();
        let s = storage(&fake, &dir);
        assert_eq!(password(&dir, &s).unwrap(), None, "dropped");
        assert_eq!(key_file(&dir).len(), WRAPPED_LEN, "new key, wrapped");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn wrong_secret_is_lost() {
        let dir = crate::test_dir("safe-wrong");
        let fake = Fake::new();
        save(&dir, &storage(&fake, &dir));
        for v in fake.items.lock().unwrap().values_mut() {
            *v = hex(&[7u8; 32]).into_bytes();
        }
        let s = storage(&fake, &dir);
        let data = key_file(&dir);
        assert!(matches!(s.unprotect(&data), Err(KeyError::Lost(_))));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn formats() {
        assert_eq!(unhex32(hex(&[0xAB; 32]).as_bytes()), Some([0xAB; 32]));
        assert_eq!(unhex32(b"zz"), None);
        let s = SafeStorage::basic();
        assert_eq!(s.protect(&[1; 32]).unwrap(), vec![1; 32]);
        assert_eq!(s.unprotect(&[1; 32]).unwrap(), vec![1; 32]);
        assert!(matches!(s.unprotect(&[1; 5]), Err(KeyError::Lost(_))));
        assert!(!s.wants_rewrap(&[1; 32]));
    }
}
