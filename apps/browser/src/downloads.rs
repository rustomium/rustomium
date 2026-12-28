//! The download manager (FEA-004), in the browser process.
//!
//! A download starts from a renderer's request (validated IPC: an
//! attachment or undisplayable navigation response, `<a download>`,
//! Alt+click), from Save page (Ctrl+S) or from `rustomium://downloads`
//! (resume, retry). The browser decides; it fetches the URL itself on the
//! network service's control connection (the service streams the body
//! here; renderers never write files) and writes it under the downloads
//! folder:
//!
//! - the name comes from `Content-Disposition`, the `download` attribute,
//!   the URL and the MIME type, sanitized and made unique
//!   (`rustomium_features::downloads`);
//! - data goes to `<name>.crdownload` and is renamed when complete;
//! - **pause** stops the fetch and keeps the partial file; **resume** asks
//!   for the rest with `Range` and `If-Range` (the validator from the first
//!   response) and appends on `206`, or starts over on `200`;
//!   cancel deletes the partial file; retry starts over;
//! - **dangerous types** (executables, scripts, installers…) finish into
//!   the partial file and wait for "Keep" (or "Discard");
//! - on Windows every finished file gets the **Mark of the Web**
//!   (`Zone.Identifier` with `HostUrl`/`ReferrerUrl`), so SmartScreen and
//!   Office's Protected View apply;
//! - the history is kept in the profile (`Downloads.sqlite`); private
//!   sessions keep it in memory only (the files are still saved), and so
//!   do private windows (`crate::partition`): their downloads have
//!   negative ids, live in a store of their own, are listed only in
//!   private windows and are forgotten when the last one closes.

use std::collections::HashMap;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::{Arc, Mutex, OnceLock, PoisonError};
use std::time::{Duration, Instant};

use rustomium_features::downloads as dl;
use rustomium_net::{CacheMode, FetchEvent, FetchRequest, NetClient};
use rustomium_renderer::Waker;
use rustomium_renderer::protocol::DownloadBody;
use rustomium_storage::download_store::{DownloadRecord, DownloadState, DownloadStore};

/// What a running worker should do.
const RUN: u8 = 0;
const PAUSE: u8 = 1;
const CANCEL: u8 = 2;

/// Most entries listed (page and bubble).
pub(crate) const LIST_LIMIT: usize = 200;
/// How often progress is written to the history while running.
const PERSIST_EVERY: Duration = Duration::from_secs(2);
/// Shortest interval between UI wake-ups for progress.
const WAKE_EVERY: Duration = Duration::from_millis(100);

struct State {
    store: DownloadStore,
    /// Downloads of private windows (in memory; negative ids, never
    /// reused).
    private: std::collections::BTreeMap<i64, DownloadRecord>,
    /// The id of the next private download.
    next_private: i64,
    /// Records of downloads the workers are updating.
    live: HashMap<i64, DownloadRecord>,
    /// Stop flags of running workers.
    running: HashMap<i64, Arc<AtomicU8>>,
    /// The answers to a `POST`: nobody asks for them again.
    answers: std::collections::HashSet<i64>,
    /// Bumped on every change (the UI refreshes when it moves).
    version: u64,
    /// Downloads folder for tests (never the user's real folder).
    dir_override: Option<PathBuf>,
    /// Paths chosen with "ask where to save" (applied on completion).
    targets: HashMap<i64, PathBuf>,
    /// When this browser session started (the bubble shows its downloads).
    session_start_ms: i64,
}

/// Whether download `id` is a private window's.
pub(crate) fn is_private_id(id: i64) -> bool {
    id < 0
}

impl State {
    fn insert(&mut self, rec: &DownloadRecord, private: bool) -> i64 {
        if private {
            let id = self.next_private;
            self.next_private -= 1;
            self.private
                .insert(id, DownloadRecord { id, ..rec.clone() });
            id
        } else {
            self.store.insert(rec).unwrap_or(0)
        }
    }

    fn update(&mut self, rec: &DownloadRecord) {
        if is_private_id(rec.id) {
            if let Some(r) = self.private.get_mut(&rec.id) {
                *r = rec.clone();
            }
        } else {
            let _ = self.store.update(rec);
        }
    }

    fn get(&self, id: i64) -> Option<DownloadRecord> {
        if is_private_id(id) {
            self.private.get(&id).cloned()
        } else {
            self.store.get(id).ok().flatten()
        }
    }

    fn remove(&mut self, id: i64) {
        if is_private_id(id) {
            self.private.remove(&id);
        } else {
            let _ = self.store.remove(id);
        }
    }

    fn list(&self, private: bool, limit: usize) -> Vec<DownloadRecord> {
        if private {
            let mut list: Vec<DownloadRecord> = self.private.values().cloned().collect();
            // Newest first, as the store lists them (ids grow downwards).
            list.sort_by(|a, b| b.start_ms.cmp(&a.start_ms).then(a.id.cmp(&b.id)));
            list.truncate(limit);
            list
        } else {
            self.store.list(limit).unwrap_or_default()
        }
    }
}

/// The download manager.
pub(crate) struct Manager {
    state: Mutex<State>,
    waker: Mutex<Option<Waker>>,
    last_wake: Mutex<Instant>,
}

static MANAGER: OnceLock<Manager> = OnceLock::new();

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

