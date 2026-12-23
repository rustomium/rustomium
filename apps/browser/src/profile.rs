//! The profile in the running browser: its directory and lock, the
//! storage service, persistent cookies, the HTTP disk cache, saved
//! passwords, preferences, history, bookmarks, the session log, and the
//! internal pages built from them (`rustomium://history`, `bookmarks`,
//! `downloads`, `passwords`, `settings`, `welcome`; `tasks` is in
//! `taskmgr.rs`).
//!
//! Set up once by `main` ([`init`]); private (`--incognito`) profiles keep
//! everything in memory and write nothing to disk.

use std::sync::{Arc, Mutex, OnceLock, PoisonError};

use rustomium_features::bookmarks::Bookmarks;
use rustomium_features::clear::ClearRequest;
use rustomium_features::history::History;
use rustomium_features::pages;
use rustomium_features::prefs::Prefs;
use rustomium_features::profile::{LockError, Profile, ProfileLock};
use rustomium_features::search;
use rustomium_features::session::{Previous, SessionLog};
use rustomium_net::NetClient;
use rustomium_storage::cookie_store::{CookieStore, KeyError, KeyProtector};
use rustomium_storage::credential_store::CredentialStore;
use rustomium_storage::db::DbError;
use rustomium_storage::http_cache_store::{HttpCacheDb, SharedHttpCache};
use rustomium_storage::protocol::Call;
use rustomium_storage::safe_storage::SafeStorage;
use rustomium_storage::{Config, StorageHandle};

use crate::partition::Partition;

/// DPAPI (Windows) protection of the profile's keys.
struct OsProtector;

impl KeyProtector for OsProtector {
    fn name(&self) -> &'static str {
        "dpapi"
    }
    fn protect(&self, key: &[u8]) -> Result<Vec<u8>, String> {
        rustomium_sandbox::keystore::protect(key).map_err(|e| e.to_string())
    }
    fn unprotect(&self, data: &[u8]) -> Result<Vec<u8>, KeyError> {
        // As before: a key DPAPI cannot open belongs to another user or
        // machine, and the data sealed with it is dropped.
        rustomium_sandbox::keystore::unprotect(data).map_err(|e| KeyError::Lost(e.to_string()))
    }
}

/// The OS secret store (Secret Service, Keychain) as the backend of
/// [`SafeStorage`].
#[cfg(not(windows))]
struct OsSecrets(rustomium_sandbox::keystore::SecretStore);

#[cfg(not(windows))]
impl rustomium_storage::safe_storage::SecretBackend for OsSecrets {
    fn name(&self) -> &'static str {
        self.0.name()
    }
    fn get(&self, account: &str) -> Result<Option<Vec<u8>>, String> {
        self.0.get(account).map_err(|e| e.to_string())
    }
    fn put(&self, account: &str, secret: &[u8]) -> Result<(), String> {
        self.0.put(account, secret).map_err(|e| e.to_string())
    }
}

/// `--password-store`: what protects the profile's keys at rest.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) enum PasswordStore {
    /// The OS store of the platform, else user-only files.
    #[default]
    Auto,
    /// User-only files, never the OS store (Linux, macOS).
    Basic,
    /// The platform's OS store named explicitly (`dpapi`, `secret-service`,
    /// `keychain`, Chrome's `gnome-libsecret`/`kwallet*`): as `Auto`.
    Os,
}

/// The values `--password-store` accepts here.
pub(crate) const PASSWORD_STORES: &str = if cfg!(windows) {
    "auto, dpapi"
} else if cfg!(target_os = "macos") {
    "auto, basic, keychain"
} else {
    "auto, basic, secret-service (also gnome-libsecret, kwallet, kwallet5, kwallet6)"
};

/// Parses `--password-store` (Chrome's spellings are accepted on Linux:
/// KWallet ≥ 5.97 and KeePassXC serve the Secret Service too).
pub(crate) fn parse_password_store(v: &str) -> Result<PasswordStore, String> {
    let store = match v {
        "auto" | "" => Some(PasswordStore::Auto),
        "basic" if !cfg!(windows) => Some(PasswordStore::Basic),
        "dpapi" if cfg!(windows) => Some(PasswordStore::Os),
        "keychain" if cfg!(target_os = "macos") => Some(PasswordStore::Os),
        "secret-service" | "gnome-libsecret" | "gnome-keyring" | "gnome" | "kwallet"
        | "kwallet5" | "kwallet6"
            if !cfg!(windows) && !cfg!(target_os = "macos") =>
        {
            Some(PasswordStore::Os)
        }
        _ => None,
    };
    store.ok_or_else(|| {
        format!("--password-store: {v:?} is not available here (use {PASSWORD_STORES})")
    })
}

/// The protector of the profile's keys (one per run).
enum Keys {
    Dpapi(OsProtector),
    Safe(SafeStorage),
}

impl Keys {
    fn new(dir: Option<&std::path::Path>, store: PasswordStore) -> Keys {
        if rustomium_sandbox::keystore::available() {
            return Keys::Dpapi(OsProtector);
        }
        let basic = || Keys::Safe(SafeStorage::basic());
        #[cfg(not(windows))]
        {
            use rustomium_storage::safe_storage::DEFAULT_TIMEOUT;
            let Some(os) = rustomium_sandbox::keystore::SecretStore::os() else {
                return basic();
            };
            if store == PasswordStore::Basic {
                return basic();
            }
            let timeout = std::env::var("RUSTOMIUM_KEYSTORE_TIMEOUT_MS")
                .ok()
                .and_then(|v| v.parse().ok())
                .map_or(DEFAULT_TIMEOUT, std::time::Duration::from_millis);
            let s = SafeStorage::new(std::sync::Arc::new(OsSecrets(os)), timeout);
            Keys::Safe(match dir {
                Some(d) => {
                    s.with_profile_id_from(&[&d.join("Login Data.key"), &d.join("Cookies.key")])
                }
                None => s,
            })
        }
        #[cfg(windows)]
        {
            let _ = (dir, store);
            basic()
        }
    }

    fn protector(&self) -> &dyn KeyProtector {
        match self {
            Keys::Dpapi(p) => p,
            Keys::Safe(s) => s,
        }
    }

