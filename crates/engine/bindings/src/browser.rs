//! Page features that need the browser's UI or privileged state: the file
//! chooser of `<input type=file>` (`input.files`, `showPicker()`),
//! permissions (`navigator.permissions.query()`, `Notification`), the
//! Fullscreen API, `window.print()`, the popup blocker's reports, and the
//! OS state some APIs report: the keyboard layout
//! (`navigator.keyboard.getLayoutMap()`) and the battery
//! (`navigator.getBattery()`).
//!
//! The script-facing API is written in JavaScript ([`BROWSER_PRELUDE`]).
//! Requests go to the embedder through [`crate::ViewHost::browser_request`]
//! and are answered later with [`deliver_browser_reply`]. The renderer is
//! not trusted with any of it: the browser process shows the file chooser
//! and reads only the files the user picked, keeps the permission store and
//! decides about fullscreen; it also checks user activation on its side.
//! Requests that need transient user activation consume it here first.

use std::sync::Arc;

use oxide_js::vm::{CallCtx, JsResult, Value, Vm};
use rustomium_dom::NodeId;
use rustomium_dom::forms::SelectedFile;
use rustomium_forms::types::{InputType, input_type};

use crate::state::env;

/// The script-facing implementation, in JavaScript.
pub const BROWSER_PRELUDE: &str = include_str!("browser.js");

/// Most files a single chooser request may return.
pub const MAX_CHOSEN_FILES: usize = 1000;
/// Most bytes (all files together) a single chooser request may return.
pub const MAX_CHOSEN_BYTES: u64 = 30 * 1024 * 1024;

/// A request to the browser.
#[derive(Debug, Clone, PartialEq)]
pub enum BrowserRequest {
    /// Show the file chooser of an `<input type=file>` (answered with
    /// [`BrowserReply::Files`]; an empty list means canceled).
    ChooseFiles {
        /// The `accept` attribute (comma-separated MIME types and
        /// extensions; empty: any file).
        accept: String,
        /// `multiple`.
        multiple: bool,
        /// `webkitdirectory`: choose a folder (all its files).
        directory: bool,
    },
    /// Ask the user for a permission (answered with
    /// [`BrowserReply::Permission`]).
    Permission {
        /// The permission name (`notifications`).
        name: String,
        /// The origin of the requesting document.
        origin: String,
    },
    /// Enter (`true`) or leave fullscreen (answered with
    /// [`BrowserReply::Fullscreen`]).
    Fullscreen {
        /// Enter.
        enter: bool,
    },
    /// Lock (`lock`) or unlock the pointer (Pointer Lock 2.0; answered
    /// with [`BrowserReply::PointerLock`]).
    PointerLock {
        /// Lock.
        lock: bool,
        /// `unadjustedMovement`: raw, unaccelerated deltas.
        unadjusted: bool,
    },
    /// `window.print()` (answered with [`BrowserReply::Done`]).
    Print,
    /// The OS keyboard layout (answered with
    /// [`BrowserReply::KeyboardLayout`]).
    KeyboardLayout,
    /// The battery status (answered with [`BrowserReply::Battery`]).
    Battery,
    /// Show a notification (`new Notification()` with the permission
    /// granted; not answered).
    Notification {
        /// The origin of the document.
        origin: String,
        /// The title.
        title: String,
        /// The body text.
        body: String,
    },
    /// `getUserMedia()` (WebRTC v3; answered with [`BrowserReply::Media`]).
    /// The renderer checked the secure context and the `camera` /
    /// `microphone` permissions policy; the browser decides (prompt,
    /// stored decision) and opens the devices.
    Media {
        /// The requesting document's origin.
        origin: String,
        /// The normalized constraints.
        request: Box<rustomium_media::capture::request::CaptureRequest>,
    },
    /// `enumerateDevices()` (answered with [`BrowserReply::Devices`]).
    Devices {
        /// The requesting document's origin.
        origin: String,
    },
    /// Every track of capture source `source` stopped (not answered).
    StopCapture {
        /// The source.
        source: u64,
    },
    /// The top-level document's media session changed (not answered):
    /// the browser shows it in the OS media overlay and sends the OS
    /// media keys back as [`BrowserReply::MediaSessionAction`].
    MediaSession(crate::mediasession::MediaSessionState),
    /// The page took its first screen wake lock (`hold`) or released its
    /// last one (not answered): the browser keeps the display on while
    /// any page holds one.
    WakeLock {
        /// Whether a lock is held now.
        hold: bool,
    },
    /// `navigator.share()` (answered with [`BrowserReply::Shared`]): the
    /// renderer checked user activation and validated the data (the URL
    /// is an absolute http(s) URL or empty).
    Share {
        /// The title (may be empty).
        title: String,
        /// The text (may be empty).
        text: String,
        /// The URL (may be empty).
        url: String,
    },
    /// The page reads gamepads (`watch`: `getGamepads()` or a gamepad
    /// event listener) or no longer does (not answered): the browser then
    /// sends the focused page [`BrowserReply::Gamepads`] when they change.
    Gamepads {
        /// Whether the page reads gamepads now.
        watch: bool,
    },
    /// Documents wait for a position (`active`; each time a new one is
    /// wanted) or no longer do (not answered): the browser sends
    /// [`BrowserReply::Geolocation`] while they do.
    Geolocation {
        /// Whether a document waits.
        active: bool,
        /// Whether one asked for high accuracy.
        high_accuracy: bool,
    },
    /// `requestPictureInPicture()`: answered with
    /// [`BrowserReply::PictureInPicture`].
    PictureInPicture(crate::pip::PipVideo),
    /// The video in Picture-in-Picture now (not answered); `None`: the
    /// page has none any more.
    PictureInPictureState(Option<crate::pip::PipVideo>),
    /// Speech synthesis (not answered; [`BrowserReply::Speech`] says how it
    /// goes).
    Speech(crate::speech::SpeechRequest),
    /// `EyeDropper.open()` (answered with [`BrowserReply::EyeDropper`]).
    EyeDropper,
    /// The page gave up on it (not answered).
    EyeDropperStop,
    /// An idle detector starts ([`BrowserReply::Idle`] while it runs).
    IdleWatch {
        /// Its number.
        id: u64,
        /// The seconds without input that make the user idle.
        after: u32,
    },
    /// An idle detector stops (not answered).
    IdleStop {
        /// Its number.
        id: u64,
    },
    /// `GamepadHapticActuator.playEffect()` / `reset()` (not answered;
    /// the browser plays it only for the focused page).
    GamepadEffect(crate::gamepad::GamepadEffect),
    /// A File System Access picker (answered with
    /// [`BrowserReply::Entries`]): the renderer validated the options and
    /// checked the user activation and that the document is same-origin
    /// with the top-level one.
    PickEntries(rustomium_storage::protocol::PickRequest),
    /// `requestPermission({mode: 'readwrite'})` of a picked entry (answered
    /// with [`BrowserReply::Permission`]).
    FsWrite {
        /// The requesting document's origin.
        origin: String,
        /// The grant.
        grant: u64,
    },
    /// A Web Authentication ceremony (`create`, `get`) or question
    /// (`uvpaa`: is there a user-verifying platform authenticator?),
    /// answered with [`BrowserReply::WebAuthn`]. The renderer converted
    /// and checked the options; the browser checks the caller and the
    /// relying party ID again.
    WebAuthn {
        /// `create`, `get`, `signal` or `uvpaa`.
        op: String,
        /// The requesting document's origin.
        origin: String,
        /// The top-level document's origin.
        top_origin: String,
        /// The document is not same-origin with all its ancestors.
        cross_origin: bool,
        /// The options (JSON, binary members as base64url).
        options: String,
    },
    /// Cancels the page's Web Authentication ceremony (its signal
    /// aborted). Not answered.
    WebAuthnCancel,
    /// `navigator.credentials.store()` of a `PasswordCredential`: offer to
    /// save it (the password manager's checks apply). Not answered.
    StorePassword {
        /// The username (the credential's `id`).
        username: String,
        /// The password.
        password: String,
    },
}