fn now_ms() -> i64 {
    rustomium_storage::db::now_ms()
}

/// The manager (the history comes from the profile; in memory for private
/// sessions and without a profile).
pub(crate) fn manager() -> &'static Manager {
    MANAGER.get_or_init(|| {
        let dir = crate::profile::persistent_dir();
        let store = DownloadStore::open(dir.as_deref())
            .or_else(|e| {
                eprintln!("rustomium: download history in memory only: {e}");
                DownloadStore::open(None)
            })
            .expect("in-memory database");
        Manager {
            state: Mutex::new(State {
                store,
                private: std::collections::BTreeMap::new(),
                next_private: -1,
                live: HashMap::new(),
                running: HashMap::new(),
                answers: Default::default(),
                version: 1,
                dir_override: None,
                targets: HashMap::new(),
                session_start_ms: now_ms(),
            }),
            waker: Mutex::new(None),
            last_wake: Mutex::new(Instant::now()),
        }
    })
}

/// The downloads folder: a test override, the profile's choice
/// (Settings), `RUSTOMIUM_DOWNLOAD_DIR`, then the system Downloads folder.
pub(crate) fn downloads_dir() -> PathBuf {
    if let Some(d) = lock(&manager().state).dir_override.clone() {
        return d;
    }
    if let Some(d) = crate::profile::download_dir_pref() {
        return PathBuf::from(d);
    }
    if let Some(d) = std::env::var_os("RUSTOMIUM_DOWNLOAD_DIR").filter(|d| !d.is_empty()) {
        return PathBuf::from(d);
    }
    rustomium_sandbox::known_folders::downloads()
        .unwrap_or_else(|| std::env::temp_dir().join("rustomium-downloads"))
}

/// The downloads folder shown in Settings for the stored choice.
pub(crate) fn downloads_dir_for_settings(pref: Option<&str>) -> String {
    match pref.filter(|p| !p.trim().is_empty()) {
        Some(p) => p.to_owned(),
        None => rustomium_sandbox::known_folders::downloads()
            .map(|d| d.display().to_string())
            .unwrap_or_default(),
    }
}

impl Manager {
    /// Wakes the UI when downloads change.
    pub(crate) fn set_waker(&self, waker: Waker) {
        *lock(&self.waker) = Some(waker);
    }

    /// Downloads go to `dir` (tests).
    #[cfg(test)]
    pub(crate) fn set_dir_override(&self, dir: Option<PathBuf>) {
        lock(&self.state).dir_override = dir;
    }

    /// Changes since the last call are visible when this moves.
    pub(crate) fn version(&self) -> u64 {
        lock(&self.state).version
    }

    fn changed(&self, urgent: bool) {
        lock(&self.state).version += 1;
        let mut last = lock(&self.last_wake);
        if urgent || last.elapsed() >= WAKE_EVERY {
            *last = Instant::now();
            drop(last);
            if let Some(w) = lock(&self.waker).clone() {
                w();
            }
        }
    }

    /// The newest downloads of the profile (live progress included),
    /// newest first.
    #[cfg(test)]
    pub(crate) fn list(&self, limit: usize) -> Vec<DownloadRecord> {
        self.list_in(crate::partition::Partition::Normal, limit)
    }

    /// The newest downloads of `partition` (live progress included),
    /// newest first.
    pub(crate) fn list_in(
        &self,
        partition: crate::partition::Partition,
        limit: usize,
    ) -> Vec<DownloadRecord> {
        let st = lock(&self.state);
        let mut list = st.list(partition.is_private(), limit);
        for d in &mut list {
            if let Some(live) = st.live.get(&d.id) {
                *d = live.clone();
            }
        }
        list
    }

    /// One download.
    pub(crate) fn get(&self, id: i64) -> Option<DownloadRecord> {
        let st = lock(&self.state);
        st.live.get(&id).cloned().or_else(|| st.get(id))
    }

    fn save(&self, rec: &DownloadRecord, urgent: bool) {
        {
            let mut st = lock(&self.state);
            st.update(rec);
            if st.live.contains_key(&rec.id) {
                st.live.insert(rec.id, rec.clone());
            }
        }
        self.changed(urgent);
    }

    /// Starts downloading `url` (from a page, Save page, or the downloads
    /// page) for the profile; returns the download's id.
    #[cfg(test)]
    pub(crate) fn start(
        &'static self,
        net: &NetClient,
        url: &str,
        suggested_name: Option<String>,
        referrer: Option<String>,
    ) -> i64 {
        self.start_in(
            crate::partition::Partition::Normal,
            net,
            url,
            suggested_name,
            referrer,
        )
    }

    /// Starts downloading `url` for a tab of `partition` (`net` is that
    /// partition's network service); returns the download's id.
    pub(crate) fn start_in(
        &'static self,
        partition: crate::partition::Partition,
        net: &NetClient,
        url: &str,
        suggested_name: Option<String>,
        referrer: Option<String>,
    ) -> i64 {
        let id = self.add(partition, url, suggested_name.as_deref(), referrer);
        self.spawn(net, id, suggested_name);
        self.changed(true);
        id
    }

