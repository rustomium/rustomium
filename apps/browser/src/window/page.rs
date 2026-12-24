//! Window glue for page requests: the file chooser, permission prompts and
//! notifications, the popup blocker's indicator, HTTP sign-in prompts,
//! fullscreen (page-requested and F11), files dropped on the window, and
//! printing requests.
//!
//! Every request is checked here against what the browser knows, not what
//! the renderer claims: the tab's committed origin, recent user input in
//! that tab (transient user activation), and the permission store.

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use rustomium_renderer::protocol::{PageReply, PageRequest};
use rustomium_ui::{PagePromptView, PromptAnswer, PromptButton, PromptField, icons::Icon};
use winit::window::{Fullscreen, WindowId};

use super::{App, WindowState};
use crate::tab::{NavAction, Tab, TabUpdate};

/// What answering a prompt does.
#[derive(Debug, Clone)]
enum Action {
    /// A permission prompt: (request id, origin, permission).
    Permission(u64, String, String),
    /// The HTTP sign-in prompt: (URL, origin, realm).
    SignIn(String, String, String),
    /// The pop-ups blocked bubble: (origin).
    Popups(String),
    /// A notification (closing it does nothing).
    Notification,
    /// "Leave site?" (`leaving.rs`).
    Leave,
    /// Let a page change a picked entry: (request id, origin, grant).
    FsWrite(u64, String, u64),
    /// Let a page change the directory it just picked: (request id,
    /// origin, the picked entry).
    PickWrite(u64, String, rustomium_storage::protocol::PickedEntry),
    /// A camera/microphone prompt (WebRTC v3): (request id, origin, the
    /// request).
    Media(
        u64,
        String,
        Box<rustomium_media::capture::request::CaptureRequest>,
    ),
    /// The screen-sharing picker (`getDisplayMedia()`): (request id,
    /// origin, the request, the surfaces offered).
    Display(
        u64,
        String,
        Box<rustomium_media::capture::request::CaptureRequest>,
        Vec<crate::capture::Pick>,
    ),
}

#[derive(Debug, Clone)]
struct Pending {
    view: PagePromptView,
    action: Action,
}

/// Page request state of the windows (all on the UI thread).
#[derive(Debug, Default)]
struct State {
    /// Prompts waiting per tab (the first shows while its tab is active).
    prompts: Vec<Pending>,
    next_tag: u64,
    /// Open file choosers: tab → (request id, the tab's renderer count and
    /// committed URL when it asked). The files go only to that document.
    choosers: HashMap<u64, (u64, u64, String)>,
    /// URLs blocked per tab since its last navigation.
    popups: HashMap<u64, Vec<String>>,
    /// Tabs whose user closed a prompt for the position without an answer:
    /// their page does not ask again.
    location_dismissed: HashSet<u64>,
    /// Windows in fullscreen: window → the tab whose page asked (`None`:
    /// F11).
    fullscreen: HashMap<WindowId, Option<u64>>,
    /// Files dropped on a window, waiting for the next poll.
    dropped: Vec<(WindowId, PathBuf)>,
    /// Fullscreen answers sent once the window has its new size (so the
    /// page sees the new viewport in `fullscreenchange`).
    fullscreen_replies: Vec<FullscreenReply>,
}

#[derive(Debug)]
struct FullscreenReply {
    window: WindowId,
    tab: u64,
    /// The request id (0: the browser left fullscreen).
    id: u64,
    value: bool,
    size: winit::dpi::PhysicalSize<u32>,
    since: std::time::Instant,
}

/// Answers a fullscreen request once the window was resized.
fn defer_reply(state: &WindowState, tab: u64, id: u64, value: bool) {
    let size = state.window.inner_size();
    with(|s| {
        s.fullscreen_replies.push(FullscreenReply {
            window: state.id,
            tab,
            id,
            value,
            size,
            since: std::time::Instant::now(),
        });
    });
}

/// Sends the deferred fullscreen answers of `state`'s window whose resize
/// happened (or that waited long enough).
fn flush_fullscreen_replies(state: &mut WindowState) {
    let size = state.window.inner_size();
    let ready: Vec<FullscreenReply> = with(|s| {
        let (ready, keep) = std::mem::take(&mut s.fullscreen_replies)
            .into_iter()
            .partition(|r| {
                r.window == state.id
                    && (r.size != size
                        || r.since.elapsed() > std::time::Duration::from_millis(1500))
            });
        s.fullscreen_replies = keep;
        ready
    });
    for r in ready {
        if let Some(t) = tab_of(state, r.tab) {
            t.page_reply(r.id, PageReply::Fullscreen(r.value));
        }
    }
}

thread_local! {
    static STATE: RefCell<State> = RefCell::new(State::default());
}

fn with<R>(f: impl FnOnce(&mut State) -> R) -> R {
    STATE.with(|s| f(&mut s.borrow_mut()))
}

/// The origin of a URL (ASCII serialization; `None` for opaque origins).
pub(crate) fn origin_of(url: &str) -> Option<String> {
    let u = rustomium_url::Url::parse(url).ok()?;
    if !matches!(u.scheme(), "http" | "https") {
        return None;
    }
    Some(u.origin().ascii_serialization())
}

/// Whether `origin` is a secure context's (HTTPS, or HTTP on loopback).
pub(crate) fn secure_origin(origin: &str) -> bool {
    if origin.starts_with("https://") {
        return true;
    }
    let host = host_of(origin);
    let host = host.rsplit_once(':').map_or(host, |(h, p)| {
        if p.bytes().all(|b| b.is_ascii_digit()) {
            h
        } else {
            host
        }
    });
    matches!(host, "localhost" | "[::1]")
        || host.starts_with("127.")
        || host.ends_with(".localhost")
}

/// Starts the capture of a granted request (devices open on a thread).
fn start_capture(
    state: &mut WindowState,
    tab_id: u64,
    id: u64,
    origin: String,
    request: rustomium_media::capture::request::CaptureRequest,
    waker: &rustomium_renderer::Waker,
) {
    let Some(tab) = tab_of(state, tab_id) else {
        return;
    };
    let net = tab.net().clone();
    let started = tab.renderer().is_some_and(|r| {
        crate::media::ensure_host(r, &net, tab_id)
            .then(|| {
                crate::capture::open(tab_id, r.id(), id, origin, request, waker.clone());
            })
            .is_some()
    });
    if !started {
        tab.page_reply(
            id,
            PageReply::Media(Err(rustomium_media::capture::request::CaptureError::new(
                "AbortError",
                "Starting videoinput failed",
            ))),
        );
    }
}