    /// One line for `--enable-logging`.
    fn describe(&self) -> String {
        match self {
            Keys::Dpapi(_) => "dpapi".to_owned(),
            Keys::Safe(s) => s.describe(),
        }
    }
}

/// How the profile's keys are protected, chosen at startup.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct KeyOptions {
    /// `--password-store`.
    pub(crate) store: PasswordStore,
    /// `--enable-logging`: say which store is in use.
    pub(crate) logging: bool,
}

/// The note `rustomium://passwords` shows when the password store did not
/// open.
fn passwords_unavailable_note(e: &DbError) -> String {
    match e {
        DbError::KeyUnavailable(why) => format!(
            "Saved passwords are not available in this session: the system keyring \
             could not be used ({why}). Nothing was deleted; unlock the keyring and \
             restart rustOmium."
        ),
        e => format!("Saved passwords are not available: {e}"),
    }
}

/// The profile's data.
pub(crate) struct Data {
    profile: Profile,
    prefs: Mutex<Prefs>,
    history: Mutex<History>,
    bookmarks: Mutex<Bookmarks>,
    session: Mutex<SessionLog>,
    previous: Mutex<Option<Previous>>,
    storage: Option<StorageHandle>,
    cookies: Option<Arc<Mutex<CookieStore>>>,
    /// The HTTP disk cache (`<profile>/Cache`; none for private sessions).
    http_cache: Option<Arc<SharedHttpCache>>,
    /// Saved passwords (none for private sessions: they never save).
    credentials: Option<Mutex<CredentialStore>>,
    /// Why the password store did not open (shown on its page).
    credentials_note: Option<String>,
    /// One-time tokens of `rustomium://passwords` confirmations.
    tokens: Mutex<Vec<String>>,
    /// `--search-url` / `RUSTOMIUM_SEARCH_URL`: overrides the preference.
    search_override: Option<String>,
    networks: Mutex<Vec<NetClient>>,
    _lock: Option<ProfileLock>,
}

static DATA: OnceLock<Data> = OnceLock::new();

/// The profile's data (`None` before [`init`], e.g. in unit tests).
pub(crate) fn data() -> Option<&'static Data> {
    DATA.get()
}

/// Site permissions without a profile (unit tests).
static SESSION_PERMISSIONS: Mutex<Option<rustomium_features::prefs::Values>> = Mutex::new(None);
/// Bumped whenever a site permission changes (renderers get the new list).
static PERMISSIONS_VERSION: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

fn with_permissions<R>(
    f: impl FnOnce(&mut rustomium_features::prefs::Values) -> R,
    save: bool,
) -> R {
    match data() {
        Some(d) => {
            let mut prefs = lock(&d.prefs);
            let r = f(&mut prefs.values);
            if save {
                let _ = prefs.save();
            }
            r
        }
        None => {
            let mut values = SESSION_PERMISSIONS
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            f(values.get_or_insert_with(Default::default))
        }
    }
}

/// The stored decision on permission `name` for `origin` in `partition`.
/// Private windows inherit the profile's blocks but not its allows (as
/// Chrome does): their own decision if they made one, else `denied` when
/// the profile denies it. Nothing they decide is written back.
pub(crate) fn permission(partition: Partition, origin: &str, name: &str) -> Option<String> {
    if partition.is_private() {
        let own = crate::partition::with_private_permissions(|v| {
            v.permission(origin, name).map(str::to_owned)
        });
        return own.or_else(|| {
            with_permissions(|v| v.permission(origin, name).map(str::to_owned), false)
                .filter(|s| s == "denied")
        });
    }
    with_permissions(|v| v.permission(origin, name).map(str::to_owned), false)
}

/// Stores (or forgets) a decision and saves the preferences (private
/// partition: kept in memory only).
pub(crate) fn set_permission(partition: Partition, origin: &str, name: &str, state: Option<&str>) {
    if partition.is_private() {
        crate::partition::with_private_permissions(|v| v.set_permission(origin, name, state));
    } else {
        with_permissions(|v| v.set_permission(origin, name, state), true);
    }
    PERMISSIONS_VERSION.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
}

/// Every stored decision of `partition` as (origin, name, state).
pub(crate) fn permission_entries(partition: Partition) -> Vec<(String, String, String)> {
    if partition.is_private() {
        // Its own decisions, and the profile's blocks it has not decided
        // on (see `permission`).
        let mut own = crate::partition::with_private_permissions(|v| v.permission_entries());
        let inherited: Vec<_> = with_permissions(|v| v.permission_entries(), false)
            .into_iter()
            .filter(|(o, n, s)| s == "denied" && !own.iter().any(|(oo, on, _)| oo == o && on == n))
            .collect();
        own.extend(inherited);
        return own;
    }
    with_permissions(|v| v.permission_entries(), false)
}

/// Marks the permissions changed (one-time grants, WebRTC v3).
pub(crate) fn bump_permissions() {
    PERMISSIONS_VERSION.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
}

/// Changes whenever a site permission does.
pub(crate) fn permissions_version() -> u64 {
    PERMISSIONS_VERSION.load(std::sync::atomic::Ordering::Acquire)
}

/// Milliseconds since the epoch.
pub(crate) fn now() -> i64 {
    rustomium_storage::db::now_ms()
}

/// The profile directory, unless the session is private (nothing may be
/// written then).
pub(crate) fn persistent_dir() -> Option<std::path::PathBuf> {
    data().and_then(|d| d.profile.dir.clone())
}

/// The downloads folder chosen in Settings.
pub(crate) fn download_dir_pref() -> Option<String> {
    data().and_then(|d| {
        lock(&d.prefs)
            .values
            .download_dir
            .clone()
            .filter(|s| !s.trim().is_empty())
    })
}

/// The `javascript_jit` preference (`None` without a profile).
pub(crate) fn javascript_jit_pref() -> Option<bool> {
    data().map(|d| lock(&d.prefs).values.javascript_jit())
}

/// The `gpu_process` preference (`None` without a profile or when the
/// user did not choose).
pub(crate) fn gpu_process_pref() -> Option<bool> {
    data().and_then(|d| lock(&d.prefs).values.gpu_process)
}

/// "Ask where to save each file".
pub(crate) fn ask_where_to_save() -> bool {
    data().is_some_and(|d| lock(&d.prefs).values.ask_where_to_save)
}

