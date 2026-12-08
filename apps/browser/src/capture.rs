//! Camera and microphone capture in the browser (WebRTC v3,
//! docs/design-webrtc.md §13): the capture broker (one capture process per
//! browser), the decisions (stored or one-time grants, the prompt, Chrome's
//! `--use-fake-ui-for-media-stream`), the sessions per tab (for the in-use
//! indicator, Stop and revocation) and per-origin device ids.
//!
//! Opening devices blocks (the capture process answers within a second or
//! two), so grants run on a thread of their own; their answers are picked
//! up by [`finished`] in the window's poll.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, OnceLock, PoisonError, mpsc};
use std::time::Duration;

use rustomium_media::capture::broker::CaptureBroker;
use rustomium_media::capture::request::{
    CaptureError, CaptureRequest, GrantedTrack, PageDevice, open_tracks, page_devices,
};
use rustomium_media::capture::{DeviceKind, fake_devices_requested, fake_ui_answer};
use rustomium_renderer::Waker;
use rustomium_renderer::protocol::PageReply;

use crate::partition::Partition;

/// How long a device may take to start.
const OPEN_TIMEOUT: Duration = Duration::from_secs(10);
/// How long the device list may take.
const LIST_TIMEOUT: Duration = Duration::from_secs(3);

/// The browser's settings for capture (from the command line).
struct Config {
    fake_devices: bool,
    fake_ui: Option<bool>,
}

static CONFIG: OnceLock<Config> = OnceLock::new();
static BROKER: OnceLock<CaptureBroker> = OnceLock::new();

/// Reads the switches (`--use-fake-device-for-media-stream`,
/// `--use-fake-ui-for-media-stream[=deny]`, or their environment
/// variables). Call once at startup.
pub(crate) fn init(args: &[String]) {
    let _ = CONFIG.set(Config {
        fake_devices: fake_devices_requested(args),
        fake_ui: fake_ui_answer(args),
    });
}

fn config() -> &'static Config {
    CONFIG.get_or_init(|| Config {
        fake_devices: fake_devices_requested(&[]),
        fake_ui: fake_ui_answer(&[]),
    })
}

/// The automatic answer to prompts (tests), if any.
pub(crate) fn fake_ui() -> Option<bool> {
    config().fake_ui
}

pub(crate) fn broker() -> &'static CaptureBroker {
    BROKER.get_or_init(|| {
        CaptureBroker::new(
            Arc::new(crate::process::launch_capture),
            config().fake_devices,
        )
    })
}

/// The salt of device ids of tab `tab`'s partition: the profile's
/// (random, kept in the profile; a session without a profile gets one of
/// its own), or for private windows one that is never saved.
fn salt_for(tab: u64) -> Vec<u8> {
    if crate::partition::of_tab(tab).is_private() {
        static PRIVATE: OnceLock<Vec<u8>> = OnceLock::new();
        return PRIVATE
            .get_or_init(|| {
                let mut b = [0u8; 32];
                let _ = ring::rand::SecureRandom::fill(&ring::rand::SystemRandom::new(), &mut b);
                b.iter()
                    .map(|x| format!("{x:02x}"))
                    .collect::<String>()
                    .into_bytes()
            })
            .clone();
    }
    salt()
}

/// The per-profile salt of device ids (random, kept in the profile; a
/// session without a profile gets one of its own).
fn salt() -> Vec<u8> {
    static SALT: OnceLock<Vec<u8>> = OnceLock::new();
    SALT.get_or_init(|| {
        let file = crate::profile::persistent_dir().map(|d| d.join("Media Device Salt"));
        if let Some(f) = &file
            && let Ok(s) = std::fs::read_to_string(f)
            && s.trim().len() == 64
        {
            return s.trim().as_bytes().to_vec();
        }
        let mut b = [0u8; 32];
        let _ = ring::rand::SecureRandom::fill(&ring::rand::SystemRandom::new(), &mut b);
        let hex: String = b.iter().map(|x| format!("{x:02x}")).collect();
        if let Some(f) = &file {
            let _ = std::fs::write(f, &hex);
        }
        hex.into_bytes()
    })
    .clone()
}

/// A live capture session.
#[derive(Debug, Clone)]
struct Session {
    renderer: u64,
    tab: u64,
    origin: String,
    session: u64,
    kind: DeviceKind,
}

#[derive(Default)]
struct State {
    /// Source id → session.
    sessions: HashMap<u64, Session>,
    /// One-time grants ("Allow this time"): (partition, origin,
    /// permission).
    once: HashSet<(Partition, String, String)>,
    /// Sessions ended by the browser (Stop, revocation) whose renderers
    /// were not told yet: (renderer, source).
    pending: Vec<(u64, u64)>,
}

static STATE: Mutex<Option<State>> = Mutex::new(None);

fn with<R>(f: impl FnOnce(&mut State) -> R) -> R {
    let mut g = STATE.lock().unwrap_or_else(PoisonError::into_inner);
    f(g.get_or_insert_with(State::default))
}

