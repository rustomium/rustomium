//! Pointer Lock (<https://w3c.github.io/pointerlock/>): a page that locked
//! the pointer gets the mouse's raw motion as `movementX`/`movementY`
//! deltas while the cursor is hidden and held in the window. Esc, a tab
//! switch, a navigation or the window losing the focus unlock it; a
//! notice tells the user how to get the cursor back.

use std::cell::RefCell;
use std::time::{Duration, Instant};

use rustomium_renderer::protocol::PageReply;
use winit::window::{CursorGrabMode, WindowId};

use super::WindowState;

/// The notice shown when the pointer locks.
const NOTICE: &str = "This page hid your pointer. Press Esc to exit.";
/// How long the notice shows.
const NOTICE_FOR: Duration = Duration::from_secs(3);

/// The pointer lock (one at a time).
struct Lock {
    window: WindowId,
    tab: u64,
    since: Instant,
    notice: bool,
}

thread_local! {
    static LOCK: RefCell<Option<Lock>> = const { RefCell::new(None) };
}

/// Locks the pointer for the page of `tab` (the caller checked that the
/// tab is active and the window focused): hides the cursor and holds it
/// in the window. Returns whether it locked.
pub(super) fn lock(state: &mut WindowState, tab: u64) -> bool {
    if LOCK.with_borrow(|l| {
        l.as_ref()
            .is_some_and(|l| l.window == state.id && l.tab == tab)
    }) {
        return true;
    }
    unlock(state, true);
    // `Locked` keeps the cursor still (Wayland, macOS); elsewhere it is
    // confined to the window and the deltas come from raw input.
    let grabbed = state
        .window
        .set_cursor_grab(CursorGrabMode::Locked)
        .or_else(|_| state.window.set_cursor_grab(CursorGrabMode::Confined))
        .is_ok();
    if !grabbed {
        return false;
    }
    state.window.set_cursor_visible(false);
    state.shell.set_page_notice(tab, Some(NOTICE.to_owned()));
    LOCK.with_borrow_mut(|l| {
        *l = Some(Lock {
            window: state.id,
            tab,
            since: Instant::now(),
            notice: true,
        });
    });
    true
}

/// Unlocks the pointer of `state`'s window, if locked; the page is told
/// when `notify` (the browser ended the lock, not the page).
pub(super) fn unlock(state: &mut WindowState, notify: bool) {
    let Some(lock) = LOCK.with_borrow_mut(|l| l.take_if(|l| l.window == state.id)) else {
        return;
    };
    let _ = state.window.set_cursor_grab(CursorGrabMode::None);
    state.window.set_cursor_visible(true);
    if lock.notice {
        state.shell.set_page_notice(lock.tab, None);
    }
    if notify && let Some(t) = state.tabs.iter_mut().find(|t| t.id == lock.tab) {
        t.page_reply(0, PageReply::PointerLock(false));
    }
}

/// The tab whose page locked the pointer in `window`.
pub(super) fn locked_tab(window: WindowId) -> Option<u64> {
    LOCK.with_borrow(|l| l.as_ref().filter(|l| l.window == window).map(|l| l.tab))
}

/// Raw mouse motion (physical pixels): goes to the locked page as CSS
/// pixel deltas.
pub(super) fn motion(state: &mut WindowState, dx: f64, dy: f64) {
    let Some(tab) = locked_tab(state.id) else {
        return;
    };
    if !state.focused {
        return;
    }
    let zoom = state.window.scale_factor();
    if let Some(t) = state.tabs.iter_mut().find(|t| t.id == tab) {
        t.pointer_lock_move((dx / zoom) as f32, (dy / zoom) as f32);
    }
}

/// Keeps the lock in step with the window: it ends when its tab is no
/// longer the active one or the window lost the focus; the notice hides
/// after a while.
pub(super) fn sync(state: &mut WindowState, active: Option<u64>) {
    let Some((tab, since, notice)) = LOCK.with_borrow(|l| {
        l.as_ref()
            .filter(|l| l.window == state.id)
            .map(|l| (l.tab, l.since, l.notice))
    }) else {
        return;
    };
    if Some(tab) != active || !state.focused {
        unlock(state, true);
        return;
    }
    if notice && since.elapsed() >= NOTICE_FOR {
        state.shell.set_page_notice(tab, None);
        LOCK.with_borrow_mut(|l| {
            if let Some(l) = l.as_mut() {
                l.notice = false;
            }
        });
    }
}

/// Whether the notice is still showing (the caller polls again soon).
pub(super) fn notice_pending() -> bool {
    LOCK.with_borrow(|l| l.as_ref().is_some_and(|l| l.notice))
}