    /// Saves `answer`, which came from `url` for a form that was posted by
    /// a tab of `partition`; returns the download's id.
    pub(crate) fn save_answer(
        &'static self,
        partition: crate::partition::Partition,
        url: &str,
        answer: DownloadBody,
        referrer: Option<String>,
    ) -> i64 {
        let id = self.add(partition, url, None, referrer);
        lock(&self.state).answers.insert(id);
        self.run(id, move |stop| self.write_answer(id, answer, stop));
        self.changed(true);
        id
    }

    /// A new download, as one that runs.
    fn add(
        &self,
        partition: crate::partition::Partition,
        url: &str,
        suggested_name: Option<&str>,
        referrer: Option<String>,
    ) -> i64 {
        let rec = DownloadRecord {
            id: 0,
            url: url.to_owned(),
            referrer,
            path: String::new(),
            file_name: suggested_name
                .map(dl::sanitize_filename)
                .unwrap_or_else(|| dl::suggested_filename(None, None, url, "")),
            mime: String::new(),
            total: None,
            received: 0,
            state: DownloadState::InProgress,
            dangerous: false,
            start_ms: now_ms(),
            end_ms: None,
            etag: None,
            last_modified: None,
            error: None,
        };
        let mut st = lock(&self.state);
        let id = st.insert(&rec, partition.is_private());
        st.live.insert(id, DownloadRecord { id, ..rec });
        id
    }

    fn spawn(&'static self, net: &NetClient, id: i64, suggested_name: Option<String>) {
        let net = net.clone();
        self.run(id, move |stop| self.work(&net, id, suggested_name, stop));
    }

    /// Has a thread do the `work` of the download `id`, unless one does.
    fn run(&'static self, id: i64, work: impl FnOnce(&AtomicU8) + Send + 'static) {
        let stop = Arc::new(AtomicU8::new(RUN));
        {
            let mut st = lock(&self.state);
            if st.running.contains_key(&id) {
                return;
            }
            st.running.insert(id, stop.clone());
            if let Some(rec) = st.get(id) {
                st.live.entry(id).or_insert(rec);
            }
        }
        let spawned = std::thread::Builder::new()
            .name("rustomium-download".into())
            .spawn(move || {
                work(&stop);
                let mut st = lock(&self.state);
                st.running.remove(&id);
                st.live.remove(&id);
                drop(st);
                self.changed(true);
            });
        if spawned.is_err() {
            lock(&self.state).running.remove(&id);
        }
    }

    /// Pauses a running download (the partial file stays).
    pub(crate) fn pause(&self, id: i64) {
        if let Some(stop) = lock(&self.state).running.get(&id) {
            stop.store(PAUSE, Ordering::Release);
        }
    }

    /// Resumes a paused or interrupted download.
    pub(crate) fn resume(&'static self, net: &NetClient, id: i64) {
        if lock(&self.state).answers.contains(&id) {
            return;
        }
        let Some(mut rec) = self.get(id) else { return };
        if !matches!(
            rec.state,
            DownloadState::Paused | DownloadState::Interrupted | DownloadState::Failed
        ) {
            return;
        }
        rec.state = DownloadState::InProgress;
        rec.error = None;
        self.save(&rec, true);
        lock(&self.state).live.insert(id, rec);
        self.spawn(net, id, None);
    }

    /// Restarts a failed or cancelled download from the beginning.
    pub(crate) fn retry(&'static self, net: &NetClient, id: i64) {
        if lock(&self.state).answers.contains(&id) {
            return;
        }
        let Some(mut rec) = self.get(id) else { return };
        if !matches!(rec.state, DownloadState::Failed | DownloadState::Cancelled) {
            return self.resume(net, id);
        }
        if !rec.path.is_empty() {
            let _ = std::fs::remove_file(dl::partial_path(Path::new(&rec.path)));
        }
        rec.path.clear();
        rec.received = 0;
        rec.total = None;
        rec.etag = None;
        rec.last_modified = None;
        rec.state = DownloadState::InProgress;
        rec.error = None;
        rec.end_ms = None;
        self.save(&rec, true);
        lock(&self.state).live.insert(id, rec);
        self.spawn(net, id, None);
    }

    /// Cancels a download (running or paused); deletes the partial file.
    pub(crate) fn cancel(&self, id: i64) {
        let running = lock(&self.state).running.get(&id).cloned();
        if let Some(stop) = running {
            stop.store(CANCEL, Ordering::Release);
            return;
        }
        let Some(mut rec) = self.get(id) else { return };
        if rec.state.is_finished() {
            return;
        }
        if !rec.path.is_empty() {
            let _ = std::fs::remove_file(dl::partial_path(Path::new(&rec.path)));
        }
        rec.state = DownloadState::Cancelled;
        rec.end_ms = Some(now_ms());
        self.save(&rec, true);
    }

    /// Keeps a dangerous download (the user confirmed).
    pub(crate) fn keep(&self, id: i64) {
        let Some(mut rec) = self.get(id) else { return };
        if rec.state != DownloadState::Dangerous {
            return;
        }
        self.finalize(&mut rec);
        self.save(&rec, true);
    }

    /// Deletes a dangerous download.
    pub(crate) fn discard(&self, id: i64) {
        let Some(mut rec) = self.get(id) else { return };
        if rec.state != DownloadState::Dangerous {
            return;
        }
        let _ = std::fs::remove_file(dl::partial_path(Path::new(&rec.path)));
        rec.state = DownloadState::Cancelled;
        rec.error = None;
        rec.end_ms = Some(now_ms());
        self.save(&rec, true);
    }