/// Whether to offer saving passwords (never in private sessions).
pub(crate) fn offer_to_save_passwords() -> bool {
    #[cfg(test)]
    if data().is_none() {
        return test_credentials::with(|_| ()).is_some();
    }
    data().is_some_and(|d| {
        !d.profile.is_private()
            && d.credentials.is_some()
            && lock(&d.prefs).values.offer_save_passwords()
    })
}

/// Whether to fill saved passwords.
pub(crate) fn autofill_passwords() -> bool {
    #[cfg(test)]
    if data().is_none() {
        return test_credentials::with(|_| ()).is_some();
    }
    data().is_some_and(|d| d.credentials.is_some() && lock(&d.prefs).values.autofill_passwords())
}

/// Runs `f` with the password store (`None`: no store, e.g. private).
pub(crate) fn with_credentials<R>(f: impl FnOnce(&CredentialStore) -> R) -> Option<R> {
    #[cfg(test)]
    if data().is_none() {
        return test_credentials::with(f);
    }
    data()
        .and_then(|d| d.credentials.as_ref())
        .map(|c| f(&lock(c)))
}

/// A password store for unit tests (no profile is opened in tests).
#[cfg(test)]
pub(crate) mod test_credentials {
    use std::sync::Mutex;

    use rustomium_storage::credential_store::CredentialStore;

    static STORE: Mutex<Option<CredentialStore>> = Mutex::new(None);

    /// Installs (or removes) the store.
    pub(crate) fn set(store: Option<CredentialStore>) {
        *super::lock(&STORE) = store;
    }

    pub(super) fn with<R>(f: impl FnOnce(&CredentialStore) -> R) -> Option<R> {
        super::lock(&STORE).as_ref().map(f)
    }
}

/// A live network service of this profile (for downloads started from
/// internal pages).
pub(crate) fn current_net() -> Option<NetClient> {
    data().and_then(|d| {
        lock(&d.networks)
            .iter()
            .rev()
            .find(|n| n.is_alive())
            .cloned()
    })
}

/// A new one-time token for a confirmation link.
fn new_token() -> String {
    use ring::rand::SecureRandom;
    let mut bytes = [0u8; 16];
    let _ = ring::rand::SystemRandom::new().fill(&mut bytes);
    let token: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
    if let Some(d) = data() {
        let mut t = lock(&d.tokens);
        t.push(token.clone());
        let excess = t.len().saturating_sub(16);
        t.drain(..excess);
    }
    token
}

/// Uses up a one-time token; `true` if it was valid.
fn take_token(token: Option<&str>) -> bool {
    let (Some(d), Some(token)) = (data(), token) else {
        return false;
    };
    let mut t = lock(&d.tokens);
    match t.iter().position(|x| x == token) {
        Some(i) => {
            t.remove(i);
            true
        }
        None => false,
    }
}