/// The browser's answer to a [`BrowserRequest`], or (with request id 0) an
/// event the browser started.
#[derive(Debug, Clone, PartialEq)]
pub enum BrowserReply {
    /// The chosen files (empty: canceled).
    Files(Vec<SelectedFile>),
    /// The permission's state after the prompt: `granted`, `denied` or
    /// `prompt` (dismissed).
    Permission(String),
    /// Fullscreen is (`true`) or is not in effect now. With id 0: the
    /// browser left fullscreen (Esc, F11, a tab switch).
    Fullscreen(bool),
    /// The pointer is (`true`) or is not locked now. With id 0: the
    /// browser unlocked it (Esc, focus lost, a tab switch).
    PointerLock(bool),
    /// Done.
    Done,
    /// The keyboard layout: `KeyboardEvent.code` → the key's character
    /// without modifiers (empty: unavailable).
    KeyboardLayout(Vec<(String, String)>),
    /// The battery status.
    Battery(BatteryStatus),
    /// Files the user dropped on element `.0` (with request id 0): a file
    /// input gets them as its selection.
    DropFiles(NodeId, Vec<SelectedFile>),
    /// `getUserMedia()`'s tracks, or why not.
    Media(
        Result<
            Vec<rustomium_media::capture::request::GrantedTrack>,
            rustomium_media::capture::request::CaptureError,
        >,
    ),
    /// `enumerateDevices()`'s list.
    Devices(Vec<rustomium_media::capture::request::PageDevice>),
    /// (Request id 0.) Capture source `.0` ended (device gone, the user
    /// stopped it or revoked the permission): its tracks end.
    CaptureEnded(u64),
    /// (Request id 0.) Devices were added or removed (`devicechange`).
    DevicesChanged,
    /// (Request id 0.) A media key or a button of the OS media overlay
    /// (see [`BrowserRequest::MediaSession`]).
    MediaSessionAction(crate::mediasession::MediaSessionAction),
    /// Whether the user shared (`false`: canceled or failed).
    Shared(bool),
    /// (Request id 0.) The gamepads now, for the focused page (after a
    /// user gesture on a pad; see [`BrowserRequest::Gamepads`]).
    Gamepads(Vec<crate::gamepad::GamepadSnapshot>),
    /// (Request id 0.) The position, or why there is none (see
    /// [`BrowserRequest::Geolocation`]).
    Geolocation(Result<crate::geolocation::GeoPosition, crate::geolocation::GeoError>),
    /// The answer to [`BrowserRequest::PictureInPicture`], and (request id
    /// 0) what happens to the window.
    PictureInPicture(crate::pip::PipEvent),
    /// (Request id 0.) What happens to the page's speech.
    Speech(crate::speech::SpeechEvent),
    /// The colour the user picked (`#rrggbb`), if they did.
    EyeDropper(Option<String>),
    /// (Request id 0.) What an idle detector sees (`None`: nothing, it is
    /// refused).
    Idle {
        /// Its number.
        id: u64,
        /// Whether the user is there.
        state: Option<crate::desktop::IdleState>,
    },
    /// The picked entries, or the error (a `DOMException` name and
    /// message: `AbortError` when the user canceled).
    Entries(Result<Vec<rustomium_storage::protocol::PickedEntry>, (String, String)>),
    /// A Web Authentication result (JSON for the page) or the error (a
    /// `DOMException` name and message).
    WebAuthn(Result<String, (String, String)>),
}

/// The battery status the Battery Status API reports
/// (<https://w3c.github.io/battery/>).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BatteryStatus {
    /// Charging (or on AC power).
    pub charging: bool,
    /// Seconds until fully charged (`None`: unknown, `Infinity`).
    pub charging_time: Option<u32>,
    /// Seconds until empty (`None`: unknown or charging, `Infinity`).
    pub discharging_time: Option<u32>,
    /// The charge level in percent (0–100).
    pub level_percent: u8,
}

impl BatteryStatus {
    /// A desktop's without a battery: charging, full.
    pub const NO_BATTERY: BatteryStatus = BatteryStatus {
        charging: true,
        charging_time: Some(0),
        discharging_time: None,
        level_percent: 100,
    };
}

/// Most entries of a [`BrowserReply::KeyboardLayout`].
pub const MAX_LAYOUT_KEYS: usize = 64;