    /// Removes a download from the list (cancelling it if needed; a
    /// finished file stays).
    pub(crate) fn remove(&self, id: i64) {
        if let Some(rec) = self.get(id)
            && matches!(
                rec.state,
                DownloadState::InProgress
                    | DownloadState::Paused
                    | DownloadState::Dangerous
                    | DownloadState::Interrupted
            )
        {
            if rec.state == DownloadState::Dangerous {
                self.discard(id);
            } else {
                self.cancel(id);
            }
        }
        lock(&self.state).remove(id);
        self.changed(true);
    }

    /// Removes every finished download from the list (of the private
    /// windows' downloads with `private`).
    pub(crate) fn clear(&self, private: bool) {
        let mut st = lock(&self.state);
        if private {
            st.private.retain(|_, d| {
                matches!(
                    d.state,
                    DownloadState::InProgress | DownloadState::Paused | DownloadState::Dangerous
                )
            });
        } else {
            let _ = st.store.clear_finished();
        }
        drop(st);
        self.changed(true);
    }

    /// The last private window closed: running private downloads are
    /// cancelled (partial files deleted) and the private list is
    /// forgotten; finished files stay where they were saved.
    pub(crate) fn end_private(&self) {
        let ids: Vec<i64> = lock(&self.state).private.keys().copied().collect();
        for id in ids {
            match self.get(id).map(|r| r.state) {
                Some(DownloadState::Dangerous) => self.discard(id),
                Some(s) if !s.is_finished() => self.cancel(id),
                _ => {}
            }
        }
        {
            let mut st = lock(&self.state);
            // Workers still running (their cancel flag is set) update
            // records that no longer exist.
            st.private.clear();
            st.live.retain(|id, _| !is_private_id(*id));
            st.targets.retain(|id, _| !is_private_id(*id));
        }
        self.changed(true);
    }

    /// Clears the history in a time range (Clear browsing data).
    pub(crate) fn clear_since(&self, since_ms: Option<i64>) {
        let _ = lock(&self.state).store.clear_since(since_ms);
        self.changed(true);
    }

    /// Saves to `target` instead (a folder keeps the file name): "Ask where
    /// to save". Applied when the download completes (now if it has).
    pub(crate) fn set_target(&self, id: i64, target: &Path) {
        let Some(mut rec) = self.get(id) else { return };
        if rec.state == DownloadState::Complete && !rec.path.is_empty() {
            let dest = if target.is_dir() {
                target.join(&rec.file_name)
            } else {
                target.to_path_buf()
            };
            if move_file(Path::new(&rec.path), &dest).is_ok() {
                rec.path = dest.to_string_lossy().into_owned();
                let _ = dl::write_mark_of_the_web(&dest, &rec.url, rec.referrer.as_deref());
                self.save(&rec, true);
            }
            return;
        }
        lock(&self.state).targets.insert(id, target.to_path_buf());
    }

    /// Opens a finished file with its default application.
    pub(crate) fn open(&self, id: i64) {
        if let Some(rec) = self.get(id).filter(|r| r.state == DownloadState::Complete) {
            open_with_system(Path::new(&rec.path), false);
        }
    }

    /// Shows a download in the file manager.
    pub(crate) fn show_in_folder(&self, id: i64) {
        if let Some(rec) = self.get(id).filter(|r| !r.path.is_empty()) {
            let path = PathBuf::from(&rec.path);
            let shown = if path.exists() {
                path
            } else {
                dl::partial_path(&path)
            };
            open_with_system(&shown, true);
        }
    }