/// Opens the profile. `search_engine` is `--search-engine` (a provider id
/// or custom template, stored as the choice), `search_override` is
/// `--search-url`. Fails if another browser uses the profile.
pub(crate) fn init(
    profile: Profile,
    search_engine: Option<&str>,
    search_override: Option<String>,
    key_options: KeyOptions,
) -> Result<(), String> {
    let lock = match &profile.dir {
        Some(dir) => Some(ProfileLock::acquire(dir).map_err(|e| match e {
            LockError::InUse(_) => format!(
                "{e}.\nClose the other rustOmium window first, or start with --profile <another dir> or --incognito."
            ),
            other => other.to_string(),
        })?),
        None => None,
    };
    let dir = profile.dir.as_deref();
    // Private sessions read the base profile's choices but never write.
    let prefs_path = profile
        .dir
        .as_ref()
        .or(profile.base.as_ref())
        .map(|d| d.join("Preferences"));
    let mut prefs = Prefs::load(prefs_path, !profile.is_private());
    if let Some(choice) = search_engine {
        prefs
            .set_search_engine(choice)
            .map_err(|e| format!("--search-engine: {e}"))?;
        prefs.values.welcome_done = true;
        let _ = prefs.save();
    }
    let history = History::open(dir).map_err(|e| e.to_string())?;
    let bookmarks = Bookmarks::open(dir).map_err(|e| e.to_string())?;
    let (session, previous) = SessionLog::open(dir);
    let storage =
        StorageHandle::launch_in_process(Config::new(dir.map(|d| d.join("Site Storage"))))
            .map_err(|e| e.to_string())
            .inspect_err(|e| eprintln!("rustomium: no storage service: {e}"))
            .ok();
    // DPAPI on Windows; a per-profile secret in the Secret Service or the
    // Keychain on Linux and macOS (user-only files without one). This runs
    // once, at profile open, before any window: calls to the OS store run
    // on their own thread with a timeout (docs/design-keystore.md).
    let keys = Keys::new(dir, key_options.store);
    let protector = keys.protector();
    let http_cache = dir.and_then(|d| {
        match HttpCacheDb::open(Some(&d.join("Cache")), prefs.values.cache_bytes()) {
            Ok(db) => Some(Arc::new(SharedHttpCache::new(db))),
            Err(e) => {
                eprintln!("rustomium: no disk cache: {e}");
                None
            }
        }
    });
    let mut credentials_note = None;
    let credentials = dir.and_then(|d| match CredentialStore::open(d, protector) {
        Ok(s) => Some(Mutex::new(s)),
        Err(e) => {
            eprintln!("rustomium: passwords will not be saved: {e}");
            credentials_note = Some(passwords_unavailable_note(&e));
            None
        }
    });
    let cookies = dir.and_then(|d| match CookieStore::open(d, protector) {
        Ok(s) => Some(Arc::new(Mutex::new(s))),
        Err(e) => {
            eprintln!("rustomium: cookies will not be saved: {e}");
            None
        }
    });
    if key_options.logging && dir.is_some() {
        eprintln!("rustomium: key storage: {}", keys.describe());
    }
    let _ = DATA.set(Data {
        profile,
        prefs: Mutex::new(prefs),
        history: Mutex::new(history),
        bookmarks: Mutex::new(bookmarks),
        session: Mutex::new(session),
        previous: Mutex::new(Some(previous)),
        storage,
        cookies,
        http_cache,
        credentials,
        credentials_note,
        tokens: Mutex::new(Vec::new()),
        search_override,
        networks: Mutex::new(Vec::new()),
        _lock: lock,
    });
    Ok(())
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The omnibox search template: `--search-url` if given, else the
/// profile's choice, else `fallback`.
pub(crate) fn search_template(fallback: &str) -> String {
    match data() {
        Some(d) => d
            .search_override
            .clone()
            .unwrap_or_else(|| lock(&d.prefs).search_template()),
        None => fallback.to_owned(),
    }
}

/// The storage service.
pub(crate) fn storage() -> Option<StorageHandle> {
    data().and_then(|d| d.storage.clone())
}

/// Loads the stored cookies into a (new) network service and saves its
/// snapshots from now on.
pub(crate) fn attach_network(net: &NetClient) {
    let Some(d) = data() else {
        return;
    };
    lock(&d.networks).push(net.clone());
    // The HTTP cache: on disk through the browser's store, or in the
    // service's memory only for private sessions.
    let memory = rustomium_net::http_cache::DEFAULT_MEMORY_CACHE_BYTES;
    if d.profile.is_private() {
        net.enable_http_cache(None, memory);
    } else if let Some(cache) = d.http_cache.clone() {
        net.enable_http_cache(Some(cache), memory);
    }
    let Some(store) = d.cookies.clone() else {
        return;
    };
    let stored = lock(&store).load(now()).unwrap_or_default();
    net.load_cookies(
        stored,
        Arc::new(move |snapshot| {
            if let Err(e) = lock(&store).replace_all(&snapshot) {
                eprintln!("rustomium: cannot save cookies: {e}");
            }
        }),
    );
}

/// Copies the session storage of tab `from` to the new tab `to` (of the
/// same partition).
pub(crate) fn clone_session(from: u64, to: u64) {
    if let Some(s) = crate::partition::storage(crate::partition::of_tab(from)) {
        s.call(Call::CloneSession { from, to });
    }
}

/// Records a committed navigation in the history.
pub(crate) fn record_visit(url: &str, title: &str) {
    if let Some(d) = data() {
        let _ = lock(&d.history).record_visit(url, title, now());
    }
}

/// The omnibox's history matches for `input` in a window of `partition`
/// (none in private sessions and private windows: they must not show
/// what was visited in normal windows).
pub(crate) fn omnibox_matches(
    input: &str,
    limit: usize,
    partition: Partition,
) -> rustomium_features::history::OmniboxMatches {
    data()
        .map(|d| {
            crate::omnibox::history_matches(
                &lock(&d.history),
                input,
                limit,
                d.profile.is_private(),
                partition,
                now(),
            )
        })
        .unwrap_or_default()
}

/// Removes `url` from the history (Shift+Delete in the omnibox dropdown).
pub(crate) fn delete_history_url(url: &str) {
    if let Some(d) = data() {
        let _ = lock(&d.history).delete_url(url);
    }
}

/// Updates a page title in the history.
pub(crate) fn set_title(url: &str, title: &str) {
    if let Some(d) = data() {
        let _ = lock(&d.history).set_title(url, title);
    }
}

/// Bumped whenever the bookmarks change (windows refresh their bar and
/// star).
static BOOKMARKS_VERSION: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

/// Changes whenever the bookmarks do.
pub(crate) fn bookmarks_version() -> u64 {
    BOOKMARKS_VERSION.load(std::sync::atomic::Ordering::Acquire)
}

fn bookmarks_changed() {
    BOOKMARKS_VERSION.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
}

/// Runs `f` with the bookmarks. Private windows use the same (normal)
/// bookmarks, as in other browsers: a bookmark added there is kept.
pub(crate) fn with_bookmarks<R>(f: impl FnOnce(&Bookmarks) -> R) -> Option<R> {
    data().map(|d| f(&lock(&d.bookmarks)))
}

/// Runs `f`, which changes the bookmarks, and tells the windows.
pub(crate) fn change_bookmarks<R>(f: impl FnOnce(&Bookmarks) -> R) -> Option<R> {
    let r = with_bookmarks(f);
    bookmarks_changed();
    r
}

/// Whether `url` is bookmarked (the omnibox star).
pub(crate) fn is_bookmarked(url: &str) -> bool {
    with_bookmarks(|b| b.contains(url)).unwrap_or(false)
}

/// The folder the star saves to (the last one chosen).
pub(crate) fn bookmark_folder() -> i64 {
    data()
        .and_then(|d| lock(&d.prefs).values.bookmark_folder)
        .unwrap_or(rustomium_features::bookmarks::BAR)
}

/// Remembers the folder chosen in the star's dialog.
pub(crate) fn set_bookmark_folder(folder: i64) {
    if let Some(d) = data() {
        let mut prefs = lock(&d.prefs);
        if prefs.values.bookmark_folder != Some(folder) {
            prefs.values.bookmark_folder = Some(folder);
            let _ = prefs.save();
        }
    }
}

/// Whether the bookmarks bar is shown.
pub(crate) fn show_bookmarks_bar() -> bool {
    data().is_some_and(|d| lock(&d.prefs).values.show_bookmarks_bar)
}

/// Shows or hides the bookmarks bar (in every window, saved).
pub(crate) fn set_show_bookmarks_bar(on: bool) {
    if let Some(d) = data() {
        let mut prefs = lock(&d.prefs);
        prefs.values.show_bookmarks_bar = on;
        let _ = prefs.save();
    }
    bookmarks_changed();
}

/// The address bar's bookmark matches for `input`.
pub(crate) fn bookmark_matches(
    input: &str,
    limit: usize,
) -> Vec<rustomium_features::bookmarks::Node> {
    with_bookmarks(|b| b.suggest(input, limit).unwrap_or_default()).unwrap_or_default()
}

/// Whether the first-run search engine choice should be shown.
pub(crate) fn wants_welcome() -> bool {
    data().is_some_and(|d| {
        !d.profile.is_private()
            && d.search_override.is_none()
            && !lock(&d.prefs).values.welcome_done
    })
}

/// The previous session to restore (taken once).
pub(crate) fn take_previous_session() -> Option<Previous> {
    data().and_then(|d| lock(&d.previous).take())
}

/// Runs `f` with the session log.
pub(crate) fn with_session<R>(f: impl FnOnce(&mut SessionLog) -> R) -> Option<R> {
    data().map(|d| f(&mut lock(&d.session)))
}

/// Saves what must survive the exit: a last cookie snapshot, the
/// session's exit marker and the storage service's data.
pub(crate) fn shutdown() {
    let Some(d) = data() else {
        return;
    };
    for net in lock(&d.networks).iter() {
        net.flush_cookies();
        net.flush_http_cache(std::time::Duration::from_secs(2));
    }
    // Give the network service a moment to send its last snapshot.
    std::thread::sleep(std::time::Duration::from_millis(100));
    lock(&d.session).exit();
    if let Some(s) = &d.storage {
        s.shutdown();
    }
}

/// What an internal page navigation becomes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Internal {
    /// Show this markup at the URL.
    Html(String),
    /// An action ran: show this URL instead (replacing the entry).
    Redirect(String),
    /// A setting changed from the page showing `rustomium://settings`:
    /// the page stays and these elements get new content (id, markup),
    /// as an HTTP 204 answer would leave the page.
    Update(Vec<(String, String)>),
}