/// Starts the screen capture the user picked (on a thread).
fn start_display(
    state: &mut WindowState,
    tab_id: u64,
    id: u64,
    origin: String,
    request: rustomium_media::capture::request::CaptureRequest,
    pick: crate::capture::Pick,
    waker: &rustomium_renderer::Waker,
) {
    let Some(tab) = tab_of(state, tab_id) else {
        return;
    };
    let net = tab.net().clone();
    let started = tab.renderer().is_some_and(|r| {
        crate::media::ensure_host(r, &net, tab_id)
            .then(|| {
                crate::capture::open_display(
                    tab_id,
                    r.id(),
                    id,
                    origin,
                    request,
                    pick,
                    waker.clone(),
                );
            })
            .is_some()
    });
    if !started {
        tab.page_reply(
            id,
            PageReply::Media(Err(rustomium_media::capture::request::CaptureError::new(
                "AbortError",
                "Starting videoinput failed",
            ))),
        );
    }
}

fn host_of(origin: &str) -> &str {
    origin.split("://").nth(1).unwrap_or(origin)
}

fn queue(view: impl FnOnce(u64) -> PagePromptView, action: Action) {
    with(|s| {
        s.next_tag += 1;
        let tag = s.next_tag;
        s.prompts.push(Pending {
            view: view(tag),
            action,
        });
    });
}

fn tab_of(state: &mut WindowState, id: u64) -> Option<&mut Tab> {
    state.tabs.iter_mut().find(|t| t.id == id)
}

fn active_tab(state: &WindowState) -> Option<u64> {
    state
        .shell
        .tabs()
        .get(state.shell.active_tab())
        .map(|t| t.id)
}

/// Shows the active tab's first prompt and pop-up indicator, and leaves a
/// page's fullscreen when its tab is no longer the active one (called with
/// every chrome update).
pub(super) fn sync_chrome(state: &mut WindowState) {
    let active = active_tab(state);
    let (prompt, blocked, fullscreen) = with(|s| {
        let prompt = s
            .prompts
            .iter()
            .find(|p| Some(p.view.tab) == active)
            .map(|p| p.view.clone());
        let blocked = active.is_some_and(|t| s.popups.get(&t).is_some_and(|v| !v.is_empty()));
        (prompt, blocked, s.fullscreen.get(&state.id).copied())
    });
    state.shell.show_page_prompt(prompt);
    state.shell.set_popups_blocked(blocked);
    flush_fullscreen_replies(state);
    super::pointer_lock::sync(state, active);
    if let Some(Some(tab)) = fullscreen
        && Some(tab) != active
    {
        leave_fullscreen(state);
    }
}

/// A tab committed a new document: its pop-up list and prompts about the
/// old page go; a page in fullscreen leaves it.
pub(super) fn navigated(state: &mut WindowState, tab: u64) {
    crate::media_session::tab_gone(tab);
    crate::gamepad::tab_gone(tab);
    crate::geolocation::navigated(tab);
    super::pip::gone(tab);
    crate::speech::gone(tab);
    crate::idle::gone(tab);
    super::eyedropper::stop(tab);
    crate::wake_lock::set(tab, false);
    let leave = with(|s| {
        s.location_dismissed.remove(&tab);
        s.popups.remove(&tab);
        s.prompts
            .retain(|p| p.view.tab != tab || matches!(p.action, Action::SignIn(..)));
        s.fullscreen.get(&state.id).copied() == Some(Some(tab))
    });
    if super::pointer_lock::locked_tab(state.id) == Some(tab) {
        super::pointer_lock::unlock(state, false);
    }
    if leave {
        leave_fullscreen(state);
    }
}

/// A tab closed.
pub(super) fn tab_closed(tab: u64) {
    crate::media_session::tab_gone(tab);
    crate::gamepad::tab_gone(tab);
    crate::geolocation::tab_gone(tab);
    super::pip::gone(tab);
    crate::speech::gone(tab);
    crate::idle::gone(tab);
    super::eyedropper::stop(tab);
    crate::wake_lock::set(tab, false);
    with(|s| {
        s.location_dismissed.remove(&tab);
        s.prompts.retain(|p| p.view.tab != tab);
        s.popups.remove(&tab);
        s.choosers.remove(&tab);
    });
}