/// The state of a permission for an origin.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PermissionState {
    /// Allowed.
    Granted,
    /// Blocked (also: not supported).
    Denied,
    /// Not decided: a request prompts.
    Prompt,
}

impl PermissionState {
    /// The `PermissionState` keyword.
    pub fn as_str(self) -> &'static str {
        match self {
            PermissionState::Granted => "granted",
            PermissionState::Denied => "denied",
            PermissionState::Prompt => "prompt",
        }
    }

    /// Parses a keyword (`default` counts as `prompt`).
    pub fn parse(s: &str) -> PermissionState {
        match s {
            "granted" => PermissionState::Granted,
            "prompt" | "default" => PermissionState::Prompt,
            _ => PermissionState::Denied,
        }
    }
}

thread_local! {
    /// Pending file chooser requests: request id → input element.
    static PENDING_FILES: std::cell::RefCell<Vec<(u64, NodeId)>> =
        const { std::cell::RefCell::new(Vec::new()) };
    /// The requests to enter fullscreen not answered yet.
    static PENDING_FULLSCREEN: std::cell::RefCell<Vec<u64>> =
        const { std::cell::RefCell::new(Vec::new()) };
}

/// Refuses the pending fullscreen requests of the window with `realm`,
/// which is going away (their promises are rejected).
pub(crate) fn refuse_fullscreen_requests(vm: &mut Vm, realm: oxide_js::vm::RealmId) {
    let ids = PENDING_FULLSCREEN.with(|p| p.borrow().clone());
    for id in ids {
        let cb = env(vm)
            .state
            .borrow()
            .net_callbacks
            .iter()
            .find(|(i, _)| *i == id)
            .map(|(_, cb)| cb.clone());
        let Some(cb) = cb else { continue };
        let theirs = cb
            .as_object()
            .is_some_and(|o| vm.get_function_realm(o).is_ok_and(|r| r == realm));
        if theirs {
            env(vm)
                .state
                .borrow_mut()
                .net_callbacks
                .retain(|(i, _)| *i != id);
            if let Err(t) = vm.call(&cb, Value::Undefined, &[Value::Bool(false)]) {
                let _ = crate::dom::events::report_exception(vm, t);
            }
        }
    }
}

/// Reports the file inputs whose file chooser is open: the browser's
/// answer fires `input` and `change` at them (garbage collection roots).
pub(crate) fn trace_pending_file_inputs(report: &mut dyn FnMut(NodeId)) {
    PENDING_FILES.with(|p| {
        if let Ok(p) = p.try_borrow() {
            p.iter().for_each(|&(_, n)| report(n));
        }
    });
}

fn node_arg(vm: &Vm, v: &Value) -> Option<NodeId> {
    crate::rt::wrap::node_of_value(vm, v)
}

fn next_id(vm: &Vm) -> u64 {
    let env = env(vm);
    let mut st = env.state.borrow_mut();
    st.next_net_id += 1;
    st.next_net_id
}

/// The origin of the document of the running script's window, and of the
/// top-level window.
fn origins(vm: &Vm) -> (String, String) {
    let env = env(vm);
    let current = crate::frames::current_window(vm)
        .map(|w| w.origin.borrow().clone())
        .unwrap_or_default();
    // An out-of-process frame's top-level document is in another
    // renderer: the browser told its origin.
    let top = match crate::oopif::context(&env) {
        Some(c) => c.top_origin,
        None => env
            .windows
            .borrow()
            .first()
            .map(|w| w.origin.borrow().clone())
            .unwrap_or_default(),
    };
    (current, top)
}

fn is_file_input(vm: &Vm, el: NodeId) -> bool {
    let env = env(vm);
    let dom = env.dom.borrow();
    dom.contains(el) && dom.is_html_element(el, "input") && input_type(&dom, el) == InputType::File
}

/// Shows the file chooser for the file input `el` (its activation
/// behaviour, `showPicker()`): needs transient user activation, which it
/// consumes. Returns whether the request went to the browser.
pub fn show_file_picker(vm: &mut Vm, el: NodeId) -> bool {
    if !is_file_input(vm, el) {
        return false;
    }
    let Some(host) = crate::view::host_of(vm) else {
        return false;
    };
    let (accept, multiple, directory, disabled) = {
        let env = env(vm);
        let dom = env.dom.borrow();
        (
            dom.get_attribute(el, "accept").unwrap_or("").to_owned(),
            dom.has_attribute(el, "multiple"),
            dom.has_attribute(el, "webkitdirectory"),
            rustomium_forms::owner::is_disabled(&dom, el),
        )
    };
    if disabled {
        return false;
    }
    // A chooser for this input is already open.
    if PENDING_FILES.with(|p| p.borrow().iter().any(|&(_, n)| n == el)) {
        return false;
    }
    if !host.consume_user_activation() {
        crate::dom::window::console_message(
            vm,
            "warn",
            "File chooser dialog can only be shown with a user activation.",
        );
        return false;
    }
    let id = next_id(vm);
    PENDING_FILES.with(|p| p.borrow_mut().push((id, el)));
    let sent = host.browser_request(
        id,
        BrowserRequest::ChooseFiles {
            accept,
            multiple,
            directory,
        },
    );
    if !sent {
        PENDING_FILES.with(|p| p.borrow_mut().retain(|&(i, _)| i != id));
    }
    sent
}

/// Sets the selected files of the file input `el` as the user's choice and
/// fires `input` and `change` (HTML "update the file selection"). A choice
/// equal to the current selection fires `cancel` instead.
pub fn choose_files(vm: &mut Vm, el: NodeId, files: Vec<SelectedFile>) -> JsResult<()> {
    if !is_file_input(vm, el) {
        return Ok(());
    }
    let w = crate::rt::wrap_node(vm, el);
    let unchanged = {
        let env = env(vm);
        let dom = env.dom.borrow();
        let old = rustomium_forms::value::files(&dom, el);
        old.len() == files.len()
            && old
                .iter()
                .zip(&files)
                .all(|(a, b)| a.name == b.name && a.relative_path == b.relative_path)
    };
    if files.is_empty() || unchanged {
        crate::dom::events::fire_event(vm, w, "cancel", true, false)?;
        return Ok(());
    }
    crate::dom::node::with_dom_mut(vm, |d| {
        rustomium_forms::value::set_files(d, el, files);
        d.control_state_mut(el).user_interacted = true;
    });
    let e = crate::dom::events::new_trusted_event(vm, "input", true, false);
    crate::dom::events::set_composed(vm, e);
    crate::dom::events::dispatch(vm, w, e)?;
    crate::dom::events::fire_event(vm, w, "change", true, false)?;
    Ok(())
}

