//! Media Session in the OS (<https://w3c.github.io/mediasession/>): the
//! media session of one tab is shown in the OS media overlay (Windows: the
//! System Media Transport Controls; Linux: an MPRIS player on the session
//! bus), whose buttons and the keyboard's media keys come back to that tab
//! as actions (`navigator.mediaSession.setActionHandler()`, or the default
//! play/pause handling of its media elements).
//!
//! The tab shown is the one that most recently started playing; with none
//! playing, the one that most recently updated a session with metadata or
//! paused media. macOS (Now Playing) is not done yet: sessions there work
//! inside the page only.

use std::cell::RefCell;
use std::sync::{Mutex, PoisonError};

use rustomium_renderer::protocol::{MediaSessionInfo, PageReply};

#[cfg(target_os = "linux")]
mod mpris;
#[cfg(windows)]
mod smtc;

/// An action from the OS: (action, seek offset, seek time), for the tab
/// shown.
type OsAction = (String, Option<f64>, Option<f64>);

/// Actions from the OS overlay's threads, with the tab they are for.
static ACTIONS: Mutex<Vec<(u64, OsAction)>> = Mutex::new(Vec::new());

/// Called on the overlay's threads: queues `action` for the tab shown and
/// wakes the UI thread.
#[cfg_attr(not(any(windows, target_os = "linux")), allow(dead_code))]
fn push_action(tab: u64, action: OsAction, waker: &rustomium_renderer::Waker) {
    ACTIONS
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .push((tab, action));
    waker();
}

/// The overlay of this platform.
#[cfg(windows)]
type Overlay = smtc::Overlay;
#[cfg(target_os = "linux")]
type Overlay = mpris::Overlay;
#[cfg(not(any(windows, target_os = "linux")))]
struct Overlay;
#[cfg(not(any(windows, target_os = "linux")))]
impl Overlay {
    fn new(_waker: rustomium_renderer::Waker) -> Option<Overlay> {
        None
    }
    fn show(&self, _tab: u64, _info: &MediaSessionInfo) {}
    fn hide(&self) {}
}

#[derive(Default)]
struct State {
    /// The sessions of the tabs: (tab, state, when it last started
    /// playing or changed).
    sessions: Vec<(u64, MediaSessionInfo, u64)>,
    seq: u64,
    /// The tab and state the overlay shows.
    shown: Option<(u64, MediaSessionInfo)>,
    /// The overlay (created with the first session; `None` inside if the
    /// OS has none).
    overlay: Option<Option<Overlay>>,
}

thread_local! {
    // The UI thread's (the OS objects live there).
    static STATE: RefCell<State> = RefCell::new(State::default());
}

/// Whether a session has anything to show.
fn showable(info: &MediaSessionInfo) -> bool {
    info.playback != "none" || info.title.is_some()
}

/// The tab to show: the latest one playing, else the latest showable one.
fn choose(st: &State) -> Option<(u64, MediaSessionInfo)> {
    let latest = |playing: bool| {
        st.sessions
            .iter()
            .filter(|(_, i, _)| showable(i) && (!playing || i.playback == "playing"))
            .max_by_key(|(_, _, seq)| *seq)
            .map(|(t, i, _)| (*t, i.clone()))
    };
    latest(true).or_else(|| latest(false))
}

fn refresh(st: &mut State, waker: Option<&rustomium_renderer::Waker>) {
    let want = choose(st);
    if want == st.shown {
        return;
    }
    if st.overlay.is_none() {
        // Created on first use (no OS player registered for a browser that
        // never plays anything).
        let Some(w) = waker else { return };
        if want.is_none() {
            return;
        }
        st.overlay = Some(Overlay::new(w.clone()));
    }
    if let Some(Some(o)) = &st.overlay {
        match &want {
            Some((tab, info)) => o.show(*tab, info),
            None => o.hide(),
        }
    }
    st.shown = want;
}

/// Tab `tab`'s top-level document changed its media session.
pub(crate) fn update(tab: u64, info: MediaSessionInfo, waker: &rustomium_renderer::Waker) {
    STATE.with(|s| {
        let mut st = s.borrow_mut();
        st.seq += 1;
        let seq = st.seq;
        match st.sessions.iter_mut().find(|(t, _, _)| *t == tab) {
            Some(e) => {
                // A tab keeps its place unless it starts playing.
                let starts = info.playback == "playing" && e.1.playback != "playing";
                e.1 = info;
                if starts {
                    e.2 = seq;
                }
            }
            None => st.sessions.push((tab, info, seq)),
        }
        refresh(&mut st, Some(waker));
    });
}

/// Tab `tab` closed or committed a new document: its session ends.
pub(crate) fn tab_gone(tab: u64) {
    STATE.with(|s| {
        let mut st = s.borrow_mut();
        let before = st.sessions.len();
        st.sessions.retain(|(t, _, _)| *t != tab);
        if st.sessions.len() != before {
            refresh(&mut st, None);
        }
    });
    ACTIONS
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .retain(|(t, _)| *t != tab);
}

/// The actions the OS sent since the last call: (tab, reply for its
/// renderer).
pub(crate) fn take_actions() -> Vec<(u64, PageReply)> {
    let list = std::mem::take(&mut *ACTIONS.lock().unwrap_or_else(PoisonError::into_inner));
    list.into_iter()
        .map(|(tab, (action, seek_offset, seek_time))| {
            (
                tab,
                PageReply::MediaSessionAction {
                    action,
                    seek_offset,
                    seek_time,
                },
            )
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn info(playback: &str, title: Option<&str>) -> MediaSessionInfo {
        MediaSessionInfo {
            title: title.map(str::to_owned),
            playback: playback.into(),
            ..MediaSessionInfo::default()
        }
    }

    #[test]
    fn the_latest_playing_tab_is_shown() {
        let mut st = State::default();
        st.sessions.push((1, info("paused", Some("a")), 1));
        st.sessions.push((2, info("playing", None), 2));
        st.sessions.push((3, info("none", None), 3));
        assert_eq!(choose(&st).map(|c| c.0), Some(2));
        st.sessions[1].1.playback = "none".into();
        assert_eq!(choose(&st).map(|c| c.0), Some(1));
        st.sessions.remove(0);
        assert_eq!(choose(&st), None);
    }
}