/// A page request from `tab` (whose committed URL is `url`).
pub(super) fn request(
    state: &mut WindowState,
    tab_id: u64,
    id: u64,
    request: PageRequest,
    url: &str,
    waker: &rustomium_renderer::Waker,
) {
    let active = active_tab(state) == Some(tab_id);
    let Some(activation) = tab_of(state, tab_id).map(|t| t.user_activation()) else {
        return;
    };
    // Decisions are kept per profile partition (private windows: in memory).
    let partition = crate::partition::of_tab(tab_id);
    let reply = |state: &mut WindowState, reply: PageReply| {
        if let Some(t) = tab_of(state, tab_id) {
            t.page_reply(id, reply);
        }
    };
    match request {
        PageRequest::ChooseFiles {
            accept,
            multiple,
            directory,
        } => {
            // One chooser per tab, for the active tab, right after a click.
            let busy = with(|s| s.choosers.contains_key(&tab_id));
            if busy || !active || !activation {
                reply(state, PageReply::Files(Vec::new()));
                return;
            }
            let asked = tab_of(state, tab_id)
                .map(|t| (t.renderer_starts(), t.url.clone()))
                .unwrap_or_default();
            with(|s| s.choosers.insert(tab_id, (id, asked.0, asked.1)));
            let parent = rfd::FileDialog::new().set_parent(&*state.window);
            crate::page_requests::spawn_chooser(
                tab_id,
                id,
                crate::page_requests::ChooserRequest {
                    accept,
                    multiple,
                    directory,
                },
                Some(parent),
                waker.clone(),
            );
        }
        PageRequest::Permission { name, origin } => {
            let current = crate::profile::permission(partition, &origin, &name);
            // Pages ask for notifications, for reading the clipboard, for
            // the position and whether the user is there; other permissions are not implemented (denied)
            // or not requestable (pop-ups).
            let location = name == "geolocation";
            let valid = (name == "notifications"
                || name == "clipboard-read"
                || ((location || name == "idle-detection") && secure_origin(&origin)))
                && origin_of(url).as_deref() == Some(origin.as_str());
            if !valid {
                reply(state, PageReply::Permission("denied".into()));
                return;
            }
            if let Some(state_now) = current {
                reply(state, PageReply::Permission(state_now));
                return;
            }
            // (The position is asked for without a gesture, but not again
            // after the user closed the prompt.)
            let again = with(|s| s.location_dismissed.contains(&tab_id));
            if !activation && (!location || again) {
                reply(state, PageReply::Permission("prompt".into()));
                return;
            }
            let host = host_of(&origin).to_owned();
            queue(
                |tag| PagePromptView {
                    tab: tab_id,
                    tag,
                    icon: match name.as_str() {
                        "clipboard-read" | "idle-detection" => Icon::Lock,
                        "geolocation" => Icon::Globe,
                        _ => Icon::Bell,
                    },
                    title: format!("{host} wants to"),
                    lines: vec![match name.as_str() {
                        "clipboard-read" => "See text and images copied to the clipboard".into(),
                        "geolocation" => "Know your location".into(),
                        "idle-detection" => "Know when you are using this computer".into(),
                        _ => "Show notifications".into(),
                    }],
                    fields: Vec::new(),
                    choices: Vec::new(),
                    buttons: vec![
                        PromptButton::new("Block", false),
                        PromptButton::new("Allow", true),
                    ],
                },
                Action::Permission(id, origin, name.clone()),
            );
        }
        PageRequest::Media { origin, request } => {
            use rustomium_media::capture::request::CaptureError;
            // The tab's committed origin, or a same-site frame of it whose
            // `allow` attribute delegated the permission (the renderer
            // checked the policy; cross-site frames are out of process and
            // refused in frames.rs). Secure contexts only. Decisions are
            // the top-level origin's (permission delegation, as Chrome).
            let Some(top) = origin_of(url) else {
                reply(state, PageReply::Media(Err(CaptureError::denied())));
                return;
            };
            let same_site = rustomium_net::SiteLock::for_url_str(&origin)
                == rustomium_net::SiteLock::for_url_str(&top);
            if !same_site || !secure_origin(&origin) || !secure_origin(&top) {
                reply(state, PageReply::Media(Err(CaptureError::denied())));
                return;
            }
            // Screen capture: the picker every time (nothing is stored but
            // a denial set in the settings).
            if request.is_display() {
                let denied = crate::profile::permission(partition, &top, "display-capture")
                    .as_deref()
                    == Some("denied");
                if denied || crate::capture::fake_ui() == Some(false) {
                    reply(state, PageReply::Media(Err(CaptureError::denied())));
                    return;
                }
                if crate::capture::fake_ui() == Some(true) {
                    let pick = crate::capture::Pick::auto(&request);
                    start_display(state, tab_id, id, origin, *request, pick, waker);
                    return;
                }
                let (picks, labels): (Vec<_>, Vec<_>) =
                    crate::capture::Pick::choices(&request).into_iter().unzip();
                if picks.is_empty() {
                    let e = if crate::screen_capture::supported() {
                        CaptureError::new("NotFoundError", "Requested device not found")
                    } else {
                        crate::screen_capture::unsupported()
                    };
                    reply(state, PageReply::Media(Err(e)));
                    return;
                }
                let waiting = with(|s| {
                    s.prompts.iter().any(|p| {
                        p.view.tab == tab_id
                            && matches!(p.action, Action::Media(..) | Action::Display(..))
                    })
                });
                if waiting {
                    reply(state, PageReply::Media(Err(CaptureError::dismissed())));
                    return;
                }
                let host = host_of(&top).to_owned();
                let mut lines = vec!["Choose what to share:".to_owned()];
                if request.audio.is_some() {
                    lines.push("(audio is not shared)".to_owned());
                }
                queue(
                    |tag| PagePromptView {
                        tab: tab_id,
                        tag,
                        icon: Icon::Bell,
                        title: format!("{host} wants to share your screen"),
                        lines,
                        fields: Vec::new(),
                        choices: labels,
                        buttons: vec![
                            PromptButton::new("Cancel", false),
                            PromptButton::new("Share", true),
                        ],
                    },
                    Action::Display(id, origin, request, picks),
                );
                return;
            }
            let names = crate::capture::permissions_of(&request);
            let denied = names.iter().any(|n| {
                crate::profile::permission(partition, &top, n).as_deref() == Some("denied")
            });
            if denied || crate::capture::fake_ui() == Some(false) {
                reply(state, PageReply::Media(Err(CaptureError::denied())));
                return;
            }
            if crate::capture::fake_ui() == Some(true)
                || names
                    .iter()
                    .all(|n| crate::capture::granted(partition, &top, n))
            {
                start_capture(state, tab_id, id, origin, *request, waker);
                return;
            }
            let origin = top;
            // At most one capture prompt per tab: later requests wait as
            // dismissed (Chrome queues them; pages retry).
            let waiting = with(|s| {
                s.prompts
                    .iter()
                    .any(|p| p.view.tab == tab_id && matches!(p.action, Action::Media(..)))
            });
            if waiting {
                reply(state, PageReply::Media(Err(CaptureError::dismissed())));
                return;
            }
            let host = host_of(&origin).to_owned();
            let mut lines = Vec::new();
            if request.video.is_some() {
                lines.push("Use your camera".to_owned());
            }
            if request.audio.is_some() {
                lines.push("Use your microphone".to_owned());
            }
            queue(
                |tag| PagePromptView {
                    tab: tab_id,
                    tag,
                    icon: Icon::Bell,
                    title: format!("{host} wants to"),
                    lines,
                    fields: Vec::new(),
                    choices: Vec::new(),
                    buttons: vec![
                        PromptButton::new("Never allow", false),
                        PromptButton::new("Allow this time", false),
                        PromptButton::new("Allow while visiting the site", true),
                    ],
                },
                Action::Media(id, origin, request),
            );
        }
        PageRequest::Devices { origin } => {
            if origin_of(url).as_deref() != Some(origin.as_str()) || !secure_origin(&origin) {
                reply(state, PageReply::Devices(Vec::new()));
                return;
            }
            let renderer = tab_of(state, tab_id).and_then(|t| t.renderer().map(|r| r.id()));
            match renderer {
                Some(r) => crate::capture::devices(tab_id, r, id, origin, waker.clone()),
                None => reply(state, PageReply::Devices(Vec::new())),
            }
        }
        PageRequest::WakeLock { hold } => crate::wake_lock::set(tab_id, hold),
        PageRequest::Gamepads { watch } => crate::gamepad::watch(tab_id, watch, waker),
        PageRequest::Geolocation {
            active,
            high_accuracy,
        } => {
            if let Some(t) = tab_of(state, tab_id) {
                t.watch_position(active, high_accuracy, waker);
            }
        }
        PageRequest::PictureInPicture(video) => {
            match tab_of(state, tab_id).and_then(|t| t.main_id()) {
                Some(renderer) if activation => super::pip::open(tab_id, renderer, id, video),
                _ => reply(
                    state,
                    PageReply::PictureInPicture(rustomium_bindings::pip::PipEvent::Refused),
                ),
            }
        }
        // The active tab, right after a click.
        PageRequest::EyeDropper if active && activation => super::eyedropper::open(tab_id, id),
        PageRequest::EyeDropper => reply(state, PageReply::EyeDropper(None)),
        PageRequest::EyeDropperStop => super::eyedropper::stop(tab_id),
        PageRequest::IdleWatch { id, after } => {
            let allowed = origin_of(url).is_some_and(|o| {
                secure_origin(&o)
                    && crate::profile::permission(partition, &o, "idle-detection").as_deref()
                        == Some("granted")
            });
            let Some(t) = tab_of(state, tab_id) else {
                return;
            };
            match t.main_id() {
                Some(renderer) if allowed => {
                    let after = std::time::Duration::from_secs(after.into());
                    crate::idle::watch((tab_id, renderer, id), after, waker);
                }
                _ => t.page_reply(0, PageReply::Idle { id, state: None }),
            }
        }
        PageRequest::IdleStop { id } => {
            if let Some(renderer) = tab_of(state, tab_id).and_then(|t| t.main_id()) {
                crate::idle::stop((tab_id, renderer, id));
            }
        }
        PageRequest::Speech(s) => {
            if let Some(renderer) = tab_of(state, tab_id).and_then(|t| t.main_id()) {
                crate::speech::request(tab_id, renderer, s, waker);
            }
        }
        PageRequest::PictureInPictureState(video) => {
            if let Some(renderer) = tab_of(state, tab_id).and_then(|t| t.main_id()) {
                super::pip::state(renderer, video);
            }
        }
        // Only the focused page's pads rumble.
        PageRequest::GamepadEffect(effect) => {
            let focused = (state.focused && active).then_some(tab_id);
            crate::gamepad::effect(tab_id, focused, effect);
        }
        PageRequest::PickEntries(request) => {
            let refuse = |n: &str, m: &str| PageReply::Entries(Err((n.into(), m.into())));
            // The active tab's top-level document, a secure context, right
            // after a click; one picker or chooser per tab.
            if origin_of(url).as_deref() != Some(request.origin.as_str())
                || !secure_origin(&request.origin)
            {
                reply(
                    state,
                    refuse("SecurityError", "This document can't show a file picker."),
                );
                return;
            }
            if !active || !activation {
                reply(
                    state,
                    refuse(
                        "SecurityError",
                        "Must be handling a user gesture to show a file picker.",
                    ),
                );
                return;
            }
            if with(|s| s.choosers.contains_key(&tab_id)) {
                reply(
                    state,
                    refuse("AbortError", "A file picker is already showing."),
                );
                return;
            }
            let asked = tab_of(state, tab_id)
                .map(|t| (t.renderer_starts(), t.url.clone()))
                .unwrap_or_default();
            with(|s| s.choosers.insert(tab_id, (id, asked.0, asked.1)));
            let storage = crate::partition::storage(partition);
            let start = crate::file_access::start_dir(&request, storage.as_ref());
            let parent = rfd::FileDialog::new().set_parent(&*state.window);
            crate::file_access::spawn_picker(
                tab_id,
                id,
                request,
                start,
                Some(parent),
                waker.clone(),
            );
        }
        PageRequest::WebAuthn {
            op,
            origin,
            top_origin,
            cross_origin,
            options,
        } => {
            let caller = rustomium_features::webauthn::Caller {
                origin,
                top_origin,
                cross_origin,
            };
            let Some((committed, lock, starts)) = tab_of(state, tab_id)
                .map(|t| (t.url.clone(), t.renderer_lock(), t.renderer_starts()))
            else {
                return;
            };
            if let Err(why) = crate::webauthn::check_caller(&caller, lock.as_ref(), &committed) {
                eprintln!("rustomium: refused a WebAuthn request: {why}");
                reply(state, PageReply::no_authenticator(&op));
                return;
            }
            if op == "uvpaa" {
                let available = crate::webauthn::user_verifying_platform();
                reply(state, PageReply::WebAuthn(Ok(available.to_string())));
                return;
            }
            if op == "signal" {
                // Hints for authenticators; Windows takes none.
                reply(
                    state,
                    PageReply::WebAuthn(crate::webauthn::signal(&caller, &options)),
                );
                return;
            }
            // Ceremonies show the OS's dialogs: the active tab only.
            if !active {
                reply(state, PageReply::no_authenticator(&op));
                return;
            }
            #[cfg(windows)]
            let hwnd = crate::gpu::window_of(&state.window);
            #[cfg(not(windows))]
            let hwnd = None;
            let ticket = crate::webauthn::Ticket {
                tab: tab_id,
                id,
                renderer_starts: starts,
                hwnd,
            };
            if let Err(e) = crate::webauthn::start(ticket, caller, &op, &options, waker.clone()) {
                reply(state, PageReply::WebAuthn(Err(e)));
            }
        }
        PageRequest::WebAuthnCancel => crate::webauthn::cancel(tab_id),
        PageRequest::FsWrite { origin, grant } => {
            use rustomium_storage::protocol::{Call, Reply};
            let storage = crate::partition::storage(partition);
            let path = match storage.as_ref().map(|s| {
                s.call(Call::FsGrantPath {
                    origin: origin.clone(),
                    grant,
                })
            }) {
                Some(Reply::Value(Some(p))) => p,
                _ => {
                    reply(state, PageReply::Permission("denied".into()));
                    return;
                }
            };
            // Grants are made for top-level documents; only they ask.
            if origin_of(url).as_deref() != Some(origin.as_str()) || !active {
                reply(state, PageReply::Permission("denied".into()));
                return;
            }
            if !activation {
                reply(state, PageReply::Permission("prompt".into()));
                return;
            }
            let name = Path::new(&path)
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or(path);
            let host = host_of(&origin).to_owned();
            queue(
                |tag| PagePromptView {
                    tab: tab_id,
                    tag,
                    icon: Icon::Lock,
                    title: format!("Save changes to {name}?"),
                    lines: vec![format!(
                        "{host} will be able to edit {name} until you close all tabs for this site"
                    )],
                    fields: Vec::new(),
                    choices: Vec::new(),
                    buttons: vec![
                        PromptButton::new("Don't allow", false),
                        PromptButton::new("Allow", true),
                    ],
                },
                Action::FsWrite(id, origin, grant),
            );
        }
        PageRequest::Share { title, text, url } => {
            // Only the tab in front shares (the renderer checked the
            // user activation).
            if !active {
                reply(state, PageReply::Shared(false));
                return;
            }
            #[cfg(windows)]
            if let Some(hwnd) = crate::gpu::window_of(&state.window)
                && crate::share::show_sheet(
                    hwnd,
                    tab_id,
                    id,
                    (title.clone(), text.clone(), url.clone()),
                    waker.clone(),
                )
            {
                return;
            }
            // No share sheet: the link goes to the clipboard.
            let copied = crate::share::clipboard_text(&title, &text, &url).to_owned();
            crate::clipboard::SystemClipboard::default().write(&copied, None);
            let what = if url.is_empty() { "Text" } else { "Link" };
            queue(
                |tag| PagePromptView {
                    tab: tab_id,
                    tag,
                    icon: Icon::Bell,
                    title: format!("{what} copied to the clipboard"),
                    lines: vec![copied.chars().take(120).collect()],
                    fields: Vec::new(),
                    choices: Vec::new(),
                    buttons: vec![PromptButton::new("Close", true)],
                },
                Action::Notification,
            );
            reply(state, PageReply::Shared(true));
        }
        PageRequest::MediaSession(info) => {
            if info.valid() {
                crate::media_session::update(tab_id, info, waker);
            }
        }
        PageRequest::StopCapture { source } => {
            if let Some(r) = tab_of(state, tab_id).and_then(|t| t.renderer().map(|r| r.id())) {
                crate::capture::stop(r, source);
            }
        }
        PageRequest::Notification {
            origin,
            title,
            body,
        } => {
            let allowed = origin_of(url).as_deref() == Some(origin.as_str())
                && crate::profile::permission(partition, &origin, "notifications").as_deref()
                    == Some("granted");
            if !allowed {
                return;
            }
            // At most a few waiting per tab.
            let waiting = with(|s| {
                s.prompts
                    .iter()
                    .filter(|p| p.view.tab == tab_id && matches!(p.action, Action::Notification))
                    .count()
            });
            if waiting >= 3 {
                return;
            }
            let host = host_of(&origin).to_owned();
            let mut lines = Vec::new();
            if !body.is_empty() {
                lines.push(body.chars().take(120).collect());
            }
            lines.push(host);
            queue(
                |tag| PagePromptView {
                    tab: tab_id,
                    tag,
                    icon: Icon::Bell,
                    title: title.chars().take(80).collect(),
                    lines,
                    fields: Vec::new(),
                    choices: Vec::new(),
                    buttons: vec![PromptButton::new("Close", false)],
                },
                Action::Notification,
            );
        }
        PageRequest::Fullscreen { enter } => {
            if enter {
                if !active || !activation {
                    reply(state, PageReply::Fullscreen(false));
                    return;
                }
                enter_fullscreen(state, Some(tab_id));
                defer_reply(state, tab_id, id, true);
            } else {
                let ours = with(|s| s.fullscreen.get(&state.id).copied()) == Some(Some(tab_id));
                if ours {
                    with(|s| s.fullscreen.remove(&state.id));
                    restore_window(state);
                    defer_reply(state, tab_id, id, false);
                } else {
                    reply(state, PageReply::Fullscreen(false));
                }
            }
        }
        // The renderer checked the user gesture (a page that left a lock
        // with `exitPointerLock()` may lock again without one).
        PageRequest::PointerLock { lock, .. } => {
            let ok = lock && active && state.focused && super::pointer_lock::lock(state, tab_id);
            if !lock && super::pointer_lock::locked_tab(state.id) == Some(tab_id) {
                super::pointer_lock::unlock(state, false);
            }
            reply(state, PageReply::PointerLock(ok));
        }
        // The OS state behind `navigator.keyboard.getLayoutMap()` (read on
        // this, the UI thread: Windows keeps the active layout per thread)
        // and `navigator.getBattery()`.
        PageRequest::KeyboardLayout => {
            reply(
                state,
                PageReply::KeyboardLayout(rustomium_renderer::system_info::keyboard_layout()),
            );
        }
        PageRequest::Battery => {
            reply(
                state,
                PageReply::Battery(rustomium_renderer::system_info::battery()),
            );
        }
        PageRequest::Print => {
            // Only after a click or key press (pages cannot open save
            // dialogs on their own).
            if active && activation && !super::print::is_preview(state, tab_id) {
                // Answered when the preview closes (`window.print()`
                // returns then).
                super::print::request(tab_id, Some(id));
            } else {
                reply(state, PageReply::Done);
            }
        }
    }
}

