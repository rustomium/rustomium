//! Media Session (`navigator.mediaSession`): the native half. The API is
//! written in JavaScript ([`MEDIASESSION_PRELUDE`]); the top-level
//! document's session state goes to the browser
//! ([`crate::browser::BrowserRequest::MediaSession`]), which shows it in the
//! OS media overlay (SMTC on Windows, MPRIS on Linux) and sends the OS media
//! keys and overlay buttons back (`action`).

use oxide_js::vm::{CallCtx, JsResult, Value, Vm};

use crate::state::env;

/// The script-facing implementation, in JavaScript.
pub const MEDIASESSION_PRELUDE: &str = include_str!("mediasession.js");

/// One artwork image (`MediaImage`, its URL parsed).
#[derive(Debug, Clone, PartialEq, Default)]
pub struct MediaArtwork {
    /// The image URL.
    pub src: String,
    /// `sizes`.
    pub sizes: String,
    /// `type`.
    pub mime: String,
}

/// The position state (`setPositionState()`), at the time it was sent.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct MediaPosition {
    /// Seconds (may be infinite: a live stream).
    pub duration: f64,
    /// The playback rate (negative: backwards).
    pub playback_rate: f64,
    /// Seconds.
    pub position: f64,
}

/// What the browser shows for a document's media session.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct MediaSessionState {
    /// The metadata (`None`: none set).
    pub title: Option<String>,
    /// `artist`.
    pub artist: String,
    /// `album`.
    pub album: String,
    /// `artwork`.
    pub artwork: Vec<MediaArtwork>,
    /// The actual playback state: the page's `playbackState`, or when it is
    /// `none`, the guessed one (`playing` while a media element plays,
    /// `paused` if one is paused after playing, else `none`).
    pub playback: String,
    /// The position state.
    pub position: Option<MediaPosition>,
    /// The actions the page handles (`play`, `nexttrack`, ...).
    pub actions: Vec<String>,
}

/// An action from the OS (media key, overlay button).
#[derive(Debug, Clone, PartialEq, Default)]
pub struct MediaSessionAction {
    /// The action (`play`, `pause`, `stop`, `nexttrack`, `previoustrack`,
    /// `seekbackward`, `seekforward`, `seekto`).
    pub action: String,
    /// `seekOffset` (seconds) for `seekbackward` / `seekforward`.
    pub seek_offset: Option<f64>,
    /// `seekTime` (seconds) for `seekto`.
    pub seek_time: Option<f64>,
}

fn parse_state(json: &str) -> Option<MediaSessionState> {
    let v: serde_json::Value = serde_json::from_str(json).ok()?;
    let s = |k: &str| v.get(k).and_then(|x| x.as_str()).unwrap_or("").to_owned();
    let cap = |t: String, n: usize| t.chars().take(n).collect::<String>();
    let artwork = v
        .get("artwork")
        .and_then(|a| a.as_array())
        .map(|a| {
            a.iter()
                .take(16)
                .filter_map(|i| {
                    let i = i.as_array()?;
                    let f = |k: usize| i.get(k).and_then(|x| x.as_str()).unwrap_or("").to_owned();
                    Some(MediaArtwork {
                        src: cap(f(0), 4096),
                        sizes: cap(f(1), 256),
                        mime: cap(f(2), 256),
                    })
                })
                .collect()
        })
        .unwrap_or_default();
    let position = v.get("position").and_then(|p| p.as_array()).and_then(|p| {
        let f = |k: usize| p.get(k).and_then(serde_json::Value::as_f64);
        Some(MediaPosition {
            // JSON has no Infinity: `null` duration is an infinite one.
            duration: f(0).unwrap_or(f64::INFINITY),
            playback_rate: f(1)?,
            position: f(2)?,
        })
    });
    Some(MediaSessionState {
        title: v
            .get("title")
            .and_then(|t| t.as_str())
            .map(|t| cap(t.to_owned(), 1024)),
        artist: cap(s("artist"), 1024),
        album: cap(s("album"), 1024),
        artwork,
        playback: s("playbackState"),
        position,
        actions: v
            .get("actions")
            .and_then(|a| a.as_array())
            .map(|a| {
                a.iter()
                    .filter_map(|x| x.as_str().map(str::to_owned))
                    .take(32)
                    .collect()
            })
            .unwrap_or_default(),
    })
}