fn host_and_path(url: &str) -> Option<(&str, &str)> {
    let rest = url.strip_prefix("rustomium://")?;
    let rest = rest.split(['?', '#']).next().unwrap_or("");
    let (host, path) = rest.split_once('/').unwrap_or((rest, ""));
    Some((host, path.trim_end_matches('/')))
}

/// Clears browsing data as `req` says.
pub(crate) fn clear_data(req: &ClearRequest) {
    let Some(d) = data() else {
        return;
    };
    crate::tab::CLEARED.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let since = req.range.since(now());
    if req.history {
        let _ = lock(&d.history).delete_range(since, None);
        crate::downloads::manager().clear_since(since);
    }
    if req.cookies {
        for net in lock(&d.networks).iter() {
            net.clear_cookies(since);
            // HTTP sign-ins of the session go with the cookies.
            net.clear_http_auth();
        }
        if let Some(c) = &d.cookies {
            let _ = lock(c).clear(since);
        }
    }
    if req.site_data
        && let Some(s) = &d.storage
    {
        s.call(Call::ClearSiteData {
            since,
            origins: None,
        });
    }
    if req.cache {
        for net in lock(&d.networks).iter() {
            net.clear_http_cache(since);
        }
        if let Some(c) = &d.http_cache {
            c.with(|db| {
                if let Err(e) = db.clear_since(since) {
                    eprintln!("rustomium: cannot clear the disk cache: {e}");
                }
            });
        }
    }
}

/// The page for an internal URL handled by the browser, if it is one, in
/// a tab of `partition` (private windows list their own downloads and
/// never show saved passwords).
pub(crate) fn internal_page(url: &str, partition: Partition) -> Option<Internal> {
    // The developer tools (F12) need no profile either; the page only
    // works in a tools window (window/devtools.rs).
    if rustomium_features::devtools::is_devtools_url(url) {
        return Some(Internal::Html(rustomium_features::devtools::devtools_page()));
    }
    // The task manager needs no profile (window/tasks.rs).
    if let Some(page) = crate::taskmgr::internal_page(url) {
        return Some(page);
    }
    let (host, path) = host_and_path(url)?;
    if host == "print" {
        // The print preview (window/print.rs) builds its page when it
        // opens; its actions are handled by the window.
        let html = (path.is_empty())
            .then(crate::window::print_preview_html)
            .flatten()
            .unwrap_or_else(|| {
                rustomium_features::pages::page_html_public("Print", "<p>Nothing to print.</p>")
            });
        return Some(Internal::Html(html));
    }
    if host == "tracing" {
        let message = pages::query_param(url, "message");
        return Some(crate::tracing::internal_page(path, message.as_deref()));
    }
    if !matches!(
        host,
        "history" | "bookmarks" | "settings" | "welcome" | "downloads" | "passwords"
    ) {
        return None;
    }
    let d = data()?;
    let message = pages::query_param(url, "message");
    let msg = message.as_deref();
    if host == "downloads" {
        return Some(downloads_page(d, partition, path, url, msg));
    }
    if host == "passwords" {
        if partition.is_private() {
            return Some(Internal::Html(
                rustomium_features::passwords::passwords_page(
                    &[],
                    &rustomium_features::passwords::PageState {
                        message: msg,
                        private: true,
                        ..rustomium_features::passwords::PageState::default()
                    },
                ),
            ));
        }
        return Some(passwords_page(d, path, url, msg));
    }
    Some(match (host, path) {
        ("history", "delete") => {
            let range = pages::query_param(url, "range")
                .and_then(|r| rustomium_features::clear::TimeRange::parse(&r));
            if let Some(range) = range {
                let _ = lock(&d.history).delete_range(range.since(now()), None);
            }
            Internal::Redirect("rustomium://history/?message=History%20deleted".into())
        }
        ("history", _) => {
            let q = pages::query_param(url, "q").unwrap_or_default();
            let entries = lock(&d.history).search(&q, 500).unwrap_or_default();
            Internal::Html(pages::history_page(&entries, &q, msg))
        }
        ("bookmarks", _) => {
            let page = crate::bookmarks::manager(&lock(&d.bookmarks), path, url, msg);
            if !path.is_empty() {
                bookmarks_changed();
            }
            page
        }
        ("settings", "set") => settings_set(d, url),
        ("settings", "clear") => {
            let query = url.split_once('?').map_or("", |(_, q)| q);
            let message = match ClearRequest::from_query(query) {
                Some(req) => {
                    clear_data(&req);
                    "Browsing data cleared"
                }
                None => "Choose a time range",
            };
            Internal::Redirect(format!(
                "rustomium://settings/?message={}",
                pages::encode_component(message)
            ))
        }
        ("settings", "permissions") => {
            if let Some(site) = pages::query_param(url, "allow-autoplay") {
                // A site the user typed: its origin (a bare host means
                // https).
                let site = site.trim();
                let parsed = rustomium_url::Url::parse(site)
                    .or_else(|_| rustomium_url::Url::parse(&format!("https://{site}")))
                    .ok()
                    .filter(|u| matches!(u.scheme(), "http" | "https"));
                let message = match parsed {
                    Some(u) => {
                        let origin = u.origin().ascii_serialization();
                        lock(&d.prefs)
                            .values
                            .set_permission(&origin, "autoplay", Some("granted"));
                        let _ = lock(&d.prefs).save();
                        PERMISSIONS_VERSION.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
                        "Sound allowed for the site"
                    }
                    None => "Enter a site address such as https://example.com",
                };
                return Some(settings_redirect(message));
            }
            if let Some(origin) = pages::query_param(url, "reset") {
                lock(&d.prefs).values.reset_permissions(&origin);
                let _ = lock(&d.prefs).save();
                PERMISSIONS_VERSION.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
                // Revoked camera/microphone access ends the origin's
                // capture at once (WebRTC v3).
                crate::capture::revoked(&origin, None);
            }
            settings_redirect("Site settings reset")
        }
        ("settings", "gpu") => settings_redirect(if crate::crash::retry_gpu() {
            "The graphics card is used again from the next start"
        } else {
            "Could not save the graphics setting"
        }),
        ("settings", _) => {
            let prefs = lock(&d.prefs);
            let features = pages::FeatureSettings {
                download_dir: crate::downloads::downloads_dir_for_settings(
                    prefs.values.download_dir.as_deref(),
                ),
                ask_where_to_save: prefs.values.ask_where_to_save,
                cache_mb: prefs.values.cache_bytes() / (1024 * 1024),
                cache_used: d
                    .http_cache
                    .as_ref()
                    .map(|c| c.with(|db| db.total_bytes().unwrap_or(0))),
                offer_save_passwords: prefs.values.offer_save_passwords(),
                autofill_passwords: prefs.values.autofill_passwords(),
                site_permissions: prefs.values.permission_entries(),
                gpu_fallback: crate::crash::gpu_fallback(),
                gpu_process: gpu_process_setting(&prefs),
            };
            Internal::Html(pages::settings_page_with(
                search::PROVIDERS,
                prefs.values.search_engine.as_deref(),
                prefs.values.custom_search.as_deref(),
                d.profile.is_private() || partition.is_private(),
                msg,
                &features,
            ))
        }
        ("welcome", "choose") => {
            let engine = pages::query_param(url, "engine").unwrap_or_default();
            let mut prefs = lock(&d.prefs);
            if prefs.set_search_engine(&engine).is_ok() {
                prefs.values.welcome_done = true;
                let _ = prefs.save();
            }
            Internal::Redirect("rustomium://newtab/".into())
        }
        _ => {
            // The welcome screen: shown once; its order does not favour
            // any provider.
            let mut prefs = lock(&d.prefs);
            prefs.values.welcome_done = true;
            let _ = prefs.save();
            let seed = now().unsigned_abs() / 1000;
            Internal::Html(pages::welcome_page(&search::neutral_order(seed)))
        }
    })
}