/// The page of `tab` asks that the user confirms leaving it.
pub(super) fn ask_leave(tab: u64) {
    queue(
        |tag| PagePromptView {
            tab,
            tag,
            icon: Icon::Globe,
            title: "Leave site?".into(),
            lines: vec!["Changes you made may not be saved.".into()],
            fields: Vec::new(),
            choices: Vec::new(),
            buttons: vec![
                PromptButton::new("Stay", false),
                PromptButton::new("Leave", true),
            ],
        },
        Action::Leave,
    );
    // Before any other prompt of the tab.
    with(|s| {
        if let Some(p) = s.prompts.pop() {
            s.prompts.insert(0, p);
        }
    });
}

/// The popup blocker stopped `url` in `tab`.
pub(super) fn popup_blocked(tab: u64, url: String) {
    with(|s| {
        let list = s.popups.entry(tab).or_default();
        if list.len() < 10 && !list.contains(&url) {
            list.push(url);
        }
    });
}

/// The top-level navigation of `tab` to `url` needs HTTP credentials.
pub(super) fn auth_required(tab: u64, url: &str, challenge: &str) {
    let Some(origin) = origin_of(url) else { return };
    let challenges = rustomium_net::auth::parse_challenges(challenge);
    let Some(c) = challenges.first() else {
        return;
    };
    let realm = c.realm.clone();
    // One sign-in prompt per tab.
    let exists = with(|s| {
        s.prompts
            .iter()
            .any(|p| p.view.tab == tab && matches!(p.action, Action::SignIn(..)))
    });
    if exists {
        return;
    }
    let mut lines = vec![origin.clone()];
    if !realm.is_empty() {
        lines.push(format!(
            "Realm: {}",
            realm.chars().take(60).collect::<String>()
        ));
    }
    if url.starts_with("http://") {
        lines.push("Your connection to this site is not private".into());
    }
    // A username saved for the origin is filled in (not in private
    // windows).
    let username = if crate::partition::of_tab(tab).is_private() {
        None
    } else {
        crate::profile::with_credentials(|c| {
            c.list()
                .ok()
                .and_then(|l| l.into_iter().find(|l| l.origin == origin))
                .map(|l| l.username)
        })
        .flatten()
    }
    .unwrap_or_default();
    queue(
        |tag| PagePromptView {
            tab,
            tag,
            icon: Icon::Lock,
            title: "Sign in".into(),
            lines,
            fields: vec![
                PromptField {
                    label: "Username".into(),
                    value: username,
                    secret: false,
                },
                PromptField {
                    label: "Password".into(),
                    value: String::new(),
                    secret: true,
                },
            ],
            choices: Vec::new(),
            buttons: vec![
                PromptButton::new("Cancel", false),
                PromptButton::new("Sign in", true),
            ],
        },
        Action::SignIn(url.to_owned(), origin, realm),
    );
}

