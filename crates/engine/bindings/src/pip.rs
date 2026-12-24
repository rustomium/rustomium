//! Picture-in-Picture for videos (<https://w3c.github.io/picture-in-picture/>):
//! the native half (the API is in `browser.js`). The browser shows the
//! frames of the video's player in a small window of its own that stays on
//! top ([`BrowserRequest::PictureInPicture`]); the page tells it when the
//! player, its size or its state change, and gets its buttons
//! ([`PipEvent`]). One video per page at a time.

use oxide_js::vm::{CallCtx, JsResult, RealmId, Value, Vm};
use rustomium_dom::NodeId;
use serde::{Deserialize, Serialize};

use crate::browser::BrowserRequest;
use crate::state::env;

/// What the browser needs to know of a video in Picture-in-Picture.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct PipVideo {
    /// The key of its player (0: none now).
    pub player: u64,
    /// Its size in CSS pixels.
    pub width: u32,
    /// Its size in CSS pixels.
    pub height: u32,
    /// Whether it is paused.
    pub paused: bool,
}

/// What the browser says about its Picture-in-Picture window.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub enum PipEvent {
    /// (The answer.) It shows the video, in this size in CSS pixels.
    Opened(u32, u32),
    /// (The answer.) It does not.
    Refused,
    /// (Request id 0.) The user or another page closed it; `pause`: with
    /// its close button, which pauses the video too.
    Closed {
        /// Whether the video pauses.
        pause: bool,
    },
    /// (Request id 0.) It has this size now, in CSS pixels.
    Resized(u32, u32),
    /// (Request id 0.) Its play/pause button.
    Toggle,
}

/// The video in Picture-in-Picture.
#[derive(Debug, Clone, Copy)]
pub struct Pip {
    realm: RealmId,
    element: NodeId,
    sent: PipVideo,
}

fn video_of(vm: &Vm, el: NodeId) -> Option<PipVideo> {
    let (player, (width, height), paused) = crate::media::shown_video(&env(vm), el)?;
    Some(PipVideo {
        player,
        width,
        height,
        paused,
    })
}

/// `N.pipSupported()`: whether the embedder shows such windows.
pub(crate) fn n_supported(vm: &mut Vm, _c: &CallCtx<'_>) -> JsResult<Value> {
    Ok(Value::Bool(env(vm).state.borrow().video_windows))
}

/// `N.pipOpen(video, callback)`: asks the browser for the window;
/// `callback(size | null)`. Returns whether the request went.
pub(crate) fn n_open(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let el = crate::rt::wrap::node_of_value(vm, &c.arg(0));
    let Some(video) = el.and_then(|el| video_of(vm, el)).filter(|v| v.player != 0) else {
        return Ok(Value::Bool(false));
    };
    let request = BrowserRequest::PictureInPicture(video);
    Ok(Value::Bool(crate::browser::request_with_callback(
        vm,
        request,
        c.arg(1),
    )))
}

/// `N.pipShown(video | null)`: the video in Picture-in-Picture (`null`:
/// none any more, which closes the window).
pub(crate) fn n_shown(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let el = crate::rt::wrap::node_of_value(vm, &c.arg(0));
    let realm = vm.realm;
    let next = el.and_then(|element| {
        Some(Pip {
            realm,
            element,
            sent: video_of(vm, element)?,
        })
    });
    let old = env(vm).state.borrow().pip;
    match (old, next) {
        // Another document's video gives way.
        (Some(o), Some(_)) if o.realm != realm => call(vm, o.realm, &[Value::str("closed")]),
        (Some(o), None) if o.realm != realm => return Ok(Value::Undefined),
        _ => {}
    }
    show(vm, next);
    let state = next.map(|p| p.sent);
    if old.is_some() || state.is_some() {
        crate::browser::notify_browser(vm, BrowserRequest::PictureInPictureState(state));
    }
    Ok(Value::Undefined)
}

fn show(vm: &mut Vm, pip: Option<Pip>) {
    env(vm).state.borrow_mut().pip = pip;
    crate::dom::node::with_dom_mut(vm, |d| {
        d.set_picture_in_picture_element(pip.map(|p| p.element));
    });
}

/// The video in Picture-in-Picture.
pub(crate) fn element(vm: &Vm) -> Option<NodeId> {
    env(vm).state.borrow().pip.map(|p| p.element)
}

/// `el`'s player, size or state may have changed.
pub(crate) fn changed(vm: &mut Vm, el: NodeId) {
    let Some(pip) = env(vm).state.borrow().pip.filter(|p| p.element == el) else {
        return;
    };
    let Some(video) = video_of(vm, el).filter(|v| *v != pip.sent) else {
        return;
    };
    env(vm).state.borrow_mut().pip = Some(Pip { sent: video, ..pip });
    crate::browser::notify_browser(vm, BrowserRequest::PictureInPictureState(Some(video)));
}

/// A document went away with its video.
pub(crate) fn discard_realm(vm: &mut Vm, realm: RealmId) {
    if env(vm).state.borrow().pip.is_some_and(|p| p.realm == realm) {
        show(vm, None);
        crate::browser::notify_browser(vm, BrowserRequest::PictureInPictureState(None));
    }
}

/// The browser says something about the window.
pub(crate) fn deliver(vm: &mut Vm, event: PipEvent) {
    let Some(pip) = env(vm).state.borrow().pip else {
        return;
    };
    match event {
        PipEvent::Toggle => {
            crate::media::control(vm, pip.element, crate::media::MediaControl::Toggle);
        }
        PipEvent::Closed { pause } => {
            if pause && video_of(vm, pip.element).is_some_and(|v| !v.paused) {
                crate::media::control(vm, pip.element, crate::media::MediaControl::Toggle);
            }
            show(vm, None);
            call(vm, pip.realm, &[Value::str("closed")]);
        }
        PipEvent::Resized(w, h) => {
            let size = [f64::from(w), f64::from(h)].map(Value::Number);
            let [w, h] = size;
            call(vm, pip.realm, &[Value::str("resized"), w, h]);
        }
        PipEvent::Opened(..) | PipEvent::Refused => {}
    }
}

fn call(vm: &mut Vm, realm: RealmId, args: &[Value]) {
    let Some(f) = crate::frames::realm_hook(vm, realm, "pip") else {
        return;
    };
    let saved = std::mem::replace(&mut vm.realm, realm);
    if let Err(t) = vm.call(&f, Value::Undefined, args) {
        let _ = crate::dom::events::report_exception(vm, t);
    }
    vm.realm = saved;
}