/// The Graphics section's GPU process switch, where there can be one.
fn gpu_process_setting(prefs: &Prefs) -> Option<pages::GpuProcessSetting> {
    crate::gpu::supported().then(|| pages::GpuProcessSetting {
        enabled: prefs.values.gpu_process.unwrap_or(crate::gpu::DEFAULT),
        in_use: crate::gpu::in_use(),
        status: crate::gpu::status(),
    })
}

/// `rustomium://settings/set?<key>=<value>`: a change from the settings
/// page, saved at once (see [`rustomium_features::settings`]). With
/// `auto` (the page's script) the page stays and shows the outcome next
/// to the control; without (the no-script fallback form) the settings
/// page is shown again with it.
fn settings_set(d: &Data, url: &str) -> Internal {
    use rustomium_features::settings;
    let mut prefs = lock(&d.prefs);
    let result = settings::apply(&mut prefs, url);
    let gpu = gpu_process_setting(&prefs);
    drop(prefs);
    if let Ok(applied) = &result
        && let Some(bytes) = applied.cache_bytes
        && let Some(c) = &d.http_cache
    {
        c.with(|db| {
            let _ = db.set_max_bytes(bytes);
        });
    }
    if pages::query_param(url, "auto").is_none() {
        return settings_redirect(match &result {
            Ok(_) => "Settings saved",
            Err(e) => e,
        });
    }
    let mut updates = Vec::new();
    if let Some(id) = settings::status_element(url) {
        updates.push((id, settings::status_html(&result)));
    }
    if let (Ok(applied), Some(g)) = (&result, gpu)
        && applied.gpu_process.is_some()
    {
        updates.push((
            pages::GPU_RESTART_ELEMENT.to_owned(),
            pages::gpu_restart_note(&g),
        ));
    }
    Internal::Update(updates)
}

fn settings_redirect(message: &str) -> Internal {
    Internal::Redirect(format!(
        "rustomium://settings/?message={}",
        pages::encode_component(message)
    ))
}

fn id_param(url: &str) -> Option<i64> {
    pages::query_param(url, "id").and_then(|i| i.parse().ok())
}