/// Delivers the browser's answer to request `id` (or, with id 0, an event
/// the browser started).
pub fn deliver_browser_reply(vm: &mut Vm, id: u64, reply: BrowserReply) {
    if let BrowserReply::DropFiles(el, files) = reply {
        if !files.is_empty()
            && let Err(t) = choose_files(vm, el, files)
        {
            let _ = crate::dom::events::report_exception(vm, t);
        }
        return;
    }
    if id == 0 {
        let r = match reply {
            BrowserReply::Fullscreen(false) => crate::view::call_hook(vm, "fullscreenExited", &[]),
            BrowserReply::PointerLock(false) => {
                crate::view::call_hook(vm, "pointerLockExited", &[])
            }
            BrowserReply::CaptureEnded(source) => {
                crate::webrtc::capture_ended(vm, source);
                Ok(None)
            }
            BrowserReply::DevicesChanged => {
                crate::webrtc::devices_changed(vm);
                Ok(None)
            }
            BrowserReply::MediaSessionAction(a) => {
                crate::mediasession::action(vm, a);
                Ok(None)
            }
            BrowserReply::Gamepads(pads) => {
                crate::gamepad::deliver(vm, &pads);
                Ok(None)
            }
            BrowserReply::Geolocation(p) => {
                crate::geolocation::deliver(vm, &p);
                Ok(None)
            }
            BrowserReply::PictureInPicture(e) => {
                crate::pip::deliver(vm, e);
                Ok(None)
            }
            BrowserReply::Speech(e) => {
                crate::speech::deliver(vm, &e);
                Ok(None)
            }
            BrowserReply::Idle { id, state } => {
                crate::desktop::deliver(vm, id, state);
                Ok(None)
            }
            _ => Ok(None),
        };
        if let Err(t) = r {
            let _ = crate::dom::events::report_exception(vm, t);
        }
        return;
    }
    let fullscreen = PENDING_FULLSCREEN.with(|p| {
        let mut p = p.borrow_mut();
        let i = p.iter().position(|&i| i == id);
        i.map(|i| p.remove(i)).is_some()
    });
    let file_input = PENDING_FILES.with(|p| {
        let mut p = p.borrow_mut();
        let i = p.iter().position(|&(i, _)| i == id)?;
        Some(p.remove(i).1)
    });
    if let Some(el) = file_input {
        let files = match reply {
            BrowserReply::Files(f) => f,
            _ => Vec::new(),
        };
        if let Err(t) = choose_files(vm, el, files) {
            let _ = crate::dom::events::report_exception(vm, t);
        }
        return;
    }
    let cb = {
        let env = env(vm);
        let mut st = env.state.borrow_mut();
        let i = st.net_callbacks.iter().position(|(i, _)| *i == id);
        i.map(|i| st.net_callbacks.remove(i).1)
    };
    let Some(cb) = cb else {
        // Fullscreen granted to a window that is gone: leave it.
        if fullscreen && matches!(reply, BrowserReply::Fullscreen(true)) {
            notify_browser(vm, BrowserRequest::Fullscreen { enter: false });
        }
        return;
    };
    let arg = match reply {
        BrowserReply::Permission(s) => Value::str(&s),
        BrowserReply::Fullscreen(b) | BrowserReply::Shared(b) | BrowserReply::PointerLock(b) => {
            Value::Bool(b)
        }
        BrowserReply::KeyboardLayout(keys) if !keys.is_empty() => {
            let entries = keys
                .into_iter()
                .take(MAX_LAYOUT_KEYS)
                .map(|(code, key)| {
                    let pair = vm.new_array(vec![Value::str(&code), Value::str(&key)]);
                    Value::Object(pair)
                })
                .collect();
            Value::Object(vm.new_array(entries))
        }
        BrowserReply::KeyboardLayout(_) => Value::Null,
        BrowserReply::EyeDropper(c) => c.map_or(Value::Null, |c| Value::str(&c)),
        BrowserReply::PictureInPicture(crate::pip::PipEvent::Opened(w, h)) => {
            let size = [w, h].map(|v| Value::Number(f64::from(v)));
            Value::Object(vm.new_array(size.to_vec()))
        }
        BrowserReply::PictureInPicture(_) => Value::Null,
        BrowserReply::Battery(b) => {
            let time = |t: Option<u32>| Value::Number(t.map_or(-1.0, f64::from));
            Value::Object(vm.new_array(vec![
                Value::Bool(b.charging),
                time(b.charging_time),
                time(b.discharging_time),
                Value::Number(f64::from(b.level_percent.min(100)) / 100.0),
            ]))
        }
        BrowserReply::Media(r) => Value::str(
            &match r {
                Ok(tracks) => serde_json::json!({ "tracks": tracks }),
                Err(e) => serde_json::json!({ "error": e }),
            }
            .to_string(),
        ),
        BrowserReply::Devices(list) => {
            Value::str(&serde_json::to_string(&list).unwrap_or_else(|_| "[]".into()))
        }
        BrowserReply::Entries(r) => Value::str(
            &match r {
                Ok(list) => serde_json::json!({ "entries": list }),
                Err((name, message)) => serde_json::json!({ "error": [name, message] }),
            }
            .to_string(),
        ),
        BrowserReply::WebAuthn(r) => Value::str(&match r {
            Ok(json) => json,
            Err((name, message)) => serde_json::json!({ "error": [name, message] }).to_string(),
        }),
        BrowserReply::Files(_)
        | BrowserReply::Done
        | BrowserReply::DropFiles(..)
        | BrowserReply::CaptureEnded(_)
        | BrowserReply::DevicesChanged
        | BrowserReply::MediaSessionAction(_)
        | BrowserReply::Gamepads(_)
        | BrowserReply::Speech(_)
        | BrowserReply::Idle { .. }
        | BrowserReply::Geolocation(_) => Value::Undefined,
    };
    if let Err(t) = vm.call(&cb, Value::Undefined, &[arg]) {
        let _ = crate::dom::events::report_exception(vm, t);
    }
}