impl App {
    /// The "pop-ups blocked" toolbar button: shows what was blocked, with
    /// "Always allow" for the site.
    pub(super) fn popups_clicked(&mut self) {
        let Some(state) = self.windows.get_mut(self.current) else {
            return;
        };
        let Some(tab) = active_tab(state) else { return };
        let Some(url) = state
            .tabs
            .iter()
            .find(|t| t.id == tab)
            .map(|t| t.url.clone())
        else {
            return;
        };
        let Some(origin) = origin_of(&url) else {
            return;
        };
        let blocked = with(|s| s.popups.get(&tab).cloned().unwrap_or_default());
        if blocked.is_empty() {
            return;
        }
        let mut lines = vec![format!("Pop-ups from {} were blocked:", host_of(&origin))];
        lines.extend(
            blocked
                .iter()
                .take(3)
                .map(|u| u.chars().take(60).collect::<String>()),
        );
        with(|s| {
            s.prompts
                .retain(|p| !(p.view.tab == tab && matches!(p.action, Action::Popups(_))));
        });
        queue(
            |tag| PagePromptView {
                tab,
                tag,
                icon: Icon::PopupBlocked,
                title: "Pop-ups blocked".into(),
                lines,
                fields: Vec::new(),
                choices: Vec::new(),
                buttons: vec![
                    PromptButton::new("Always allow", false),
                    PromptButton::new("Done", true),
                ],
            },
            Action::Popups(origin),
        );
        sync_chrome(state);
        if state.shell.needs_redraw() {
            state.window.request_redraw();
        }
    }

