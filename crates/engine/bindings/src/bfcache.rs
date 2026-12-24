//! Keeping a page that is left, for Back and Forward: what a page may hold
//! that does not survive standing still.
//!
//! A kept page runs nothing: messages for it wait. So a page is not kept
//! while others wait for it (locks, database connections, channels, workers)
//! or something of it goes on outside the page (sockets, audio, capture).
//!
//! Its frames in other processes are asked there: the browser drops the page
//! if one of them cannot be kept.

use oxide_js::vm::{Value, Vm};

use crate::dom::events;
use crate::state::env;

/// Why the page cannot be kept, if it cannot.
pub fn blocker(vm: &mut Vm) -> Option<&'static str> {
    let env = env(vm);
    let mut windows = env.windows.borrow().clone();
    windows.retain(|w| w.remote.get() == 0);
    if windows
        .iter()
        .any(|w| events::window_listens(vm, w.global, &["unload"]))
    {
        return Some("an unload listener");
    }
    {
        let st = env.state.borrow();
        let held = [
            (!st.lock_requests.is_empty(), "a lock"),
            (!st.wake_locks.is_empty(), "a wake lock"),
            (!st.geolocation.is_empty(), "a geolocation request"),
            (st.speech.busy(), "speech"),
            (st.desktop.watching(), "an idle detector"),
            (st.pip.is_some(), "a video in Picture-in-Picture"),
            (!st.net_callbacks.is_empty(), "a request"),
            (!st.media_jobs.is_empty(), "a recording"),
            (st.pushed_sources > 0, "a capture"),
            (st.gamepads_watched, "gamepads"),
        ];
        if let Some((_, why)) = held.iter().find(|(held, _)| *held) {
            return Some(why);
        }
    }
    if env.dom.borrow().fullscreen_element().is_some() {
        return Some("fullscreen");
    }
    let held = [
        (!env.websockets.borrow().is_empty(), "a WebSocket"),
        (
            env.net_streams.borrow().has_event_source(),
            "an EventSource",
        ),
        (!env.webrtc.borrow().is_empty(), "a peer connection"),
        (!env.webaudio.borrow().is_empty(), "an AudioContext"),
        (crate::webgl::has_contexts(&env), "WebGL"),
    ];
    if let Some((_, why)) = held.iter().find(|(held, _)| *held) {
        return Some(why);
    }
    if let Some(agent) = crate::workers::agent(vm)
        && let Some(why) = agent.holds()
    {
        return Some(why);
    }
    for w in windows {
        let Some(hook) = crate::frames::realm_hook(vm, w.realm, "storageBusy") else {
            continue;
        };
        let saved = std::mem::replace(&mut vm.realm, w.realm);
        let busy = vm.call(&hook, Value::Undefined, &[]);
        vm.realm = saved;
        if !matches!(busy, Ok(Value::Bool(false))) {
            return Some("an IndexedDB connection");
        }
    }
    None
}