/// `N.pickFiles(input)`: `showPicker()` / `click()` of a file input.
fn n_pick_files(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let Some(el) = node_arg(vm, &c.arg(0)) else {
        return Ok(Value::Bool(false));
    };
    Ok(Value::Bool(show_file_picker(vm, el)))
}

/// `N.filesVersion(input)`: changes whenever the selected files do (`-1`:
/// not a file input).
fn n_files_version(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let Some(el) = node_arg(vm, &c.arg(0)).filter(|&el| is_file_input(vm, el)) else {
        return Ok(Value::Number(-1.0));
    };
    let v = env(vm)
        .dom
        .borrow()
        .control_state(el)
        .map_or(0, |s| s.files_version);
    Ok(Value::Number((v % (1 << 52)) as f64))
}

/// `N.files(input)`: the selected files as `[name, type, lastModified,
/// relativePath, ArrayBuffer]` arrays.
fn n_files(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let Some(el) = node_arg(vm, &c.arg(0)).filter(|&el| is_file_input(vm, el)) else {
        return Ok(Value::Null);
    };
    let files: Vec<SelectedFile> =
        rustomium_forms::value::files(&env(vm).dom.borrow(), el).to_vec();
    let mut out = Vec::with_capacity(files.len());
    for f in files {
        let buf = crate::workers::clone::new_array_buffer(vm, f.data.to_vec());
        let item = vm.new_array(vec![
            Value::str(&f.name),
            Value::str(&f.mime),
            Value::Number(f.last_modified_ms as f64),
            Value::str(&f.relative_path),
            buf,
        ]);
        out.push(Value::Object(item));
    }
    Ok(Value::Object(vm.new_array(out)))
}

/// `N.setFiles(input, list)`: the `files` setter (a `FileList`; `list` is
/// `[name, type, lastModified, relativePath, ArrayBuffer]` arrays).
fn n_set_files(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let Some(el) = node_arg(vm, &c.arg(0)).filter(|&el| is_file_input(vm, el)) else {
        return Ok(Value::Undefined);
    };
    let Value::Object(list) = c.arg(1) else {
        return Ok(Value::Undefined);
    };
    let this = Value::Object(list);
    let len = vm.get(
        list,
        &oxide_js::vm::PropertyKey::from_static("length"),
        &this,
    )?;
    let len = vm.to_number(&len)?;
    let len = if len.is_finite() { len as u32 } else { 0 };
    let mut files = Vec::new();
    for i in 0..len.min(MAX_CHOSEN_FILES as u32) {
        let Value::Object(item) = vm.get(list, &oxide_js::vm::PropertyKey::from(i), &this)? else {
            continue;
        };
        let iv = Value::Object(item);
        let field = |vm: &mut Vm, k: u32| vm.get(item, &oxide_js::vm::PropertyKey::from(k), &iv);
        let name = field(vm, 0)?;
        let mime = field(vm, 1)?;
        let modified = field(vm, 2)?;
        let rel = field(vm, 3)?;
        let data = field(vm, 4)?;
        let bytes = match data {
            Value::Object(o) => match &vm.obj_for_kind(o).kind {
                oxide_js::vm::object::ObjectKind::ArrayBuffer(b) => {
                    b.bytes.get().map(<[u8]>::to_vec).unwrap_or_default()
                }
                _ => Vec::new(),
            },
            _ => Vec::new(),
        };
        let modified = vm.to_number(&modified)?;
        files.push(SelectedFile {
            name: vm.to_string(&name)?.to_rust_string(),
            mime: vm.to_string(&mime)?.to_rust_string(),
            last_modified_ms: if modified.is_finite() {
                modified as i64
            } else {
                0
            },
            relative_path: vm.to_string(&rel)?.to_rust_string(),
            data: Arc::from(bytes),
        });
    }
    crate::dom::node::with_dom_mut(vm, |d| rustomium_forms::value::set_files(d, el, files));
    Ok(Value::Undefined)
}

/// `N.permission(name)`: the state of permission `name` for the running
/// script's document. Documents in cross-origin frames get `denied`.
pub(crate) fn n_permission(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let name = vm.to_string(&c.arg(0))?.to_rust_string();
    let (origin, top) = origins(vm);
    // A feature the document's permissions policy disables is "denied"
    // whatever the store says (e.g. `<iframe allow="camera 'none'">`).
    // <https://w3c.github.io/permissions/#dfn-permission-state>
    if matches!(name.as_str(), "camera" | "microphone") && !current_policy_allows(vm, &name) {
        return Ok(Value::str(PermissionState::Denied.as_str()));
    }
    if name == "geolocation" {
        return Ok(Value::str(crate::geolocation::state(vm).as_str()));
    }
    if name == "storage-access" {
        let state = match storage_party(vm) {
            "third" | "opaque" => PermissionState::Denied,
            _ => PermissionState::Granted,
        };
        return Ok(Value::str(state.as_str()));
    }
    let state = match crate::view::host_of(vm) {
        Some(h) if origin == top => h.permission_state(&origin, &name),
        _ => PermissionState::Denied,
    };
    Ok(Value::str(state.as_str()))
}

/// Whether `<script type=speculationrules>` holds a JSON object.
/// <https://html.spec.whatwg.org/multipage/speculative-loading.html#parse-a-speculation-rule-set-string>
pub fn check_speculation_rules(text: &str) -> Result<(), String> {
    serde_json::from_str::<serde_json::Map<String, serde_json::Value>>(text)
        .map(drop)
        .map_err(|e| e.to_string())
}