    /// The user answered a prompt.
    pub(super) fn prompt_answered(&mut self, answer: &PromptAnswer) {
        let pending = with(|s| {
            let i = s
                .prompts
                .iter()
                .position(|p| p.view.tab == answer.tab && p.view.tag == answer.tag)?;
            Some(s.prompts.remove(i))
        });
        let Some(pending) = pending else { return };
        let Some(state) = self
            .windows
            .iter_mut()
            .find(|w| w.tabs.iter().any(|t| t.id == answer.tab))
        else {
            return;
        };
        let scroll = state.shell.page_scroll(answer.tab).y;
        let Some(tab) = state.tabs.iter_mut().find(|t| t.id == answer.tab) else {
            return;
        };
        let partition = tab.partition();
        // HTTP sign-ins go to the tab's own network service.
        let net = Some(tab.net().clone());
        match pending.action {
            Action::Permission(id, origin, name) => {
                let decision = match answer.button {
                    Some(1) => Some("granted"),
                    Some(0) => Some("denied"),
                    _ => None,
                };
                if let Some(d) = decision {
                    crate::profile::set_permission(partition, &origin, &name, Some(d));
                    tab.refresh_permissions();
                } else if name == "geolocation" {
                    with(|s| s.location_dismissed.insert(answer.tab));
                }
                tab.page_reply(
                    id,
                    PageReply::Permission(decision.unwrap_or("prompt").into()),
                );
            }
            Action::SignIn(url, origin, realm) => {
                if answer.button == Some(1)
                    && let (Some(net), [user, pass, ..]) = (net, answer.fields.as_slice())
                {
                    net.set_http_auth(&origin, &realm, user, pass);
                    tab.navigate(&url, NavAction::Replace, scroll);
                }
            }
            Action::Popups(origin) => {
                if answer.button == Some(0) {
                    crate::profile::set_permission(partition, &origin, "popups", Some("granted"));
                    tab.refresh_permissions();
                    with(|s| s.popups.remove(&answer.tab));
                }
            }
            Action::Notification => {}
            Action::Leave => {
                let leave = answer.button == Some(1);
                let updates = tab.user_answered(leave);
                let (url, title) = (tab.url.clone(), tab.title.clone());
                if leave {
                    if updates.iter().any(|u| matches!(u, TabUpdate::Closable)) {
                        self.closable.push(answer.tab);
                    }
                } else {
                    // The tab shows the page's URL and title again, and a
                    // window that was closing stays, with its other tabs.
                    if std::mem::take(&mut state.closing) {
                        for t in &mut state.tabs {
                            t.user_answered(false);
                        }
                        with(|s| {
                            s.prompts.retain(|p| {
                                !(matches!(p.action, Action::Leave)
                                    && state.tabs.iter().any(|t| t.id == p.view.tab))
                            });
                        });
                    }
                    state.shell.set_tab_loading(answer.tab, false);
                    let shown = if url == super::NEW_TAB_URL { "" } else { &url };
                    state.shell.set_tab_url(answer.tab, shown);
                    if !title.is_empty() {
                        state.shell.set_tab_title(answer.tab, &title);
                    }
                }
            }
            Action::FsWrite(id, origin, grant) => {
                let allow = answer.button == Some(1);
                if allow && let Some(storage) = crate::partition::storage(partition) {
                    storage.call(rustomium_storage::protocol::Call::FsSetWrite {
                        origin,
                        grant,
                        write: true,
                    });
                }
                let state = if allow { "granted" } else { "denied" };
                tab.page_reply(id, PageReply::Permission(state.into()));
            }
            Action::PickWrite(id, origin, entry) => {
                if answer.button == Some(1)
                    && let Some(storage) = crate::partition::storage(partition)
                {
                    storage.call(rustomium_storage::protocol::Call::FsSetWrite {
                        origin,
                        grant: entry.grant,
                        write: true,
                    });
                    tab.page_reply(id, PageReply::Entries(Ok(vec![entry])));
                } else {
                    tab.page_reply(id, PageReply::Entries(Err(crate::file_access::aborted())));
                }
            }
            Action::Media(id, origin, request) => {
                use rustomium_media::capture::request::CaptureError;
                let names = crate::capture::permissions_of(&request);
                match answer.button {
                    Some(2) => {
                        for n in &names {
                            crate::profile::set_permission(partition, &origin, n, Some("granted"));
                        }
                        tab.refresh_permissions();
                    }
                    Some(1) => {
                        crate::capture::grant_once(partition, &origin, &names);
                        tab.refresh_permissions();
                    }
                    Some(_) => {
                        for n in &names {
                            crate::profile::set_permission(partition, &origin, n, Some("denied"));
                        }
                        tab.refresh_permissions();
                        tab.page_reply(id, PageReply::Media(Err(CaptureError::denied())));
                    }
                    None => tab.page_reply(id, PageReply::Media(Err(CaptureError::dismissed()))),
                }
                if matches!(answer.button, Some(1 | 2)) {
                    let waker = self.waker.clone();
                    start_capture(state, answer.tab, id, origin, *request, &waker);
                }
            }
            Action::Display(id, origin, request, picks) => {
                use rustomium_media::capture::request::CaptureError;
                let pick = match (answer.button, answer.choice) {
                    (Some(1), Some(i)) => picks.get(i).cloned(),
                    _ => None,
                };
                match pick {
                    Some(pick) => {
                        let waker = self.waker.clone();
                        start_display(state, answer.tab, id, origin, *request, pick, &waker);
                    }
                    None => tab.page_reply(id, PageReply::Media(Err(CaptureError::denied()))),
                }
            }
        }
        sync_chrome(state);
        if state.shell.needs_redraw() {
            state.window.request_redraw();
        }
    }