    /// Renames the partial file to its final (unique) name, applies a
    /// chosen target and writes the Mark of the Web.
    fn finalize(&self, rec: &mut DownloadRecord) {
        let planned = PathBuf::from(&rec.path);
        let partial = dl::partial_path(&planned);
        let target = lock(&self.state).targets.remove(&rec.id);
        let mut dest = match target {
            Some(t) if t.is_dir() => t.join(&rec.file_name),
            Some(t) => t,
            None => planned.clone(),
        };
        if dest.exists() {
            let dir = dest.parent().map(Path::to_path_buf).unwrap_or_default();
            let name = dest
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| rec.file_name.clone());
            dest = dl::unique_path(&dir, &name, &|p: &Path| p.exists() && p != partial);
        }
        match move_file(&partial, &dest) {
            Ok(()) => {
                if let Err(e) = dl::write_mark_of_the_web(&dest, &rec.url, rec.referrer.as_deref())
                {
                    eprintln!(
                        "rustomium: cannot mark {} as downloaded: {e}",
                        dest.display()
                    );
                }
                rec.path = dest.to_string_lossy().into_owned();
                rec.file_name = dest
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_default();
                rec.state = DownloadState::Complete;
                rec.error = None;
            }
            Err(e) => {
                rec.state = DownloadState::Failed;
                rec.error = Some(format!("cannot save the file: {e}"));
            }
        }
        rec.end_ms = Some(now_ms());
    }

    /// The worker of an answer that is here already: writes, finishes.
    fn write_answer(&self, id: i64, answer: DownloadBody, stop: &AtomicU8) {
        let Some(mut rec) = self.get(id) else { return };
        let written = answer.bytes.and_then(|bytes| {
            rec.total = Some(bytes.len() as u64);
            self.name_file(
                &mut rec,
                answer.disposition.as_deref(),
                None,
                None,
                answer.mime,
            )?;
            self.save(&rec, true);
            let part = dl::partial_path(Path::new(&rec.path));
            std::fs::write(&part, &bytes)
                .map_err(|e| format!("cannot write {}: {e}", part.display()))?;
            rec.received = bytes.len() as u64;
            Ok(())
        });
        if stop.load(Ordering::Acquire) == CANCEL {
            if !rec.path.is_empty() {
                let _ = std::fs::remove_file(dl::partial_path(Path::new(&rec.path)));
            }
            rec.state = DownloadState::Cancelled;
            rec.end_ms = Some(now_ms());
        } else if let Err(e) = written {
            rec.state = DownloadState::Failed;
            rec.error = Some(e);
            rec.end_ms = Some(now_ms());
        } else if rec.dangerous {
            rec.state = DownloadState::Dangerous;
        } else {
            self.finalize(&mut rec);
        }
        self.save(&rec, true);
    }

    /// Decides where a download is written, by what its response says.
    fn name_file(
        &self,
        rec: &mut DownloadRecord,
        disposition: Option<&str>,
        suggested: Option<&str>,
        url: Option<&str>,
        mime: String,
    ) -> Result<(), String> {
        rec.mime = mime;
        if rec.path.is_empty() {
            let url = url.unwrap_or(&rec.url);
            let name = dl::suggested_filename(disposition, suggested, url, &rec.mime);
            let dir = downloads_dir();
            std::fs::create_dir_all(&dir)
                .map_err(|e| format!("cannot create {}: {e}", dir.display()))?;
            let path = dl::unique_path(&dir, &name, &|p: &Path| p.exists());
            rec.file_name = name;
            rec.path = path.to_string_lossy().into_owned();
        }
        rec.dangerous = dl::is_dangerous(&rec.file_name);
        Ok(())
    }

    /// The worker of one download: fetches, writes, finishes.
    fn work(&self, net: &NetClient, id: i64, suggested: Option<String>, stop: &AtomicU8) {
        let Some(mut rec) = self.get(id) else { return };
        let Ok(runtime) = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
        else {
            rec.state = DownloadState::Failed;
            rec.error = Some("cannot start".into());
            self.save(&rec, true);
            return;
        };
        let partial = (!rec.path.is_empty()).then(|| dl::partial_path(Path::new(&rec.path)));
        let have = partial
            .as_ref()
            .and_then(|p| std::fs::metadata(p).ok())
            .map_or(0, |m| m.len());
        let validator = rec.etag.clone().or_else(|| rec.last_modified.clone());
        let offset = if have > 0 && validator.is_some() {
            have
        } else {
            0
        };
        let mut request = FetchRequest::get(rec.url.clone()).with_cache(CacheMode::NoStore);
        request.download = true;
        // The download's referrer goes out only for HTTP(S) pages.
        request.referrer = rec
            .referrer
            .clone()
            .filter(|r| r.starts_with("http:") || r.starts_with("https:"));
        if offset > 0 {
            request = request.with_header("Range", &format!("bytes={offset}-"));
            if let Some(v) = &validator {
                request = request.with_header("If-Range", v);
            }
        }
        let mut file: Option<std::fs::File> = None;
        let mut last_persist = Instant::now();
        let outcome: Result<(), String> = runtime.block_on(async {
            let mut handle = net.start(request);
            loop {
                let event =
                    match tokio::time::timeout(Duration::from_millis(150), handle.next_event())
                        .await
                    {
                        Err(_) => {
                            if stop.load(Ordering::Acquire) != RUN {
                                return Ok(());
                            }
                            continue;
                        }
                        Ok(None) => return Err("the download stopped".to_owned()),
                        Ok(Some(e)) => e,
                    };
                if stop.load(Ordering::Acquire) != RUN {
                    return Ok(());
                }
                match event {
                    FetchEvent::Timing(_) => {}
                    FetchEvent::Head(head) => {
                        if !(200..300).contains(&head.status) {
                            return Err(format!("server error {}", head.status));
                        }
                        let h = &head.headers;
                        let mut append = false;
                        if head.status == 206 && offset > 0 {
                            let start = h
                                .get("content-range")
                                .and_then(|r| dl::content_range_start(&r));
                            if start != Some(offset) {
                                return Err("the server sent an unexpected range".into());
                            }
                            append = true;
                            rec.total = h
                                .get("content-range")
                                .and_then(|r| dl::content_range_total(&r));
                        } else {
                            rec.received = 0;
                            rec.total = h
                                .get("content-length")
                                .and_then(|l| l.trim().parse().ok())
                                .filter(|_| !h.contains("content-encoding"));
                        }
                        rec.etag = h.get("etag");
                        rec.last_modified = h.get("last-modified");
                        self.name_file(
                            &mut rec,
                            h.get("content-disposition").as_deref(),
                            suggested.as_deref(),
                            Some(head.url()),
                            h.get("content-type").unwrap_or_default(),
                        )?;
                        let part = dl::partial_path(Path::new(&rec.path));
                        let f = std::fs::OpenOptions::new()
                            .create(true)
                            .write(true)
                            .append(append)
                            .truncate(!append)
                            .open(&part)
                            .map_err(|e| format!("cannot write {}: {e}", part.display()))?;
                        if append {
                            rec.received = offset;
                        }
                        file = Some(f);
                        self.save(&rec, true);
                    }
                    FetchEvent::Body(chunk) => {
                        let Some(f) = file.as_mut() else {
                            return Err("data before the response".into());
                        };
                        f.write_all(&chunk)
                            .map_err(|e| format!("disk error: {e}"))?;
                        rec.received += chunk.len() as u64;
                        lock(&self.state).live.insert(id, rec.clone());
                        if last_persist.elapsed() >= PERSIST_EVERY {
                            last_persist = Instant::now();
                            lock(&self.state).update(&rec);
                        }
                        self.changed(false);
                    }
                    FetchEvent::Done => {
                        if let Some(f) = file.take() {
                            f.sync_all().map_err(|e| format!("disk error: {e}"))?;
                        } else {
                            return Err("no response".into());
                        }
                        return Ok(());
                    }
                    FetchEvent::Failed(e) => return Err(e.to_string()),
                }
            }
        });
        drop(file);
        match (stop.load(Ordering::Acquire), outcome) {
            (PAUSE, _) => {
                rec.state = DownloadState::Paused;
            }
            (CANCEL, _) => {
                if !rec.path.is_empty() {
                    let _ = std::fs::remove_file(dl::partial_path(Path::new(&rec.path)));
                }
                rec.state = DownloadState::Cancelled;
                rec.end_ms = Some(now_ms());
            }
            (_, Ok(())) => {
                if rec.total.is_none_or(|t| t <= rec.received) {
                    rec.total = Some(rec.received);
                }
                if rec.dangerous {
                    rec.state = DownloadState::Dangerous;
                } else {
                    self.finalize(&mut rec);
                }
            }
            (_, Err(e)) => {
                rec.state = DownloadState::Failed;
                rec.error = Some(e);
                rec.end_ms = Some(now_ms());
            }
        }
        self.save(&rec, true);
    }
}