/// Whose cookies the running script's document has: those of the page the
/// user visits (`top`, or `same`: a frame of its site), or, in a frame of
/// another site (`third`), only the partitioned ones; `opaque`: none.
fn storage_party(vm: &Vm) -> &'static str {
    let (own, top) = origins(vm);
    let site = crate::workers::remote::site_of;
    let framed = crate::oopif::context(&env(vm)).is_some()
        || crate::frames::current_window(vm).is_some_and(|w| w.parent.is_some());
    match site(&own) {
        None if own.is_empty() || own == "null" => "opaque",
        _ if !framed => "top",
        s if own == top || (s.is_some() && s == site(&top)) => "same",
        _ => "third",
    }
}

/// `N.storageParty()`: [`storage_party`].
fn n_storage_party(vm: &mut Vm, _c: &CallCtx<'_>) -> JsResult<Value> {
    Ok(Value::str(storage_party(vm)))
}

/// `N.activation(consume)`: whether the page has transient user
/// activation (consuming it when `consume`).
pub(crate) fn n_activation(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let Some(h) = crate::view::host_of(vm) else {
        return Ok(Value::Bool(false));
    };
    Ok(Value::Bool(if c.arg(0).to_boolean() {
        h.consume_user_activation()
    } else {
        h.has_user_activation()
    }))
}

/// `N.activations()`: how many activation-triggering input events the
/// page has had.
pub(crate) fn n_activations(vm: &mut Vm, _c: &CallCtx<'_>) -> JsResult<Value> {
    let n = crate::view::host_of(vm).map_or(0, |h| h.user_activations());
    Ok(Value::Number(n as f64))
}

/// `N.request(kind, arg, callback)`: a request answered through
/// `callback(value)`: `permission` (arg: the name), `fullscreen` (arg:
/// enter), `print`. Returns whether it went to the browser.
pub(crate) fn n_request(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let kind = vm.to_string(&c.arg(0))?.to_rust_string();
    let cb = c.arg(2);
    let Some(host) = crate::view::host_of(vm) else {
        return Ok(Value::Bool(false));
    };
    let request = match kind.as_str() {
        "permission" => {
            let (origin, top) = origins(vm);
            if origin != top {
                return Ok(Value::Bool(false));
            }
            BrowserRequest::Permission {
                name: vm.to_string(&c.arg(1))?.to_rust_string(),
                origin,
            }
        }
        "fullscreen" => {
            // Only the top-level document's elements go fullscreen.
            let (origin, top) = origins(vm);
            let enter = c.arg(1).to_boolean();
            if enter && origin != top {
                return Ok(Value::Bool(false));
            }
            BrowserRequest::Fullscreen { enter }
        }
        // arg: 0 unlock, 1 lock, 2 lock with `unadjustedMovement`.
        "pointerLock" => {
            let n = vm.to_number(&c.arg(1))?;
            BrowserRequest::PointerLock {
                lock: n >= 1.0,
                unadjusted: n >= 2.0,
            }
        }
        "print" => BrowserRequest::Print,
        // The caller checked the `keyboard-map` policy.
        "keyboardLayout" => BrowserRequest::KeyboardLayout,
        "battery" => BrowserRequest::Battery,
        _ => return Ok(Value::Bool(false)),
    };
    let id = next_id(vm);
    let env = env(vm);
    if matches!(request, BrowserRequest::Fullscreen { enter: true }) {
        PENDING_FULLSCREEN.with(|p| p.borrow_mut().push(id));
    }
    env.state.borrow_mut().net_callbacks.push((id, cb));
    if !host.browser_request(id, request) {
        PENDING_FULLSCREEN.with(|p| p.borrow_mut().retain(|i| *i != id));
        env.state
            .borrow_mut()
            .net_callbacks
            .retain(|(i, _)| *i != id);
        return Ok(Value::Bool(false));
    }
    Ok(Value::Bool(true))
}

/// Sends `request` to the browser with `cb` called with the answer;
/// returns whether it went (WebRTC v3's capture requests).
pub(crate) fn request_with_callback(vm: &mut Vm, request: BrowserRequest, cb: Value) -> bool {
    let Some(host) = crate::view::host_of(vm) else {
        return false;
    };
    let id = next_id(vm);
    let env = env(vm);
    env.state.borrow_mut().net_callbacks.push((id, cb));
    if !host.browser_request(id, request) {
        env.state
            .borrow_mut()
            .net_callbacks
            .retain(|(i, _)| *i != id);
        return false;
    }
    true
}

/// Sends a request that is not answered.
pub(crate) fn notify_browser(vm: &Vm, request: BrowserRequest) -> bool {
    crate::view::host_of(vm).is_some_and(|h| h.browser_request(0, request))
}

/// The running script's document origin and the top-level one.
pub(crate) fn document_origins(vm: &Vm) -> (String, String) {
    origins(vm)
}

/// Whether permissions policy `feature` allows the running script's
/// document.
pub(crate) fn current_policy_allows(vm: &Vm, feature: &str) -> bool {
    let env = env(vm);
    let Some(doc) = crate::frames::current_window(vm).and_then(|w| w.document.get()) else {
        return false;
    };
    policy_allows(&env, doc, feature)
}

/// `N.notify(title, body)`: shows a notification (the permission was
/// checked by the caller; the browser checks it again).
fn n_notify(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let title = vm.to_string(&c.arg(0))?.to_rust_string();
    let body = vm.to_string(&c.arg(1))?.to_rust_string();
    let (origin, top) = origins(vm);
    if origin != top {
        return Ok(Value::Bool(false));
    }
    let Some(host) = crate::view::host_of(vm) else {
        return Ok(Value::Bool(false));
    };
    let title: String = title.chars().take(256).collect();
    let body: String = body.chars().take(1024).collect();
    Ok(Value::Bool(host.browser_request(
        0,
        BrowserRequest::Notification {
            origin,
            title,
            body,
        },
    )))
}

/// `N.setFullscreen(element | null)`: the fullscreen element of the main
/// document (`:fullscreen`, the top layer).
fn n_set_fullscreen(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let el = node_arg(vm, &c.arg(0));
    crate::dom::node::with_dom_mut(vm, |d| {
        let old = d.fullscreen_element();
        if old == el {
            return;
        }
        if let Some(o) = old {
            d.top_layer_remove(o);
        }
        d.set_fullscreen_element(el.filter(|&e| d.contains(e)));
        if let Some(e) = el.filter(|&e| d.contains(e)) {
            d.top_layer_add(e);
        }
    });
    Ok(Value::Undefined)
}

