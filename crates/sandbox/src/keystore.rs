//! Protecting secrets at rest with the OS (browser process only, never in
//! a sandboxed child; docs/design-keystore.md):
//!
//! - Windows: DPAPI in the current user's scope (`CryptProtectData`):
//!   [`protect`] / [`unprotect`] wrap the profile's keys themselves.
//! - Linux: the freedesktop Secret Service over D-Bus (GNOME Keyring,
//!   KWallet ≥ 5.97, KeePassXC), through the pure-Rust `secret-service`
//!   crate on zbus (encrypted DH session): [`SecretStore`].
//! - macOS: a generic password item in the login Keychain
//!   (`security-framework`): [`SecretStore`].
//!
//! On Linux and macOS the OS store holds one random secret per profile;
//! `rustomium_storage::safe_storage` wraps the profile's keys with it.
//! Calls may block (D-Bus round trips, an unlock prompt): callers run
//! them off the UI thread with a timeout.

use std::io;

/// Encrypts `data` so only the current user on this machine can read it.
pub fn protect(data: &[u8]) -> io::Result<Vec<u8>> {
    imp::run(data, true)
}

/// Decrypts data from [`protect`].
pub fn unprotect(data: &[u8]) -> io::Result<Vec<u8>> {
    imp::run(data, false)
}

/// Whether OS protection is available here.
pub fn available() -> bool {
    cfg!(windows)
}

#[cfg(windows)]
mod imp {
    use std::io;

    use windows_sys::Win32::Foundation::{HLOCAL, LocalFree};
    use windows_sys::Win32::Security::Cryptography::{
        CRYPT_INTEGER_BLOB, CRYPTPROTECT_UI_FORBIDDEN, CryptProtectData, CryptUnprotectData,
    };

    pub(super) fn run(data: &[u8], encrypt: bool) -> io::Result<Vec<u8>> {
        let len = u32::try_from(data.len()).map_err(|_| io::Error::other("data too large"))?;
        let input = CRYPT_INTEGER_BLOB {
            cbData: len,
            pbData: data.as_ptr().cast_mut(),
        };
        let mut output = CRYPT_INTEGER_BLOB {
            cbData: 0,
            pbData: std::ptr::null_mut(),
        };
        // SAFETY: `input` points to `len` readable bytes that outlive the
        // call (DPAPI does not write through `pbData` of the input); the
        // optional parameters are null, which the API allows; `output` is
        // a valid out-pointer that the API fills with a LocalAlloc buffer.
        let ok = unsafe {
            if encrypt {
                CryptProtectData(
                    &input,
                    std::ptr::null(),
                    std::ptr::null(),
                    std::ptr::null(),
                    std::ptr::null(),
                    CRYPTPROTECT_UI_FORBIDDEN,
                    &mut output,
                )
            } else {
                CryptUnprotectData(
                    &input,
                    std::ptr::null_mut(),
                    std::ptr::null(),
                    std::ptr::null(),
                    std::ptr::null(),
                    CRYPTPROTECT_UI_FORBIDDEN,
                    &mut output,
                )
            }
        };
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }
        if output.pbData.is_null() {
            return Ok(Vec::new());
        }
        // SAFETY: on success `output.pbData` points to `output.cbData`
        // bytes allocated by DPAPI; we copy them out and free the buffer
        // exactly once with LocalFree, as the API documents.
        let out = unsafe {
            let v = std::slice::from_raw_parts(output.pbData, output.cbData as usize).to_vec();
            LocalFree(output.pbData as HLOCAL);
            v
        };
        Ok(out)
    }
}

#[cfg(not(windows))]
mod imp {
    use std::io;

    pub(super) fn run(_data: &[u8], _encrypt: bool) -> io::Result<Vec<u8>> {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "no OS key protection on this platform",
        ))
    }
}

/// The label of the OS store item (Keychain service, Secret Service label).
pub const SAFE_STORAGE_LABEL: &str = "rustOmium Safe Storage";
/// The Secret Service `application` attribute of our items.
pub const SAFE_STORAGE_APPLICATION: &str = "rustomium";
/// The Secret Service schema attribute of our items.
pub const SAFE_STORAGE_SCHEMA: &str = "org.rustomium.SafeStorage";