/// Renames, or copies across file systems.
fn move_file(from: &Path, to: &Path) -> std::io::Result<()> {
    if let Some(dir) = to.parent() {
        std::fs::create_dir_all(dir)?;
    }
    match std::fs::rename(from, to) {
        Ok(()) => Ok(()),
        Err(_) => {
            std::fs::copy(from, to)?;
            std::fs::remove_file(from)
        }
    }
}

/// Opens `path` with the system (its default application, or its folder
/// with the file selected).
fn open_with_system(path: &Path, reveal: bool) {
    #[cfg(windows)]
    let result = {
        use std::os::windows::process::CommandExt;
        let mut cmd = std::process::Command::new("explorer.exe");
        if reveal {
            cmd.raw_arg(format!("/select,\"{}\"", path.display()));
        } else {
            cmd.arg(path);
        }
        cmd.spawn()
    };
    #[cfg(not(windows))]
    let result = {
        let target = if reveal {
            path.parent().unwrap_or(path)
        } else {
            path
        };
        std::process::Command::new(if cfg!(target_os = "macos") {
            "open"
        } else {
            "xdg-open"
        })
        .arg(target)
        .spawn()
    };
    // The child is not waited for: it is the user's application.
    if let Err(e) = result {
        eprintln!("rustomium: cannot open {}: {e}", path.display());
    }
}