/// `N.setPointerLock(element | null)`: the pointer lock target (mouse
/// events go to it while the pointer is locked).
fn n_set_pointer_lock(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let el = node_arg(vm, &c.arg(0));
    crate::dom::node::with_dom_mut(vm, |d| {
        d.set_pointer_lock_element(el.filter(|&e| d.contains(e)));
    });
    Ok(Value::Undefined)
}

/// `N.pointerLockElement(any)`: the pointer lock target (connected), or
/// with `any` the target as set (`null` if none).
fn n_pointer_lock_element(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let el = {
        let env = env(vm);
        let d = env.dom.borrow();
        if c.arg(0).to_boolean() {
            d.pointer_lock_target().filter(|&e| d.contains(e))
        } else {
            d.pointer_lock_element()
        }
    };
    Ok(match el {
        Some(e) => crate::wrap(vm, e),
        None => Value::Null,
    })
}

/// `N.fullscreenElement()`.
fn n_fullscreen_element(vm: &mut Vm, _c: &CallCtx<'_>) -> JsResult<Value> {
    let el = env(vm).dom.borrow().fullscreen_element();
    Ok(match el {
        Some(e) => crate::wrap(vm, e),
        None => Value::Null,
    })
}

/// `N.fullscreenAllowed(document)`: whether the `fullscreen` permissions
/// policy allows `document`: the top-level document, or a frame document
/// whose frame allows it (`allowfullscreen`, or `allow="fullscreen ..."`
/// listing the document's origin; by default (`'self'`) only a document
/// same-origin with its parent whose frame's `src` is same-origin too),
/// all the way up.
///
/// <https://fullscreen.spec.whatwg.org/#permissions-policy-integration>
fn n_fullscreen_allowed(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let Some(doc) = node_arg(vm, &c.arg(0)) else {
        return Ok(Value::Bool(false));
    };
    Ok(Value::Bool(policy_allows(&env(vm), doc, "fullscreen")))
}

/// `N.policyAllowed(document, feature)`: whether permissions policy
/// `feature` (with the default allowlist `'self'`, like `keyboard-map`)
/// allows `document` (see [`policy_allows`]).
///
/// <https://w3c.github.io/webappsec-permissions-policy/#algo-is-feature-enabled>
pub(crate) fn n_policy_allowed(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let Some(doc) = node_arg(vm, &c.arg(0)) else {
        return Ok(Value::Bool(false));
    };
    let feature = vm.to_string(&c.arg(1))?.to_rust_string();
    Ok(Value::Bool(policy_allows(&env(vm), doc, &feature)))
}

/// `N.isTopLevel()`: whether the running script's window is a top-level
/// one (not in a frame, in this renderer or another).
pub(crate) fn n_is_top_level(vm: &mut Vm, _c: &CallCtx<'_>) -> JsResult<Value> {
    let env = env(vm);
    if crate::oopif::context(&env).is_some() {
        return Ok(Value::Bool(false));
    }
    let top = crate::frames::current_window(vm).is_some_and(|w| w.parent.is_none());
    Ok(Value::Bool(top))
}

/// Whether an `<iframe allow>` value delegates `feature` to a frame whose
/// document has origin `own` (and whose `src` is its own origin, as for
/// a cross-site frame): `feature` alone (`'src'`), `*`, or the origin.
pub fn allow_delegates(allow: Option<&str>, feature: &str, own: &str) -> bool {
    let Some(allow) = allow else { return false };
    allow.split(';').any(|d| {
        let mut it = d.split_ascii_whitespace();
        if it.next() != Some(feature) {
            return false;
        }
        let list: Vec<&str> = it.collect();
        list.is_empty()
            || list.iter().any(|t| match *t {
                "*" | "'src'" => true,
                "'none'" | "'self'" => false,
                o => rustomium_url::Url::parse(o)
                    .is_ok_and(|u| u.origin().ascii_serialization() == own),
            })
    })
}

/// Permissions policy features whose default allowlist is `*` (the
/// others handled here default to `'self'`).
const DEFAULT_ALL: &[&str] = &["gamepad", "picture-in-picture"];