/// A secret store of the OS (Secret Service on Linux, the Keychain on
/// macOS) holding small secrets by account name (a profile id).
///
/// Errors mean "not reachable now" (no session bus, no provider, a locked
/// keyring whose unlock prompt was dismissed, the Keychain refusing):
/// [`SecretStore::get`] returns `Ok(None)` only when the store answered and
/// the item is certainly not there.
#[derive(Debug, Clone, Copy)]
pub struct SecretStore {
    _private: (),
}

impl SecretStore {
    /// The OS store of this platform, if it has one (Linux, macOS).
    pub fn os() -> Option<SecretStore> {
        if cfg!(any(target_os = "linux", target_os = "macos")) {
            Some(SecretStore { _private: () })
        } else {
            None
        }
    }

    /// A short name for diagnostics (`secret-service`, `keychain`).
    pub fn name(&self) -> &'static str {
        store::NAME
    }

    /// Reads the secret stored for `account`: `Ok(None)` if the store has
    /// none (and could have shown it), `Err` if the store cannot be asked.
    pub fn get(&self, account: &str) -> io::Result<Option<Vec<u8>>> {
        store::get(account)
    }

    /// Stores (or replaces) the secret for `account`.
    pub fn put(&self, account: &str, secret: &[u8]) -> io::Result<()> {
        store::put(account, secret)
    }
}

#[cfg(target_os = "linux")]
mod store {
    //! The freedesktop Secret Service (org.freedesktop.secrets).

    use std::collections::HashMap;
    use std::io;

    use secret_service::blocking::SecretService;
    use secret_service::{EncryptionType, Error};

    use super::{SAFE_STORAGE_APPLICATION, SAFE_STORAGE_LABEL, SAFE_STORAGE_SCHEMA};

    pub(super) const NAME: &str = "secret-service";

    fn unavailable(what: &str, e: &Error) -> io::Error {
        io::Error::other(format!("Secret Service: {what}: {e}"))
    }

    fn attributes(account: &str) -> HashMap<&str, &str> {
        HashMap::from([
            ("xdg:schema", SAFE_STORAGE_SCHEMA),
            ("application", SAFE_STORAGE_APPLICATION),
            ("profile", account),
        ])
    }

    fn connect() -> io::Result<SecretService<'static>> {
        // The encrypted session, as libsecret uses by default.
        SecretService::connect(EncryptionType::Dh).map_err(|e| unavailable("connect", &e))
    }

    pub(super) fn get(account: &str) -> io::Result<Option<Vec<u8>>> {
        let ss = connect()?;
        let found = ss
            .search_items(attributes(account))
            .map_err(|e| unavailable("search", &e))?;
        if let Some(item) = found.unlocked.first() {
            return item
                .get_secret()
                .map(Some)
                .map_err(|e| unavailable("read", &e));
        }
        if let Some(item) = found.locked.first() {
            // Shows the provider's unlock prompt; dismissing it is a
            // failure for now, not a lost key.
            item.unlock().map_err(|e| unavailable("unlock", &e))?;
            return item
                .get_secret()
                .map(Some)
                .map_err(|e| unavailable("read", &e));
        }
        // Not found. Some providers (KeePassXC) leave the items of a
        // locked database out of searches: only an answer from a store
        // with every collection unlocked counts as "not there".
        let collections = ss
            .get_all_collections()
            .map_err(|e| unavailable("collections", &e))?;
        if collections.is_empty() {
            return Err(io::Error::other("Secret Service: no keyring"));
        }
        for c in &collections {
            if c.is_locked()
                .map_err(|e| unavailable("collection state", &e))?
            {
                return Err(io::Error::other(
                    "Secret Service: a keyring is locked (the key may be in it)",
                ));
            }
        }
        Ok(None)
    }

    pub(super) fn put(account: &str, secret: &[u8]) -> io::Result<()> {
        let ss = connect()?;
        let collection = match ss.get_default_collection() {
            Ok(c) => c,
            // No default keyring yet: the provider asks the user to make
            // one (as libsecret does).
            Err(_) => ss
                .create_collection("Login", "default")
                .map_err(|e| unavailable("create keyring", &e))?,
        };
        if collection
            .is_locked()
            .map_err(|e| unavailable("keyring state", &e))?
        {
            collection.unlock().map_err(|e| unavailable("unlock", &e))?;
        }
        collection
            .create_item(
                SAFE_STORAGE_LABEL,
                attributes(account),
                secret,
                true,
                "text/plain",
            )
            .map_err(|e| unavailable("store", &e))?;
        Ok(())
    }
}