/// `N.update(json)`: the session state changed. Only the top-level
/// document's session reaches the browser.
fn n_update(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let json = vm.to_string(&c.arg(0))?.to_rust_string();
    let env = env(vm);
    let top = crate::frames::window_for_realm(&env, vm.realm).is_some_and(|w| w.frame.is_none());
    if !top {
        return Ok(Value::Undefined);
    }
    let Some(state) = parse_state(&json) else {
        return Ok(Value::Undefined);
    };
    {
        let mut st = env.state.borrow_mut();
        if st.media_session.as_ref() == Some(&state) {
            return Ok(Value::Undefined);
        }
        st.media_session = Some(state.clone());
    }
    drop(env);
    crate::browser::notify_browser(vm, crate::browser::BrowserRequest::MediaSession(state));
    Ok(Value::Undefined)
}

/// `N.baseUrl()`: the base URL of the entry settings object (the calling
/// realm's document).
pub(crate) fn n_base_url(vm: &mut Vm, _c: &CallCtx<'_>) -> JsResult<Value> {
    let doc = crate::frames::current_window(vm).and_then(|w| w.document.get());
    let url = match doc {
        Some(d) => crate::dom::document::document_base_url(vm, d),
        None => env(vm).url.borrow().clone(),
    };
    Ok(Value::str(&url))
}

/// `N.now()`: the current high-resolution time (ms).
fn n_now(vm: &mut Vm, _c: &CallCtx<'_>) -> JsResult<Value> {
    Ok(Value::Number(crate::dom::events::now(vm)))
}

/// `N.report(error)`: reports an exception of an action handler.
pub(crate) fn n_report(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    crate::dom::events::report_exception(vm, oxide_js::vm::Throw::Value(c.arg(0)))?;
    Ok(Value::Undefined)
}

/// `N.registerHook(fn)`: the realm's handler of OS actions.
fn n_register_hook(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let realm = vm.realm;
    let env = env(vm);
    let mut st = env.state.borrow_mut();
    st.realm_hooks
        .retain(|(r, n, _)| !(*r == realm && n == "mediaSessionAction"));
    st.realm_hooks
        .push((realm, "mediaSessionAction".into(), c.arg(0)));
    Ok(Value::Undefined)
}

/// Runs an action from the OS in the top-level document (its handler, or
/// the default play/pause behaviour).
pub(crate) fn action(vm: &mut Vm, a: MediaSessionAction) {
    let env = env(vm);
    let Some(top) = env
        .windows
        .borrow()
        .iter()
        .find(|w| w.frame.is_none())
        .map(|w| w.realm)
    else {
        return;
    };
    drop(env);
    let Some(hook) = crate::frames::realm_hook(vm, top, "mediaSessionAction") else {
        return;
    };
    let opt = |x: Option<f64>| x.map_or(Value::Null, Value::Number);
    let saved = vm.realm;
    vm.realm = top;
    // The OS action is a user activation for the page's handler (as for
    // a key press): it may start playback.
    if let Err(t) = vm.call(
        &hook,
        Value::Undefined,
        &[
            Value::str(&a.action),
            opt(a.seek_offset),
            opt(a.seek_time),
            Value::Null,
        ],
    ) {
        let _ = crate::dom::events::report_exception(vm, t);
    }
    let _ = vm.run_jobs();
    vm.realm = saved;
}

const NATIVES: &[(&str, u32, oxide_js::vm::NativeFn)] = &[
    ("update", 1, n_update),
    ("baseUrl", 0, n_base_url),
    ("now", 0, n_now),
    ("report", 1, n_report),
    ("registerHook", 1, n_register_hook),
];

/// Runs [`MEDIASESSION_PRELUDE`] in the current (window) realm.
pub(crate) fn install_mediasession_prelude(vm: &mut Vm) {
    crate::view::run_prelude_module(vm, "rustomium:mediasession", MEDIASESSION_PRELUDE, NATIVES);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn state_json_is_parsed_and_capped() {
        let s = parse_state(
            r#"{"title":"T","artist":"A","album":"B","artwork":[["https://x/a.png","96x96","image/png"]],
                "playbackState":"playing","position":[null,1,3.5],"actions":["play","pause"]}"#,
        )
        .expect("parses");
        assert_eq!(s.title.as_deref(), Some("T"));
        assert_eq!(s.artwork[0].sizes, "96x96");
        assert_eq!(s.playback, "playing");
        let p = s.position.expect("position");
        assert!(p.duration.is_infinite());
        assert_eq!(p.position, 3.5);
        assert_eq!(s.actions, vec!["play", "pause"]);
        let none =
            parse_state(r#"{"title":null,"playbackState":"none","position":null,"actions":[]}"#)
                .expect("parses");
        assert_eq!(none.title, None);
        assert!(none.position.is_none());
    }
}