/// A finished grant or device list: (tab, renderer id, request id, reply).
pub(crate) type Finished = (u64, u64, u64, PageReply);

static RESULTS: Mutex<Option<(mpsc::Sender<Finished>, mpsc::Receiver<Finished>)>> =
    Mutex::new(None);

fn sender() -> mpsc::Sender<Finished> {
    let mut r = RESULTS.lock().unwrap_or_else(PoisonError::into_inner);
    r.get_or_insert_with(mpsc::channel).0.clone()
}

/// Answers that finished since the last call.
pub(crate) fn finished() -> Vec<Finished> {
    let r = RESULTS.lock().unwrap_or_else(PoisonError::into_inner);
    match r.as_ref() {
        Some((_, rx)) => rx.try_iter().collect(),
        None => Vec::new(),
    }
}

/// The permissions a request needs.
pub(crate) fn permissions_of(request: &CaptureRequest) -> Vec<&'static str> {
    let mut v = Vec::new();
    if request.video.is_some() {
        v.push("camera");
    }
    if request.audio.is_some() {
        v.push("microphone");
    }
    v
}

/// Whether `origin` holds permission `name` in `partition` (stored or
/// one-time).
pub(crate) fn granted(partition: Partition, origin: &str, name: &str) -> bool {
    crate::profile::permission(partition, origin, name).as_deref() == Some("granted")
        || with(|s| {
            s.once
                .contains(&(partition, origin.to_owned(), name.to_owned()))
        })
}

/// Grants `names` to `origin` in `partition` for as long as a tab shows it
/// ("Allow this time").
pub(crate) fn grant_once(partition: Partition, origin: &str, names: &[&str]) {
    with(|s| {
        for n in names {
            s.once
                .insert((partition, origin.to_owned(), (*n).to_owned()));
        }
    });
    crate::profile::bump_permissions();
}

/// Drops one-time grants of origins no tab shows any more.
pub(crate) fn expire_once(open_origins: &HashSet<String>) {
    let changed = with(|s| {
        let before = s.once.len();
        s.once.retain(|(_, o, _)| open_origins.contains(o));
        s.once.len() != before
    });
    if changed {
        crate::profile::bump_permissions();
    }
}

/// The one-time grants of `partition` as (origin, permission) (sent to
/// renderers like stored decisions, so `permissions.query()` reports
/// them).
pub(crate) fn once_entries(partition: Partition) -> Vec<(String, String)> {
    with(|s| {
        s.once
            .iter()
            .filter(|(p, _, _)| *p == partition)
            .map(|(_, o, n)| (o.clone(), n.clone()))
            .collect()
    })
}

/// Opens the tracks of a granted request on a thread; the answer arrives
/// through [`finished`]. The renderer's media host must exist
/// (`media::ensure_host`).
pub(crate) fn open(
    tab: u64,
    renderer: u64,
    id: u64,
    origin: String,
    request: CaptureRequest,
    waker: Waker,
) {
    let tx = sender();
    open_then(tab, renderer, origin, request, move |reply| {
        let _ = tx.send((tab, renderer, id, reply));
        waker();
    });
}

/// Opens the devices of a granted request on a thread and hands the
/// `getUserMedia()` answer to `done` there.
pub(crate) fn open_then(
    tab: u64,
    renderer: u64,
    origin: String,
    request: CaptureRequest,
    done: impl FnOnce(PageReply) + Send + 'static,
) {
    let _ = std::thread::Builder::new()
        .name("rustomium-capture-open".into())
        .spawn(move || {
            let reply = match grant(tab, renderer, &origin, &request) {
                Ok(tracks) => PageReply::Media(Ok(tracks)),
                Err(e) => PageReply::Media(Err(e)),
            };
            done(reply);
        });
}

fn grant(
    tab: u64,
    renderer: u64,
    origin: &str,
    request: &CaptureRequest,
) -> Result<Vec<GrantedTrack>, CaptureError> {
    let b = broker();
    let opened = open_tracks(b, request, &salt_for(tab), origin, OPEN_TIMEOUT)?;
    let mut out = Vec::new();
    let mut added: Vec<(u64, u64)> = Vec::new();
    for t in opened {
        let source = t.track.source;
        let session = t.session.session;
        if let Err(e) =
            crate::media::add_capture_source(renderer, source, t.session.ring, t.session.layout)
        {
            eprintln!("rustomium: capture: {e}");
            b.close(session);
            for (s, sess) in added {
                crate::media::remove_capture_source(renderer, s);
                b.close(sess);
            }
            return Err(CaptureError::new(
                "AbortError",
                "Starting videoinput failed",
            ));
        }
        added.push((source, session));
        with(|s| {
            s.sessions.insert(
                source,
                Session {
                    renderer,
                    tab,
                    origin: origin.to_owned(),
                    session,
                    kind: t.track.kind,
                },
            )
        });
        out.push(t.track);
    }
    Ok(out)
}