/// `rustomium://downloads/<action>?id=`.
fn downloads_page(
    d: &Data,
    partition: Partition,
    path: &str,
    url: &str,
    msg: Option<&str>,
) -> Internal {
    use rustomium_features::downloads as dl;
    let m = crate::downloads::manager();
    let back = |message: Option<&str>| {
        Internal::Redirect(match message {
            Some(m) => format!(
                "rustomium://downloads/?message={}",
                pages::encode_component(m)
            ),
            None => "rustomium://downloads/".into(),
        })
    };
    // A tab acts on its own partition's downloads only.
    let id =
        id_param(url).filter(|&id| crate::downloads::is_private_id(id) == partition.is_private());
    let net = || match partition {
        Partition::Normal => current_net(),
        Partition::Private => crate::partition::private_net(),
    };
    match (path, id) {
        ("open", Some(id)) => {
            m.open(id);
            back(None)
        }
        ("show", Some(id)) => {
            m.show_in_folder(id);
            back(None)
        }
        ("pause", Some(id)) => {
            m.pause(id);
            back(None)
        }
        ("cancel", Some(id)) => {
            m.cancel(id);
            back(None)
        }
        ("resume" | "retry", Some(id)) => match net() {
            Some(net) if path == "resume" => {
                m.resume(&net, id);
                back(None)
            }
            Some(net) => {
                m.retry(&net, id);
                back(None)
            }
            None => back(Some("The network service is not running")),
        },
        ("keep", Some(id)) => {
            m.keep(id);
            back(None)
        }
        ("discard", Some(id)) => {
            m.discard(id);
            back(None)
        }
        ("remove", Some(id)) => {
            m.remove(id);
            back(None)
        }
        ("clear", _) => {
            m.clear(partition.is_private());
            back(Some("Finished downloads removed from the list"))
        }
        ("saveas", Some(id)) => {
            let rec = m.get(id);
            let current = rec.as_ref().filter(|r| !r.path.is_empty()).map_or_else(
                || crate::downloads::downloads_dir().display().to_string(),
                |r| r.path.clone(),
            );
            let name = rec.map(|r| r.file_name).unwrap_or_default();
            Internal::Html(dl::save_as_page(id, &name, &current))
        }
        ("saveto", Some(id)) => {
            let target = pages::query_param(url, "path").unwrap_or_default();
            let target = target.trim();
            if target.is_empty() || !std::path::Path::new(target).is_absolute() {
                back(Some("Choose a full path"))
            } else {
                m.set_target(id, std::path::Path::new(target));
                back(Some("The file will be saved there"))
            }
        }
        _ => Internal::Html(dl::downloads_page(
            &m.list_in(partition, crate::downloads::LIST_LIMIT),
            d.profile.is_private() || partition.is_private(),
            msg,
        )),
    }
}