    /// Delivers finished file choosers and dropped files, and sends
    /// changed permissions to every renderer (each poll).
    pub(super) fn poll_page_requests(&mut self) {
        for (tab, id, files) in crate::page_requests::finished_choosers() {
            let asked = with(|s| match s.choosers.get(&tab) {
                Some(c) if c.0 == id => s.choosers.remove(&tab),
                _ => None,
            });
            let Some((_, starts, url)) = asked else {
                continue;
            };
            if let Some(t) = self
                .windows
                .iter_mut()
                .flat_map(|w| w.tabs.iter_mut())
                .find(|t| t.id == tab)
                // The site that asked is still there (same renderer, same
                // origin): the files are for it only.
                .filter(|t| t.renderer_starts() == starts && origin_of(&t.url) == origin_of(&url))
            {
                t.page_reply(id, PageReply::Files(files));
            }
        }
        for (tab, id, starts, result) in crate::webauthn::finished() {
            if let Some(t) = self
                .windows
                .iter_mut()
                .flat_map(|w| w.tabs.iter_mut())
                .find(|t| t.id == tab && t.renderer_starts() == starts)
            {
                t.page_reply(id, PageReply::WebAuthn(result));
            }
        }
        let mut prompted = false;
        for (tab, id, request, paths) in crate::file_access::finished_pickers() {
            let asked = with(|s| match s.choosers.get(&tab) {
                Some(c) if c.0 == id => s.choosers.remove(&tab),
                _ => None,
            });
            let Some((_, starts, url)) = asked else {
                continue;
            };
            let Some(t) = self
                .windows
                .iter_mut()
                .flat_map(|w| w.tabs.iter_mut())
                .find(|t| t.id == tab)
                // The document that asked is still there.
                .filter(|t| t.renderer_starts() == starts && origin_of(&t.url) == origin_of(&url))
            else {
                continue;
            };
            let storage = crate::partition::storage(t.partition());
            let (result, notice) =
                crate::file_access::grant_picked(storage.as_ref(), &request, &paths);
            if let Some(line) = notice {
                prompted = true;
                queue(
                    |tag| PagePromptView {
                        tab,
                        tag,
                        icon: Icon::Lock,
                        title: "Can't open this".into(),
                        lines: vec![line],
                        fields: Vec::new(),
                        choices: Vec::new(),
                        buttons: vec![PromptButton::new("Close", true)],
                    },
                    Action::Notification,
                );
            }
            match result {
                // A directory with write access: ask first.
                Ok(mut entries) if request.write && entries.len() == 1 => {
                    prompted = true;
                    let entry = entries.remove(0);
                    let host = host_of(&request.origin).to_owned();
                    let name = entry.name.clone();
                    queue(
                        |tag| PagePromptView {
                            tab,
                            tag,
                            icon: Icon::Lock,
                            title: format!("Let {host} edit files?"),
                            lines: vec![format!(
                                "{host} will be able to edit files in {name} until you close all tabs for this site"
                            )],
                            fields: Vec::new(),
                            choices: Vec::new(),
                            buttons: vec![
                                PromptButton::new("Cancel", false),
                                PromptButton::new("Edit files", true),
                            ],
                        },
                        Action::PickWrite(id, request.origin.clone(), entry),
                    );
                }
                r => t.page_reply(id, PageReply::Entries(r)),
            }
        }
        if prompted {
            for state in &mut self.windows {
                sync_chrome(state);
                if state.shell.needs_redraw() {
                    state.window.request_redraw();
                }
            }
        }
        for state in &mut self.windows {
            flush_fullscreen_replies(state);
        }
        for (tab, result) in super::print::finished() {
            let (title, lines) = match result {
                Ok((title, line)) => (title, vec![line]),
                Err(e) if e == "canceled" => continue,
                Err(e) => ("Printing failed".to_owned(), vec![e]),
            };
            queue(
                |tag| PagePromptView {
                    tab,
                    tag,
                    icon: Icon::Download,
                    title,
                    lines,
                    fields: Vec::new(),
                    choices: Vec::new(),
                    buttons: vec![PromptButton::new("Close", true)],
                },
                Action::Notification,
            );
            for state in &mut self.windows {
                sync_chrome(state);
                if state.shell.needs_redraw() {
                    state.window.request_redraw();
                }
            }
        }
        let dropped = with(|s| std::mem::take(&mut s.dropped));
        if !dropped.is_empty() {
            self.drop_files(dropped);
        }
        self.poll_capture();
        // Finished shares (the OS share sheet).
        for (tab, id, shared) in crate::share::finished() {
            if let Some(t) = self
                .windows
                .iter_mut()
                .flat_map(|w| w.tabs.iter_mut())
                .find(|t| t.id == tab)
            {
                t.page_reply(id, rustomium_renderer::protocol::PageReply::Shared(shared));
            }
        }
        // Gamepad snapshots go to the focused window's active tab.
        let focused = self.windows.iter().find(|w| w.focused).and_then(active_tab);
        if let Some((tab, pads)) = crate::gamepad::poll(focused)
            && let Some(t) = self
                .windows
                .iter_mut()
                .flat_map(|w| w.tabs.iter_mut())
                .find(|t| t.id == tab)
        {
            t.page_reply(0, rustomium_renderer::protocol::PageReply::Gamepads(pads));
        }
        // Whether the user is there.
        for ((tab, renderer, id), now) in crate::idle::poll() {
            let tabs = self.windows.iter_mut().flat_map(|w| w.tabs.iter_mut());
            if let Some(t) = tabs.into_iter().find(|t| t.id == tab) {
                let state = Some(now);
                t.reply_to_renderer(renderer, 0, PageReply::Idle { id, state });
            }
        }
        // How the pages' speech goes.
        for (tab, renderer, event) in crate::speech::poll() {
            if let Some(t) = self
                .windows
                .iter_mut()
                .flat_map(|w| w.tabs.iter_mut())
                .find(|t| t.id == tab)
            {
                t.reply_to_renderer(renderer, 0, PageReply::Speech(event));
            }
        }
        // Positions, to the pages that wait and still have the permission.
        for (tab, renderer, reading) in crate::geolocation::poll() {
            if let Some(t) = self
                .windows
                .iter_mut()
                .flat_map(|w| w.tabs.iter_mut())
                .find(|t| t.id == tab)
            {
                t.position(renderer, reading);
            }
        }
        // Media keys and the OS media overlay's buttons.
        for (tab, reply) in crate::media_session::take_actions() {
            if let Some(t) = self
                .windows
                .iter_mut()
                .flat_map(|w| w.tabs.iter_mut())
                .find(|t| t.id == tab)
            {
                t.page_reply(0, reply);
            }
        }
        for state in &mut self.windows {
            for t in &mut state.tabs {
                t.refresh_permissions();
            }
        }
    }