#[cfg(target_os = "macos")]
mod store {
    //! A generic password in the login Keychain.

    use std::io;

    use security_framework::passwords::{PasswordOptions, generic_password, set_generic_password};

    use super::SAFE_STORAGE_LABEL;

    pub(super) const NAME: &str = "keychain";

    /// `errSecItemNotFound`.
    const ITEM_NOT_FOUND: i32 = -25300;

    pub(super) fn get(account: &str) -> io::Result<Option<Vec<u8>>> {
        match generic_password(PasswordOptions::new_generic_password(
            SAFE_STORAGE_LABEL,
            account,
        )) {
            Ok(v) => Ok(Some(v)),
            Err(e) if e.code() == ITEM_NOT_FOUND => Ok(None),
            // A locked keychain, a refused access prompt, …: not now.
            Err(e) => Err(io::Error::other(format!("Keychain: {e}"))),
        }
    }

    pub(super) fn put(account: &str, secret: &[u8]) -> io::Result<()> {
        set_generic_password(SAFE_STORAGE_LABEL, account, secret)
            .map_err(|e| io::Error::other(format!("Keychain: {e}")))
    }
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
mod store {
    use std::io;

    pub(super) const NAME: &str = "none";

    fn none() -> io::Error {
        io::Error::new(io::ErrorKind::Unsupported, "no OS secret store here")
    }

    pub(super) fn get(_account: &str) -> io::Result<Option<Vec<u8>>> {
        Err(none())
    }

    pub(super) fn put(_account: &str, _secret: &[u8]) -> io::Result<()> {
        Err(none())
    }
}

#[cfg(test)]
mod tests {
    #[test]
    #[cfg(windows)]
    fn round_trip() {
        let secret = b"0123456789abcdef0123456789abcdef";
        let sealed = super::protect(secret).unwrap();
        assert_ne!(&sealed[..], &secret[..]);
        assert_eq!(super::unprotect(&sealed).unwrap(), secret);
        assert!(super::unprotect(b"garbage").is_err());
    }

    /// The real OS store (Secret Service, Keychain). Ignored by default: it
    /// writes an item to the user's keyring. Run it in a throwaway session,
    /// e.g. on Linux under `dbus-run-session` with `gnome-keyring-daemon
    /// --unlock` and `XDG_DATA_HOME` pointing at a scratch directory.
    #[test]
    #[ignore = "uses the real OS secret store"]
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    fn os_secret_store_round_trip() {
        let store = super::SecretStore::os().unwrap();
        let account = format!("test-{}-{}", std::process::id(), store.name());
        assert_eq!(store.get(&account).unwrap(), None, "not there yet");
        store.put(&account, b"first").unwrap();
        assert_eq!(store.get(&account).unwrap().as_deref(), Some(&b"first"[..]));
        store.put(&account, b"second").unwrap();
        assert_eq!(
            store.get(&account).unwrap().as_deref(),
            Some(&b"second"[..])
        );
    }

    /// A locked keyring whose unlock prompt is dismissed is unavailable,
    /// not "not found". Ignored by default: run after storing an item for
    /// account `locked-test` and locking its collection (`secret-tool
    /// store …; secret-tool lock --collection=…`), and dismiss the prompt.
    /// (An unanswered prompt blocks the call: callers add the timeout.)
    #[test]
    #[ignore = "needs a locked keyring holding the locked-test item"]
    #[cfg(target_os = "linux")]
    fn locked_keyring_is_unavailable() {
        let store = super::SecretStore::os().unwrap();
        let r = store.get("locked-test");
        eprintln!("locked keyring: {r:?}");
        assert!(r.is_err());
        let r = store.get("never-stored");
        eprintln!("locked keyring, unknown item: {r:?}");
        assert!(r.is_err(), "a locked keyring may hide the item");
    }

    /// Without a session bus the store is unavailable (an error, never
    /// "not found"). Ignored by default: run with
    /// `DBUS_SESSION_BUS_ADDRESS=unix:path=/nonexistent`.
    #[test]
    #[ignore = "needs DBUS_SESSION_BUS_ADDRESS pointing nowhere"]
    #[cfg(target_os = "linux")]
    fn no_session_bus_is_unavailable() {
        let store = super::SecretStore::os().unwrap();
        assert!(store.get("anything").is_err());
        assert!(store.put("anything", b"x").is_err());
    }
}