/// `rustomium://passwords/<action>`.
fn passwords_page(d: &Data, path: &str, url: &str, msg: Option<&str>) -> Internal {
    use rustomium_features::passwords as pw;
    let back = |message: &str| {
        Internal::Redirect(format!(
            "rustomium://passwords/?message={}",
            pages::encode_component(message)
        ))
    };
    let Some(store) = d.credentials.as_ref() else {
        return Internal::Html(pw::passwords_page(
            &[],
            &pw::PageState {
                message: msg.or(d.credentials_note.as_deref()),
                private: d.profile.is_private(),
                ..pw::PageState::default()
            },
        ));
    };
    let id = id_param(url);
    let token = pages::query_param(url, "token");
    match (path, id) {
        ("reveal", Some(id)) => {
            let store = lock(store);
            let Some(login) = store.get(id).ok().flatten() else {
                return back("No such password");
            };
            if take_token(token.as_deref()) {
                let password = store.password(id).ok().flatten().unwrap_or_default();
                let list = store.list().unwrap_or_default();
                let never = store.never_save_list().unwrap_or_default();
                Internal::Html(pw::passwords_page(
                    &list,
                    &pw::PageState {
                        revealed: Some((id, &password)),
                        never: &never,
                        saving_off: !lock(&d.prefs).values.offer_save_passwords(),
                        ..pw::PageState::default()
                    },
                ))
            } else {
                Internal::Html(pw::reveal_confirm_page(&login, &new_token()))
            }
        }
        ("edit", Some(id)) => match lock(store).get(id).ok().flatten() {
            Some(login) => Internal::Html(pw::edit_page(&login, &new_token())),
            None => back("No such password"),
        },
        ("update", Some(id)) => {
            if !take_token(token.as_deref()) {
                return back("The edit expired; try again");
            }
            let store = lock(store);
            let username = pages::query_param(url, "username").unwrap_or_default();
            let password = pages::query_param(url, "password").unwrap_or_default();
            let result = if password.is_empty() {
                // Only the username changes.
                match store.password(id).ok().flatten() {
                    Some(old) => store.update(id, username.trim(), &old),
                    None => return back("No such password"),
                }
            } else {
                store.update(id, username.trim(), &password)
            };
            match result {
                Ok(()) => back("Password saved"),
                Err(e) => back(&format!("Cannot save: {e}")),
            }
        }
        ("delete", Some(id)) => {
            let _ = lock(store).remove(id);
            back("Password deleted")
        }
        ("unnever", _) => {
            if let Some(origin) = pages::query_param(url, "origin") {
                let _ = lock(store).remove_never_save(&origin);
            }
            back("Removed from the never-saved list")
        }
        ("export", _) => {
            let file = pages::query_param(url, "file").unwrap_or_default();
            if file.trim().is_empty() || !take_token(token.as_deref()) {
                return Internal::Html(pw::export_page(&new_token()));
            }
            let store = lock(store);
            let rows: Vec<pw::CsvLogin> = store
                .list()
                .unwrap_or_default()
                .into_iter()
                .filter_map(|l| {
                    let password = store.password(l.id).ok().flatten()?;
                    Some(pw::CsvLogin {
                        url: l.origin,
                        username: l.username,
                        password,
                    })
                })
                .collect();
            match std::fs::write(file.trim(), pw::export_csv(&rows)) {
                Ok(()) => back(&format!(
                    "Exported {} passwords to {}",
                    rows.len(),
                    file.trim()
                )),
                Err(e) => back(&format!("Cannot write the file: {e}")),
            }
        }
        ("import", _) => {
            let file = pages::query_param(url, "file").unwrap_or_default();
            let text = match std::fs::read(file.trim()) {
                Ok(b) => String::from_utf8_lossy(&b).into_owned(),
                Err(e) => return back(&format!("Cannot read the file: {e}")),
            };
            let store = lock(store);
            let mut n = 0;
            for row in pw::import_csv(&text) {
                let (Some(origin), Some(site)) = (pw::origin_of(&row.url), pw::site_of(&row.url))
                else {
                    continue;
                };
                if store
                    .save(&origin, &site, &row.username, &row.password, now())
                    .is_ok()
                {
                    n += 1;
                }
            }
            back(&format!("Imported {n} passwords"))
        }
        _ => {
            let store = lock(store);
            let list = store.list().unwrap_or_default();
            let never = store.never_save_list().unwrap_or_default();
            let query = pages::query_param(url, "q").unwrap_or_default();
            Internal::Html(pw::passwords_page(
                &list,
                &pw::PageState {
                    query: &query,
                    message: msg,
                    never: &never,
                    saving_off: !lock(&d.prefs).values.offer_save_passwords(),
                    private: d.profile.is_private(),
                    ..pw::PageState::default()
                },
            ))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn internal_urls() {
        assert_eq!(
            host_and_path("rustomium://history/?q=x"),
            Some(("history", ""))
        );
        assert_eq!(
            host_and_path("rustomium://history/delete?range=hour"),
            Some(("history", "delete"))
        );
        assert_eq!(host_and_path("https://history/"), None);
    }

    #[test]
    fn private_windows_inherit_blocks_only() {
        let _serial = crate::partition::tests::SERIAL
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let blocked = "https://blocked.inherit.test";
        let allowed = "https://allowed.inherit.test";
        let get = |p, o| permission(p, o, "notifications");
        set_permission(Partition::Normal, blocked, "notifications", Some("denied"));
        set_permission(Partition::Normal, allowed, "notifications", Some("granted"));
        // The block is inherited, the allow is not.
        assert_eq!(get(Partition::Private, blocked).as_deref(), Some("denied"));
        assert_eq!(get(Partition::Private, allowed), None);
        let entries = permission_entries(Partition::Private);
        assert!(entries.contains(&(blocked.into(), "notifications".into(), "denied".into())));
        assert!(!entries.iter().any(|(o, _, _)| o == allowed));
        // A private decision wins there and is not written back.
        set_permission(
            Partition::Private,
            blocked,
            "notifications",
            Some("granted"),
        );
        set_permission(Partition::Private, allowed, "notifications", Some("denied"));
        assert_eq!(get(Partition::Private, blocked).as_deref(), Some("granted"));
        let own = permission_entries(Partition::Private);
        assert_eq!(own.iter().filter(|(o, _, _)| o == blocked).count(), 1);
        assert_eq!(get(Partition::Normal, blocked).as_deref(), Some("denied"));
        assert_eq!(get(Partition::Normal, allowed).as_deref(), Some("granted"));
        // A new private session starts from the profile's blocks again.
        crate::partition::end_private_session();
        assert_eq!(get(Partition::Private, blocked).as_deref(), Some("denied"));
        assert_eq!(get(Partition::Private, allowed), None);
        set_permission(Partition::Normal, blocked, "notifications", None);
        set_permission(Partition::Normal, allowed, "notifications", None);
    }

    /// The settings page's own script: toggling a checkbox and pressing
    /// Enter in a field each send a change (no Save button), which the
    /// browser saves at once.
    #[test]
    fn settings_page_saves_a_toggled_checkbox_without_a_save_action() {
        use std::time::{Duration, Instant};

        use rustomium_features::settings;
        use rustomium_ipc::{ThreadLauncher, Transport};
        use rustomium_renderer::{
            FromRenderer, NavigationId, RendererOptions, ToRenderer, spawn_renderer,
        };

        let html = pages::settings_page_with(
            search::PROVIDERS,
            None,
            None,
            false,
            None,
            &pages::FeatureSettings::default(),
        );
        assert!(!html.contains("<button>Save</button></form>"));
        // The user's actions: untick "Offer to save passwords", then type
        // a cache size and press Enter.
        let actions = "<script>setTimeout(function(){document.getElementById('offer').click();            var mb=document.getElementById('mb');mb.focus();mb.value='100';            mb.dispatchEvent(new KeyboardEvent('keydown',{key:'Enter',bubbles:true,cancelable:true}));},50);</script>";
        let html = html.replace("</main>", &format!("</main>{actions}"));
        let net = NetClient::launch_in_process(rustomium_net::NetConfig::default()).expect("net");
        let r = spawn_renderer(
            &ThreadLauncher {
                transport: Transport::InProcessSerialized,
            },
            net,
            RendererOptions {
                system_fonts: false,
                javascript: true,
                logging: true,
            },
            None,
        )
        .expect("renderer");
        assert!(r.send(ToRenderer::NavigateHtml {
            id: NavigationId(1),
            url: "rustomium://settings/".into(),
            html,
        }));
        let mut sent = Vec::new();
        let deadline = Instant::now() + Duration::from_secs(30);
        while sent.len() < 2 && Instant::now() < deadline {
            match r.recv_timeout(Duration::from_millis(200)) {
                Ok(Some(FromRenderer::Navigate { url, replace })) => {
                    assert!(replace, "{url}");
                    sent.push(url);
                }
                Ok(Some(FromRenderer::FrameReady { .. })) => {
                    let _ = r.frames().take();
                }
                Ok(_) => {}
                Err(e) => panic!("renderer gone: {e:?}"),
            }
        }
        r.shutdown();
        assert_eq!(
            sent,
            [
                format!("{}?offer=0&status=status-offer&auto=1", settings::SET_URL),
                format!("{}?mb=100&status=status-mb&auto=1", settings::SET_URL),
            ]
        );
        // What the browser does with them (`settings_set`).
        let path = std::env::temp_dir()
            .join(format!(
                "rustomium-settings-test-{}-{}",
                std::process::id(),
                now()
            ))
            .join("Preferences");
        let mut prefs = Prefs::load(Some(path.clone()), true);
        for url in &sent {
            let result = settings::apply(&mut prefs, url);
            assert!(result.is_ok(), "{url}: {result:?}");
            assert!(
                settings::status_element(url).is_some(),
                "the page shows the outcome"
            );
        }
        let saved = Prefs::load(Some(path.clone()), true).values;
        assert!(!saved.offer_save_passwords());
        assert_eq!(saved.cache_size_mb, Some(100));
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn omnibox_searches_with_the_chosen_provider() {
        let google = search::template_for(Some("google"), None);
        let url = crate::fixup::fixup("rust lang", &google, None).unwrap();
        assert!(
            url.starts_with("https://www.google.com/search?q=rust"),
            "{url}"
        );
        let custom =
            search::template_for(Some(search::CUSTOM), Some("https://s.example/find?q=%s"));
        let url = crate::fixup::fixup("cats", &custom, None).unwrap();
        assert_eq!(url, "https://s.example/find?q=cats");
        // Not chosen yet: DuckDuckGo.
        let url = crate::fixup::fixup("cats", &search::template_for(None, None), None).unwrap();
        assert!(url.starts_with("https://duckduckgo.com/"), "{url}");
    }
}