/// Whether permissions policy `feature` allows `doc`: the top-level
/// document, or a frame document whose frame allows it (`allow="feature
/// ..."` listing the document's origin; for `fullscreen` also
/// `allowfullscreen`; by default (`'self'`) only a document same-origin
/// with its parent whose frame's `src` is same-origin too), all the way up.
///
/// A document in an out-of-process frame is denied (its frame's `allow`
/// attribute is in another renderer), except for `fullscreen`, whose
/// requests the browser denies for such frames itself.
fn policy_allows(env: &crate::Env, doc: NodeId, feature: &str) -> bool {
    if feature != "fullscreen"
        && let Some(c) = crate::oopif::context(env)
    {
        // An out-of-process frame: its iframe's `allow` attribute (from
        // the browser) for the frame's own origin; only for the capture
        // features (WebRTC v3), the browser checks it again.
        let own = crate::frames::window_for_document(env, doc)
            .map(|w| w.origin.borrow().clone())
            .unwrap_or_default();
        // Features allowed everywhere by default: unless `allow` names
        // them for other origins.
        if DEFAULT_ALL.contains(&feature) {
            let named = c.allow.as_deref().is_some_and(|a| {
                a.split(';')
                    .any(|d| d.split_ascii_whitespace().next() == Some(feature))
            });
            return !named || allow_delegates(c.allow.as_deref(), feature, &own);
        }
        if !matches!(
            feature,
            "camera" | "microphone" | "display-capture" | "geolocation"
        ) {
            return false;
        }
        return allow_delegates(c.allow.as_deref(), feature, &own);
    }
    let Some(mut w) = crate::frames::window_for_document(env, doc) else {
        return false;
    };
    for _ in 0..=crate::frames::MAX_FRAME_DEPTH {
        let (Some(frame), Some(parent)) = (w.frame, w.parent) else {
            return true;
        };
        let Some(pw) = crate::frames::window_for_global(env, parent) else {
            return false;
        };
        let own = w.origin.borrow().clone();
        let parent_origin = pw.origin.borrow().clone();
        let (src, allow, allowfullscreen, base) = {
            let dom = env.dom.borrow();
            if !dom.contains(frame) {
                return false;
            }
            let base = pw
                .document
                .get()
                .and_then(|d| dom.document_data(d)?.url.as_deref().map(str::to_owned))
                .unwrap_or_default();
            (
                dom.get_attribute(frame, "src")
                    .filter(|_| dom.get_attribute(frame, "srcdoc").is_none())
                    .map(str::to_owned),
                dom.get_attribute(frame, "allow").map(str::to_owned),
                dom.get_attribute(frame, "allowfullscreen").is_some(),
                base,
            )
        };
        // The frame's declared origin: that of its `src` (the parent's
        // for `srcdoc` and `about:blank`).
        let declared = src
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .and_then(|s| rustomium_url::Url::parse(&base).ok()?.join(s).ok())
            .map_or_else(
                || parent_origin.clone(),
                |u| crate::frames::origin_of_url(&u.href(), Some(&parent_origin)),
            );
        let directive = allow.as_deref().and_then(|a| {
            a.split(';').find_map(|d| {
                let mut it = d.split_ascii_whitespace();
                (it.next() == Some(feature)).then(|| it.map(str::to_owned).collect::<Vec<_>>())
            })
        });
        let ok = match directive {
            Some(list) => {
                let list = if list.is_empty() {
                    vec!["'src'".to_owned()]
                } else {
                    list
                };
                list.iter().any(|t| match t.as_str() {
                    "*" => true,
                    "'self'" => own == parent_origin,
                    "'src'" => own == declared,
                    "'none'" => false,
                    o => rustomium_url::Url::parse(o)
                        .is_ok_and(|u| u.origin().ascii_serialization() == own),
                })
            }
            None if allowfullscreen && feature == "fullscreen" => true,
            None if DEFAULT_ALL.contains(&feature) => true,
            None => own == parent_origin && declared == own,
        };
        if !ok {
            return false;
        }
        w = pw;
    }
    false
}

/// Whether the `document-domain` permissions policy (default allowlist
/// `*`) allows `doc`: no frame up the chain has an `allow` directive for
/// it that excludes the framed document's origin.
///
/// <https://html.spec.whatwg.org/multipage/infrastructure.html#document-domain-feature>
pub(crate) fn document_domain_allowed(env: &crate::Env, doc: NodeId) -> bool {
    let Some(mut w) = crate::frames::window_for_document(env, doc) else {
        return false;
    };
    for _ in 0..=crate::frames::MAX_FRAME_DEPTH {
        let (Some(frame), Some(parent)) = (w.frame, w.parent) else {
            // The top window of an out-of-process frame: its iframe's
            // `allow` attribute (from the browser).
            return crate::oopif::context(env).is_none_or(|c| {
                let own = w.origin.borrow().clone();
                !c.allow.as_deref().is_some_and(|a| {
                    a.split(';')
                        .any(|d| d.split_ascii_whitespace().next() == Some("document-domain"))
                }) || allow_delegates(c.allow.as_deref(), "document-domain", &own)
            });
        };
        let Some(pw) = crate::frames::window_for_global(env, parent) else {
            return true;
        };
        let allow = {
            let dom = env.dom.borrow();
            dom.get_attribute(frame, "allow").map(str::to_owned)
        };
        let own = w.origin.borrow().clone();
        let parent_origin = pw.origin.borrow().clone();
        let directive = allow.as_deref().and_then(|a| {
            a.split(';').find_map(|d| {
                let mut it = d.split_ascii_whitespace();
                (it.next() == Some("document-domain"))
                    .then(|| it.map(str::to_owned).collect::<Vec<_>>())
            })
        });
        if let Some(list) = directive {
            let ok = list.is_empty()
                || list.iter().any(|t| match t.as_str() {
                    "*" | "'src'" => true,
                    "'self'" => own == parent_origin,
                    "'none'" => false,
                    o => rustomium_url::Url::parse(o)
                        .is_ok_and(|u| u.origin().ascii_serialization() == own),
                });
            if !ok {
                return false;
            }
        }
        w = pw;
    }
    true
}

const NATIVES: &[(&str, u32, oxide_js::vm::NativeFn)] = &[
    ("trustedString", 3, crate::trusted_types::n_trusted_string),
    ("fullscreenAllowed", 1, n_fullscreen_allowed),
    ("policyAllowed", 2, n_policy_allowed),
    ("isTopLevel", 0, n_is_top_level),
    ("pickFiles", 1, n_pick_files),
    ("files", 1, n_files),
    ("filesVersion", 1, n_files_version),
    ("setFiles", 2, n_set_files),
    ("permission", 1, n_permission),
    ("storageParty", 0, n_storage_party),
    ("fullyActive", 0, crate::locks::n_fully_active),
    ("activation", 1, n_activation),
    ("activations", 0, n_activations),
    ("request", 3, n_request),
    ("notify", 2, n_notify),
    ("setFullscreen", 1, n_set_fullscreen),
    ("pipSupported", 0, crate::pip::n_supported),
    ("pipOpen", 2, crate::pip::n_open),
    ("pipShown", 1, crate::pip::n_shown),
    ("registerHook", 2, crate::frames::n_register_realm_hook),
    ("fullscreenElement", 0, n_fullscreen_element),
    ("setPointerLock", 1, n_set_pointer_lock),
    ("pointerLockElement", 1, n_pointer_lock_element),
    ("setHook", 2, crate::view::n_set_hook),
];

/// Runs [`BROWSER_PRELUDE`] in the current realm.
pub(crate) fn install_browser_prelude(vm: &mut Vm) {
    crate::view::run_prelude_module(vm, "rustomium:browser", BROWSER_PRELUDE, NATIVES);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn permission_keywords() {
        for s in [
            PermissionState::Granted,
            PermissionState::Denied,
            PermissionState::Prompt,
        ] {
            assert_eq!(PermissionState::parse(s.as_str()), s);
        }
        assert_eq!(PermissionState::parse("default"), PermissionState::Prompt);
        assert_eq!(PermissionState::parse("bogus"), PermissionState::Denied);
    }
}