    /// Capture (WebRTC v3): finished grants and device lists to their
    /// documents, ended sessions and device changes to the renderers,
    /// one-time grants expiring with the last tab of their origin, and the
    /// in-use indicators.
    fn poll_capture(&mut self) {
        for (tab, renderer, id, reply) in crate::capture::finished() {
            let t = self
                .windows
                .iter_mut()
                .flat_map(|w| w.tabs.iter_mut())
                .find(|t| t.id == tab);
            let delivered = t.is_some_and(|t| t.reply_to_renderer(renderer, id, reply.clone()));
            // The document is gone: its new sources end at once.
            if !delivered && let rustomium_renderer::protocol::PageReply::Media(Ok(tracks)) = reply
            {
                for tr in tracks {
                    crate::capture::stop(renderer, tr.source);
                }
            }
        }
        for (renderer, source) in crate::capture::ended() {
            for t in self.windows.iter_mut().flat_map(|w| w.tabs.iter_mut()) {
                if t.reply_to_renderer(
                    renderer,
                    0,
                    rustomium_renderer::protocol::PageReply::CaptureEnded(source),
                ) {
                    break;
                }
            }
        }
        if crate::capture::devices_changed() {
            for t in self.windows.iter_mut().flat_map(|w| w.tabs.iter_mut()) {
                t.page_reply(0, rustomium_renderer::protocol::PageReply::DevicesChanged);
            }
        }
        // The network service exposes host addresses to origins with
        // camera or microphone permission (as Chrome).
        static SENT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(u64::MAX);
        let version = crate::profile::permissions_version();
        if SENT.swap(version, std::sync::atomic::Ordering::AcqRel) != version {
            use crate::partition::Partition;
            let nets = [
                (Partition::Normal, crate::profile::current_net()),
                (Partition::Private, crate::partition::running_private_net()),
            ];
            for (partition, net) in nets {
                let Some(net) = net else { continue };
                let mut access: Vec<String> = crate::profile::permission_entries(partition)
                    .into_iter()
                    .filter(|(_, n, st)| (n == "camera" || n == "microphone") && st == "granted")
                    .map(|(o, _, _)| o)
                    .chain(
                        crate::capture::once_entries(partition)
                            .into_iter()
                            .map(|(o, _)| o),
                    )
                    .collect();
                access.sort();
                access.dedup();
                net.set_media_access(access);
            }
        }
        let mut origins: std::collections::HashSet<String> = self
            .windows
            .iter()
            .flat_map(|w| w.tabs.iter())
            .filter_map(|t| origin_of(&t.url))
            .collect();
        origins.extend(crate::capture::capturing_origins());
        crate::capture::expire_once(&origins);
        for state in &mut self.windows {
            let mut changed = false;
            for t in &state.tabs {
                changed |= state
                    .shell
                    .set_tab_capture(t.id, crate::capture::tab_capture(t.id));
            }
            // The sharing bar: while a tab of the window shares a surface.
            let sharing = state.tabs.iter().find_map(|t| {
                let (origin, surface) = crate::capture::tab_sharing(t.id)?;
                let what = match surface {
                    rustomium_media::capture::display::DisplaySurface::Monitor => "your screen",
                    rustomium_media::capture::display::DisplaySurface::Window => "a window",
                    rustomium_media::capture::display::DisplaySurface::Browser => "a tab",
                };
                Some(rustomium_ui::shell::SharingView {
                    tab: t.id,
                    text: format!("{} is sharing {what}.", host_of(&origin)),
                })
            });
            changed |= state.shell.set_sharing(sharing);
            if changed {
                state.window.request_redraw();
            }
        }
    }

    /// Files dropped on windows: the page under the pointer gets them (a
    /// file input there selects them).
    fn drop_files(&mut self, dropped: Vec<(WindowId, PathBuf)>) {
        let mut by_window: HashMap<WindowId, Vec<PathBuf>> = HashMap::new();
        for (w, p) in dropped {
            by_window.entry(w).or_default().push(p);
        }
        for (w, paths) in by_window {
            let Some(state) = self.windows.iter_mut().find(|s| s.id == w) else {
                continue;
            };
            let scale = state.window.scale_factor();
            let pos = rustomium_gfx::Point::new(
                (state.cursor.x / scale) as f32,
                (state.cursor.y / scale) as f32,
            );
            let Some(point) = state.shell.page_point(pos) else {
                continue;
            };
            let Some(id) = active_tab(state) else {
                continue;
            };
            let files = crate::page_requests::read_files(&paths);
            if let Some(t) = state.tabs.iter_mut().find(|t| t.id == id) {
                t.drop_files(point.x, point.y, files);
            }
        }
    }
}

/// A file was dropped on a window (delivered at the next poll, when all
/// files of the drop arrived).
pub(super) fn file_dropped(window: WindowId, path: PathBuf) {
    with(|s| s.dropped.push((window, path)));
}

/// Enters fullscreen for the page of `tab` (`None`: F11).
fn enter_fullscreen(state: &mut WindowState, tab: Option<u64>) {
    with(|s| s.fullscreen.insert(state.id, tab));
    state
        .window
        .set_fullscreen(Some(Fullscreen::Borderless(None)));
    state.shell.set_fullscreen(true);
    state.window.request_redraw();
}

fn restore_window(state: &mut WindowState) {
    state.window.set_fullscreen(None);
    state.shell.set_fullscreen(false);
    state.window.request_redraw();
}

/// Leaves fullscreen; the page that asked for it is told.
fn leave_fullscreen(state: &mut WindowState) {
    let Some(was) = with(|s| s.fullscreen.remove(&state.id)) else {
        return;
    };
    restore_window(state);
    if let Some(tab) = was {
        defer_reply(state, tab, 0, false);
    }
}

/// F11 and Escape: F11 toggles fullscreen; Escape leaves it. Returns
/// whether the key was used.
pub(super) fn fullscreen_key(state: &mut WindowState, key: &rustomium_ui::Key) -> bool {
    use rustomium_ui::{Key, NamedKey};
    match key {
        Key::Named(NamedKey::F11) => {
            if with(|s| s.fullscreen.contains_key(&state.id)) {
                leave_fullscreen(state);
            } else {
                enter_fullscreen(state, None);
            }
            true
        }
        // Esc unlocks a locked pointer first (and leaves fullscreen too,
        // as in Chrome).
        Key::Named(NamedKey::Escape) if super::pointer_lock::locked_tab(state.id).is_some() => {
            super::pointer_lock::unlock(state, true);
            if with(|s| s.fullscreen.contains_key(&state.id)) {
                leave_fullscreen(state);
            }
            true
        }
        Key::Named(NamedKey::Escape) if with(|s| s.fullscreen.contains_key(&state.id)) => {
            leave_fullscreen(state);
            true
        }
        _ => false,
    }
}