/// The shell's view of the newest downloads of `partition`'s windows.
pub(crate) fn views(
    partition: crate::partition::Partition,
    limit: usize,
) -> Vec<rustomium_ui::DownloadItemView> {
    use rustomium_ui::{DownloadItemState as S, DownloadItemView};
    let m = manager();
    let since = lock(&m.state).session_start_ms;
    m.list_in(partition, limit)
        .into_iter()
        // This session's downloads (the page lists the whole history).
        .filter(|d| d.state != DownloadState::Cancelled && d.start_ms >= since)
        .map(|d| DownloadItemView {
            id: d.id,
            name: d.file_name.clone(),
            status: dl::status_text(&d),
            progress: d
                .total
                .filter(|&t| t > 0)
                .map(|t| (d.received as f32 / t as f32).clamp(0.0, 1.0)),
            state: match d.state {
                DownloadState::InProgress => S::InProgress,
                DownloadState::Paused | DownloadState::Interrupted => S::Paused,
                DownloadState::Complete => S::Complete,
                DownloadState::Cancelled | DownloadState::Failed => S::Failed,
                DownloadState::Dangerous => S::Dangerous,
            },
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use std::io::{Read, Write};
    use std::net::TcpListener;

    use super::*;

    /// A tiny HTTP server: `/file.bin` (with `ETag` and range support,
    /// optionally slow), `/attach` (Content-Disposition), `/tool.exe`.
    fn server(body: Vec<u8>) -> (String, std::sync::mpsc::Sender<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let (stop_tx, stop_rx) = std::sync::mpsc::channel::<()>();
        listener.set_nonblocking(true).unwrap();
        std::thread::spawn(move || {
            loop {
                if stop_rx.try_recv().is_ok() {
                    return;
                }
                let Ok((mut s, _)) = listener.accept() else {
                    std::thread::sleep(Duration::from_millis(5));
                    continue;
                };
                let body = body.clone();
                std::thread::spawn(move || {
                    s.set_nonblocking(false).ok();
                    // The whole request head (it may come in pieces).
                    let mut req = Vec::new();
                    let mut buf = [0u8; 4096];
                    while !req.windows(4).any(|w| w == b"\r\n\r\n") {
                        match s.read(&mut buf) {
                            Ok(0) | Err(_) => return,
                            Ok(n) => req.extend_from_slice(&buf[..n]),
                        }
                    }
                    let req = String::from_utf8_lossy(&req).to_string();
                    let path = req.split_whitespace().nth(1).unwrap_or("/").to_owned();
                    let range = req
                        .lines()
                        .find_map(|l| {
                            l.strip_prefix("Range: bytes=")
                                .or_else(|| l.strip_prefix("range: bytes="))
                        })
                        .and_then(|r| r.trim().trim_end_matches('-').parse::<usize>().ok());
                    let (status, extra, data) = match (path.as_str(), range) {
                        ("/file.bin", Some(start)) if start < body.len() => (
                            "206 Partial Content",
                            format!(
                                "ETag: \"v1\"\r\nContent-Range: bytes {start}-{}/{}\r\n",
                                body.len() - 1,
                                body.len()
                            ),
                            body[start..].to_vec(),
                        ),
                        ("/file.bin" | "/slow.bin", _) => {
                            ("200 OK", "ETag: \"v1\"\r\n".to_owned(), body.clone())
                        }
                        ("/attach", _) => (
                            "200 OK",
                            "Content-Disposition: attachment; filename=\"../re port.txt\"\r\n"
                                .to_owned(),
                            b"attached".to_vec(),
                        ),
                        ("/tool.exe", _) => ("200 OK", String::new(), b"MZ".to_vec()),
                        _ => ("404 Not Found", String::new(), Vec::new()),
                    };
                    let head = format!(
                        "HTTP/1.1 {status}\r\nContent-Type: application/octet-stream\r\nContent-Length: {}\r\n{extra}Connection: close\r\n\r\n",
                        data.len()
                    );
                    let _ = s.write_all(head.as_bytes());
                    if path == "/slow.bin" {
                        for chunk in data.chunks(4096) {
                            if s.write_all(chunk).is_err() {
                                return;
                            }
                            std::thread::sleep(Duration::from_millis(20));
                        }
                    } else {
                        let _ = s.write_all(&data);
                    }
                });
            }
        });
        (format!("http://{addr}"), stop_tx)
    }

    /// Waits until the worker of `id` has stopped and `done` holds.
    fn wait_for(id: i64, done: impl Fn(&DownloadRecord) -> bool) -> DownloadRecord {
        wait(id, true, done)
    }

    /// Waits until `done` holds (the worker may still run).
    fn wait_progress(id: i64, done: impl Fn(&DownloadRecord) -> bool) -> DownloadRecord {
        wait(id, false, done)
    }

    fn wait(id: i64, stopped: bool, done: impl Fn(&DownloadRecord) -> bool) -> DownloadRecord {
        // Generous: under a full workspace test run next to other builds,
        // seconds pass before the server thread even accepts a connection.
        let deadline = Instant::now() + Duration::from_secs(60);
        loop {
            let rec = manager().get(id).expect("record");
            if done(&rec) && (!stopped || !lock(&manager().state).running.contains_key(&id)) {
                return rec;
            }
            assert!(Instant::now() < deadline, "timed out: {rec:?}");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    fn temp_dir(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!(
            "rustomium-dl-test-{name}-{}-{}",
            std::process::id(),
            now_ms()
        ));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    /// One test drives the shared manager (a process-wide singleton)
    /// through every case, in a temporary folder.
    #[test]
    fn downloads_end_to_end() {
        let body: Vec<u8> = (0..300_000u32).map(|i| (i % 251) as u8).collect();
        let (base, stop_server) = server(body.clone());
        let dir = temp_dir("e2e");
        let m = manager();
        m.set_dir_override(Some(dir.clone()));
        let net = NetClient::launch_in_process(rustomium_net::NetConfig::default()).unwrap();

        // Content-Disposition: sanitized name, Mark of the Web on Windows.
        let id = m.start(
            &net,
            &format!("{base}/attach"),
            None,
            Some("https://ref.example/page".into()),
        );
        let rec = wait_for(id, |r| r.state == DownloadState::Complete);
        assert_eq!(rec.file_name, "re port.txt");
        let path = PathBuf::from(&rec.path);
        assert_eq!(path.parent(), Some(dir.as_path()));
        assert_eq!(std::fs::read(&path).unwrap(), b"attached");
        assert!(!dl::partial_path(&path).exists());
        if cfg!(windows) {
            let motw = dl::read_mark_of_the_web(&path).expect("Zone.Identifier");
            assert!(motw.contains("ZoneId=3"), "{motw}");
            assert!(motw.contains("ReferrerUrl=https://ref.example/page"));
            assert!(motw.contains(&format!("HostUrl={base}/attach")));
        }
        // The same name again: a unique name.
        let id2 = m.start(&net, &format!("{base}/attach"), None, None);
        let rec2 = wait_for(id2, |r| r.state == DownloadState::Complete);
        assert_eq!(rec2.file_name, "re port (1).txt");

        // `<a download>` name, and a dangerous type waiting for "Keep".
        let id = m.start(
            &net,
            &format!("{base}/tool.exe"),
            Some("setup.exe".into()),
            None,
        );
        let rec = wait_for(id, |r| r.state == DownloadState::Dangerous);
        assert!(rec.dangerous);
        let final_path = PathBuf::from(&rec.path);
        assert!(!final_path.exists() && dl::partial_path(&final_path).exists());
        m.keep(id);
        let rec = m.get(id).unwrap();
        assert_eq!(rec.state, DownloadState::Complete);
        assert_eq!(std::fs::read(&rec.path).unwrap(), b"MZ");
        // Discard deletes.
        let id = m.start(&net, &format!("{base}/tool.exe"), None, None);
        let rec = wait_for(id, |r| r.state == DownloadState::Dangerous);
        m.discard(id);
        assert!(!dl::partial_path(Path::new(&rec.path)).exists());
        assert_eq!(m.get(id).unwrap().state, DownloadState::Cancelled);

        // Pause and resume with Range/If-Range.
        let id = m.start(
            &net,
            &format!("{base}/slow.bin"),
            Some("big.bin".into()),
            None,
        );
        wait_progress(id, |r| {
            r.received > 20_000 || r.state != DownloadState::InProgress
        });
        m.pause(id);
        let paused = wait_for(id, |r| r.state == DownloadState::Paused);
        assert!(paused.received > 0 && paused.received < body.len() as u64);
        let part = dl::partial_path(Path::new(&paused.path));
        assert!(part.exists());
        // Resume against the range-capable URL serving the same bytes.
        {
            let mut rec = paused.clone();
            rec.url = format!("{base}/file.bin");
            lock(&m.state).store.update(&rec).unwrap();
        }
        m.resume(&net, id);
        let done = wait_for(id, |r| r.state == DownloadState::Complete);
        assert_eq!(std::fs::read(&done.path).unwrap(), body);
        assert_eq!(done.total, Some(body.len() as u64));

        // Cancel deletes the partial file.
        let id = m.start(
            &net,
            &format!("{base}/slow.bin"),
            Some("cancel.bin".into()),
            None,
        );
        wait_progress(id, |r| {
            r.received > 0 || r.state != DownloadState::InProgress
        });
        m.cancel(id);
        let rec = wait_for(id, |r| r.state == DownloadState::Cancelled);
        assert!(!dl::partial_path(Path::new(&rec.path)).exists());

        // A 404 fails; retry starts over.
        let id = m.start(&net, &format!("{base}/missing"), None, None);
        let rec = wait_for(id, |r| r.state == DownloadState::Failed);
        assert!(rec.error.unwrap().contains("404"));

        // The answer to a form is saved as it came, and never asked for.
        let answer = |bytes| DownloadBody {
            mime: "text/csv".into(),
            disposition: Some("attachment; filename=\"re/port.csv\"".into()),
            bytes,
        };
        let normal = crate::partition::Partition::Normal;
        let form = format!("{base}/nowhere");
        let id = m.save_answer(normal, &form, answer(Ok(b"a,b".to_vec())), None);
        let rec = wait_for(id, |r| r.state == DownloadState::Complete);
        assert_eq!(std::fs::read(&rec.path).unwrap(), b"a,b");
        assert_eq!(Path::new(&rec.path).parent(), Some(dir.as_path()));
        let id = m.save_answer(normal, &form, answer(Err("too large".into())), None);
        let rec = wait_for(id, |r| r.state == DownloadState::Failed);
        assert_eq!(rec.error.as_deref(), Some("too large"));
        m.retry(&net, id);
        assert_eq!(m.get(id).unwrap().state, DownloadState::Failed);

        // The list and the shell's view.
        assert!(m.list(LIST_LIMIT).len() >= 6);
        assert!(views(crate::partition::Partition::Normal, 5).len() <= 5);

        // A private window's download: the file is saved, the record is
        // kept apart (never in the profile's store) and forgotten when the
        // last private window closes.
        use crate::partition::Partition;
        let id = m.start_in(
            Partition::Private,
            &net,
            &format!("{base}/attach"),
            None,
            None,
        );
        assert!(is_private_id(id));
        let rec = wait_for(id, |r| r.state == DownloadState::Complete);
        let private_file = PathBuf::from(&rec.path);
        assert!(private_file.is_file());
        assert!(
            m.list_in(Partition::Private, LIST_LIMIT)
                .iter()
                .any(|d| d.id == id)
        );
        assert!(m.list(LIST_LIMIT).iter().all(|d| !is_private_id(d.id)));
        assert!(views(Partition::Private, 5).iter().any(|v| v.id == id));
        assert!(views(Partition::Normal, 5).iter().all(|v| v.id != id));
        m.end_private();
        assert!(m.list_in(Partition::Private, LIST_LIMIT).is_empty());
        assert!(m.get(id).is_none());
        assert!(private_file.is_file(), "the saved file stays");
        // Ids are never reused.
        assert_ne!(lock(&m.state).next_private, id);

        net.shutdown();
        let _ = stop_server.send(());
        m.set_dir_override(None);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