/// `enumerateDevices()` on a thread; the answer arrives through
/// [`finished`].
pub(crate) fn devices(tab: u64, renderer: u64, id: u64, origin: String, waker: Waker) {
    let tx = sender();
    let _ = std::thread::Builder::new()
        .name("rustomium-capture-devices".into())
        .spawn(move || {
            let list = broker().devices(LIST_TIMEOUT);
            let partition = crate::partition::of_tab(tab);
            let salt = salt_for(tab);
            let mut out: Vec<PageDevice> = page_devices(
                &list,
                &salt,
                &origin,
                granted(partition, &origin, "microphone"),
                granted(partition, &origin, "camera"),
            );
            // An output entry (Chrome lists the default speakers; labels
            // with microphone permission).
            let mic = granted(partition, &origin, "microphone");
            out.push(PageDevice {
                kind: "audiooutput".into(),
                device_id: if mic { "default".into() } else { String::new() },
                group_id: if mic {
                    rustomium_media::capture::device_id_for(&salt, &origin, "group:output")
                } else {
                    String::new()
                },
                label: if mic { "Default".into() } else { String::new() },
            });
            let _ = tx.send((tab, renderer, id, PageReply::Devices(out)));
            waker();
        });
}

/// Every track of source `source` of renderer `renderer` stopped.
pub(crate) fn stop(renderer: u64, source: u64) {
    let s = with(|st| match st.sessions.get(&source) {
        Some(s) if s.renderer == renderer => st.sessions.remove(&source),
        _ => None,
    });
    if let Some(s) = s {
        broker().close(s.session);
        crate::media::remove_capture_source(renderer, source);
    }
}

/// Ends sessions matching `pick`; the renderers are told at the next
/// poll ([`ended`]).
fn end(pick: impl Fn(&Session) -> bool) {
    let gone: Vec<(u64, Session)> = with(|st| {
        let ids: Vec<u64> = st
            .sessions
            .iter()
            .filter(|(_, s)| pick(s))
            .map(|(id, _)| *id)
            .collect();
        ids.into_iter()
            .filter_map(|id| st.sessions.remove(&id).map(|s| (id, s)))
            .collect()
    });
    let told: Vec<(u64, u64)> = gone
        .into_iter()
        .map(|(source, s)| {
            broker().close(s.session);
            crate::media::remove_capture_source(s.renderer, source);
            (s.renderer, source)
        })
        .collect();
    with(|st| st.pending.extend(told));
}

/// The user stopped tab `tab`'s capture: every session ends.
pub(crate) fn stop_tab(tab: u64) {
    end(|s| s.tab == tab);
}

/// A permission of `origin` was revoked: its sessions of that kind end.
pub(crate) fn revoked(origin: &str, name: Option<&str>) {
    end(|s| {
        s.origin == origin
            && match name {
                Some("camera") => s.kind == DeviceKind::VideoInput,
                Some("microphone") => s.kind == DeviceKind::AudioInput,
                _ => true,
            }
    })
}

/// The renderer is gone: its sessions end (nothing to tell).
pub(crate) fn renderer_gone(renderer: u64) {
    end(|s| s.renderer == renderer);
    with(|st| st.pending.retain(|(r, _)| *r != renderer));
}

/// Sessions that ended since the last call (the device stopped, Stop,
/// revocation): (renderer, source).
pub(crate) fn ended() -> Vec<(u64, u64)> {
    let mut out = with(|st| std::mem::take(&mut st.pending));
    let Some(b) = BROKER.get() else {
        return out;
    };
    b.tick();
    let ended: HashSet<u64> = b.take_ended().into_iter().collect();
    if ended.is_empty() {
        return out;
    }
    let gone: Vec<(u64, Session)> = with(|st| {
        let ids: Vec<u64> = st
            .sessions
            .iter()
            .filter(|(_, s)| ended.contains(&s.session))
            .map(|(id, _)| *id)
            .collect();
        ids.into_iter()
            .filter_map(|id| st.sessions.remove(&id).map(|s| (id, s)))
            .collect()
    });
    out.extend(gone.into_iter().map(|(source, s)| {
        crate::media::remove_capture_source(s.renderer, source);
        (s.renderer, source)
    }));
    out
}

/// Whether devices changed since the last call (`devicechange`).
pub(crate) fn devices_changed() -> bool {
    BROKER
        .get()
        .is_some_and(CaptureBroker::take_devices_changed)
}

/// What tab `tab` captures now: (camera, microphone).
pub(crate) fn tab_capture(tab: u64) -> (bool, bool) {
    with(|st| {
        let mut out = (false, false);
        for s in st.sessions.values().filter(|s| s.tab == tab) {
            match s.kind {
                DeviceKind::VideoInput => out.0 = true,
                DeviceKind::AudioInput => out.1 = true,
            }
        }
        out
    })
}

/// Origins that capture now (they keep their one-time grants).
pub(crate) fn capturing_origins() -> HashSet<String> {
    with(|st| st.sessions.values().map(|s| s.origin.clone()).collect())
}

/// Stops the capture process (browser exit).
pub(crate) fn shutdown() {
    if let Some(b) = BROKER.get() {
        b.shutdown();
    }
}
