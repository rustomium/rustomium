//! Several browser windows in one process, and moving tabs between them
//! (UI-004).
//!
//! All windows share the event loop, the renderer of the window surfaces
//! (one GPU device, or the CPU presentation path) and the network service.
//! Each window has its own [`BrowserShell`] and list of [`Tab`]s.
//!
//! A tab moves by handing over its two halves: the shell's model with the
//! page view and scroll position ([`BrowserShell::detach_tab`] /
//! [`BrowserShell::attach_tab`]) and the browser-side [`Tab`] with its
//! renderer, history and navigation state. The renderer keeps running —
//! it never notices: all renderers share one waker, the window that owns
//! a tab drains its messages and shows its frames, and the tab is resized
//! to its new window's content area.
//!
//! Dragging a tab out of the strip ([`ShellCommand::DetachTab`]) opens a
//! window for it under the pointer that follows the pointer until the
//! button is released; dragging a window's only tab moves that window.
//! Over another window's tab strip the dragged window hides and the strip
//! shows where the tab will be inserted; releasing there moves the tab in
//! and closes the emptied window.
//!
//! Pointer positions are window-relative, so the drag maps them to desktop
//! coordinates with the windows' inner positions (physical px; winit makes
//! the process per-monitor DPI aware on Windows) and back to each window's
//! logical px with its own scale factor, which works across monitors with
//! different DPI. Platforms that do not report window positions (Wayland)
//! cannot follow the pointer or find drop targets: there a torn-off tab
//! gets a window the compositor places and an interactive move is
//! requested, and dropping into another window is not available.
//!
//! [`ShellCommand::DetachTab`]: rustomium_ui::ShellCommand::DetachTab

use rustomium_gfx::{Point, Vec2};
use rustomium_ui::{BrowserShell, DetachedTab};
use winit::dpi::{PhysicalPosition, PhysicalSize};
use winit::event::{ElementState, MouseButton, WindowEvent};
use winit::event_loop::ActiveEventLoop;
use winit::window::{Window, WindowId};

use super::{App, trace};
use crate::tab::Tab;

/// How to open a window.
#[derive(Debug, Default)]
pub(super) struct NewWindow {
    /// Its tabs (a torn-off tab); empty for a new tab page or the URL given
    /// on the command line.
    pub(super) tabs: Vec<DetachedTab>,
    /// Outer position (physical px); the platform's choice if `None`.
    pub(super) position: Option<PhysicalPosition<i32>>,
    /// Inner size (physical px); the default size if `None`.
    pub(super) size: Option<PhysicalSize<u32>>,
    /// A developer tools window for this tab (see `window/devtools.rs`).
    pub(super) devtools_for: Option<u64>,
    /// The profile partition of its tabs (a private window).
    pub(super) partition: crate::partition::Partition,
}

/// A tab being dragged between windows.
#[derive(Debug, Clone, Copy)]
pub(super) struct TabMove {
    tab: u64,
    /// The window showing the tab, which follows the pointer.
    window: WindowId,
    /// The window that received the press (it gets the pointer events
    /// until the release).
    source: WindowId,
    /// The pointer position in `window`'s client area (logical px).
    grab: Vec2,
    /// The window and insertion index the tab would be dropped into.
    target: Option<(WindowId, usize)>,
    /// `window` is hidden while the tab hovers a drop target.
    hidden: bool,
}

/// Moves tab `id` from one window's tabs to another's at `index`: the
/// shell model (with page view and scroll position) and the browser-side
/// [`Tab`] (with its renderer and history). Returns `false` if the tab is
/// not in `from`.
pub(super) fn transfer_tab(
    (from_shell, from_tabs): (&mut BrowserShell, &mut Vec<Tab>),
    (to_shell, to_tabs): (&mut BrowserShell, &mut Vec<Tab>),
    id: u64,
    index: usize,
    activate: bool,
) -> bool {
    let Some(pos) = from_tabs.iter().position(|t| t.id == id) else {
        return false;
    };
    let Some(detached) = from_shell.detach_tab(id) else {
        return false;
    };
    let tab = from_tabs.remove(pos);
    to_shell.attach_tab(index, detached, activate);
    to_tabs.push(tab);
    true
}

/// The desktop position (physical px) of a pointer position `pos` in a
/// window whose client area is at `inner`.
pub(super) fn to_global(inner: PhysicalPosition<i32>, pos: PhysicalPosition<f64>) -> (f64, f64) {
    (f64::from(inner.x) + pos.x, f64::from(inner.y) + pos.y)
}

/// The logical position in a window (client area at `inner`, `scale`
/// factor) of a desktop position.
pub(super) fn to_local(inner: PhysicalPosition<i32>, scale: f64, global: (f64, f64)) -> Point {
    Point::new(
        ((global.0 - f64::from(inner.x)) / scale) as f32,
        ((global.1 - f64::from(inner.y)) / scale) as f32,
    )
}

/// The outer position of a window that puts its client point `grab`
/// (logical px, `scale` factor) under the desktop position `global`;
/// `frame` is the offset of the client area from the outer position.
pub(super) fn window_position(
    global: (f64, f64),
    grab: Vec2,
    scale: f64,
    frame: (i32, i32),
) -> PhysicalPosition<i32> {
    PhysicalPosition::new(
        (global.0 - f64::from(grab.x) * scale).round() as i32 - frame.0,
        (global.1 - f64::from(grab.y) * scale).round() as i32 - frame.1,
    )
}

/// The offset of a window's client area from its outer position (the
/// system title bar and borders; zero with our own title bar).
fn frame_offset(window: &Window) -> (i32, i32) {
    match (window.inner_position(), window.outer_position()) {
        (Ok(i), Ok(o)) => (i.x - o.x, i.y - o.y),
        _ => (0, 0),
    }
}

/// Mutable references to two different elements.
fn pair_mut<T>(items: &mut [T], a: usize, b: usize) -> (&mut T, &mut T) {
    assert_ne!(a, b);
    if a < b {
        let (x, y) = items.split_at_mut(b);
        (&mut x[a], &mut y[0])
    } else {
        let (x, y) = items.split_at_mut(a);
        (&mut y[0], &mut x[b])
    }
}

impl App {
    fn window_index(&self, id: WindowId) -> Option<usize> {
        self.windows.iter().position(|w| w.id == id)
    }

    /// Opens a window with `init`, taking over `tabs` (the renderers of
    /// `init.tabs`). Returns its index; the current window is unchanged.
    pub(super) fn open_window(
        &mut self,
        event_loop: &ActiveEventLoop,
        init: NewWindow,
        tabs: Vec<Tab>,
    ) -> Option<usize> {
        let previous = self.current;
        match self.create_window(event_loop, init) {
            Ok(mut state) => {
                state.tabs = tabs;
                self.windows.push(state);
                let index = self.windows.len() - 1;
                self.current = index;
                // Present right away (a moved tab shows its last frame),
                // then resize the tabs to this window.
                self.redraw();
                self.sync_tabs();
                if let Some(state) = self.windows.get(index) {
                    state.window.request_redraw();
                }
                trace(&self.options, "window opened");
                self.current = previous;
                Some(index)
            }
            Err(e) => {
                eprintln!("rustomium: {e}");
                for tab in tabs {
                    tab.close();
                }
                self.current = previous;
                None
            }
        }
    }

    /// Closes window `index` and its tabs; closing the last window exits.
    pub(super) fn close_window(&mut self, event_loop: &ActiveEventLoop, index: usize) {
        if index >= self.windows.len() {
            return;
        }
        let mut state = self.windows.remove(index);
        // (The page's tab comes back from the print preview.)
        super::print::close(&mut state);
        if state.devtools_for.is_some() {
            // The developer tools page's session ends.
            let pages: Vec<u64> = state.tabs.iter().map(|t| t.id).collect();
            self.devtools_pages_closed(&pages);
        }
        if self
            .tab_move
            .is_some_and(|m| m.window == state.id || m.source == state.id)
        {
            self.tab_move = None;
            for w in &mut self.windows {
                w.shell.set_drop_marker(None);
            }
        }
        if self.windows.is_empty() {
            // `RUSTOMIUM_TRACE`: collect while the renderers still run.
            crate::tracing::before_exit();
        }
        for tab in state.tabs {
            tab.close();
        }
        drop(state.surface);
        // The last private window: its cookies, storage, cache and
        // permissions go.
        if state.partition.is_private() && !self.windows.iter().any(|w| w.partition.is_private()) {
            crate::partition::end_private_session();
        }
        if self.current == index {
            self.current = usize::MAX;
        } else if self.current > index && self.current != usize::MAX {
            self.current -= 1;
        }
        // Developer tools windows do not keep the browser open.
        if !self.windows.is_empty() && self.windows.iter().all(|w| w.devtools_for.is_some()) {
            while !self.windows.is_empty() {
                self.close_window(event_loop, 0);
            }
            return;
        }
        if self.windows.is_empty() {
            event_loop.exit();
        }
    }

    /// Starts dragging tab `tab` of the current window out of its strip:
    /// `grab` is where the pointer holds it (relative to the tab).
    pub(super) fn begin_tab_move(&mut self, event_loop: &ActiveEventLoop, tab: u64, grab: Vec2) {
        let src = self.current;
        let Some(state) = self.windows.get_mut(src) else {
            return;
        };
        let Some(index) = state.shell.tab_index(tab) else {
            return;
        };
        let Some(slot) = state.shell.tab_rect(index) else {
            return;
        };
        let global = state
            .window
            .inner_position()
            .ok()
            .map(|p| to_global(p, state.cursor));
        let source = state.id;
        if state.shell.tabs().len() == 1 {
            // A window's only tab: the window itself moves.
            match global {
                Some(_) => {
                    self.tab_move = Some(TabMove {
                        tab,
                        window: source,
                        source,
                        grab: Vec2::new(slot.x0 + grab.x, slot.y0 + grab.y),
                        target: None,
                        hidden: false,
                    });
                }
                // No window positions (Wayland): the platform moves it.
                None => {
                    let _ = state.window.drag_window();
                }
            }
            return;
        }
        // Tear off: the tab with its renderer goes to a new window of the
        // same size, placed so that the pointer holds the tab at the same
        // spot (the tab is the first one there, laid out like here).
        let Some(pos) = state.tabs.iter().position(|t| t.id == tab) else {
            return;
        };
        let Some(detached) = state.shell.detach_tab(tab) else {
            return;
        };
        let moved = state.tabs.remove(pos);
        let first = state.shell.tab_rect(0).unwrap_or(slot);
        let grab = Vec2::new(first.x0 + grab.x, first.y0 + grab.y);
        let scale = state.window.scale_factor();
        let position = global.map(|g| window_position(g, grab, scale, frame_offset(&state.window)));
        let size = state.window.inner_size();
        let partition = state.partition;
        self.sync_tabs();
        self.redraw();
        let init = NewWindow {
            tabs: vec![detached],
            position,
            size: Some(size),
            devtools_for: None,
            partition,
        };
        let Some(new) = self.open_window(event_loop, init, vec![moved]) else {
            return;
        };
        let window = self.windows[new].id;
        if global.is_some() {
            self.tab_move = Some(TabMove {
                tab,
                window,
                source,
                grab,
                target: None,
                hidden: false,
            });
        } else {
            let _ = self.windows[new].window.drag_window();
        }
        self.current = src;
    }

    /// Handles window events while a tab is dragged between windows;
    /// returns `true` if the event was consumed.
    pub(super) fn tab_move_event(
        &mut self,
        event_loop: &ActiveEventLoop,
        id: WindowId,
        event: &WindowEvent,
    ) -> bool {
        let Some(m) = self.tab_move else {
            return false;
        };
        match event {
            WindowEvent::CursorMoved { position, .. } if id == m.source => {
                self.tab_move_to(*position);
                true
            }
            WindowEvent::CursorMoved { .. } => true,
            WindowEvent::MouseInput {
                button: MouseButton::Left,
                state,
                ..
            } => {
                // A press means the release was missed: drop now as well.
                self.finish_tab_move(event_loop);
                *state == ElementState::Released
            }
            _ => false,
        }
    }

    /// Paints the windows that need it right away: while the pointer is
    /// captured and windows move, Windows delivers paint requests late.
    fn redraw_now(&mut self) {
        let current = self.current;
        for i in 0..self.windows.len() {
            if self.windows[i].shell.needs_redraw() && self.windows[i].frames > 0 {
                self.current = i;
                self.redraw();
            }
        }
        self.current = current;
    }

    /// The pointer moved to `pos` in the source window.
    fn tab_move_to(&mut self, pos: PhysicalPosition<f64>) {
        let Some(mut m) = self.tab_move else { return };
        let Some(src) = self.window_index(m.source) else {
            return;
        };
        self.windows[src].cursor = pos;
        let Ok(inner) = self.windows[src].window.inner_position() else {
            return;
        };
        let global = to_global(inner, pos);
        // Over another window's tab strip? Only of the same partition: a
        // tab never moves between a private and a normal window.
        let partition = self.windows[src].partition;
        let mut target = None;
        for w in &mut self.windows {
            if w.id == m.window || w.window.is_minimized() == Some(true) || w.partition != partition
            {
                continue;
            }
            let Ok(inner) = w.window.inner_position() else {
                continue;
            };
            let local = to_local(inner, w.window.scale_factor(), global);
            let size = w.window.inner_size();
            let scale = w.window.scale_factor();
            let inside = local.x >= 0.0
                && local.y >= -20.0
                && f64::from(local.x) < f64::from(size.width) / scale
                && f64::from(local.y) < f64::from(size.height) / scale;
            if inside && let Some(index) = w.shell.drop_index(local) {
                target = Some((w.id, index));
                break;
            }
        }
        for w in &mut self.windows {
            let marker = target.filter(|t| t.0 == w.id).map(|t| t.1);
            w.shell.set_drop_marker(marker);
        }
        self.redraw_now();
        if let Some(moved) = self.window_index(m.window) {
            let window = &self.windows[moved].window;
            if target.is_some() {
                if !m.hidden {
                    window.set_visible(false);
                    m.hidden = true;
                }
            } else {
                let scale = window.scale_factor();
                let at = window_position(global, m.grab, scale, frame_offset(window));
                window.set_outer_position(at);
                if m.hidden {
                    window.set_visible(true);
                    m.hidden = false;
                }
            }
        }
        m.target = target;
        self.tab_move = Some(m);
    }

    /// The button was released: drops the tab into the target window's
    /// strip, or leaves it in its window where it is.
    fn finish_tab_move(&mut self, event_loop: &ActiveEventLoop) {
        let Some(m) = self.tab_move.take() else {
            return;
        };
        for w in &mut self.windows {
            w.shell.set_drop_marker(None);
            w.window.request_redraw();
        }
        let Some(from) = self.window_index(m.window) else {
            return;
        };
        let target = m
            .target
            .and_then(|(id, index)| Some((self.window_index(id)?, index)));
        let Some((to, index)) = target.filter(|(to, _)| {
            *to != from && self.windows[*to].partition == self.windows[from].partition
        }) else {
            let window = &self.windows[from].window;
            if m.hidden {
                window.set_visible(true);
            }
            window.focus_window();
            return;
        };
        let previous = self.current;
        {
            let (a, b) = pair_mut(&mut self.windows, from, to);
            transfer_tab(
                (&mut a.shell, &mut a.tabs),
                (&mut b.shell, &mut b.tabs),
                m.tab,
                index,
                true,
            );
        }
        // The tab gets the target window's viewport.
        self.current = to;
        self.sync_tabs();
        self.windows[to].window.focus_window();
        self.windows[to].window.request_redraw();
        if self.windows[from].shell.tabs().is_empty() {
            self.close_window(event_loop, from);
        } else {
            self.current = from;
            self.sync_tabs();
            let window = &self.windows[from].window;
            if m.hidden {
                window.set_visible(true);
            }
            window.request_redraw();
        }
        self.current = previous;
    }
}

#[cfg(test)]
mod tests {
    use rustomium_net::{NetClient, NetConfig};
    use rustomium_renderer::{RendererOptions, Viewport};
    use rustomium_text::FontContext;
    use rustomium_ui::{ShellOptions, TabInfo, Theme};

    use super::*;
    use crate::tab::NavAction;

    fn shell(titles: &[&str]) -> BrowserShell {
        let mut shell = BrowserShell::new(ShellOptions {
            theme: Theme::light(),
            custom_frame: true,
            fonts: FontContext::bundled_only(),
        });
        let tabs = titles.iter().map(|t| TabInfo::with_url(t, "")).collect();
        shell.set_tabs(tabs, 0);
        shell
    }

    #[test]
    fn global_and_local_positions_across_monitors() {
        // A window at (100, 50) on a 100% monitor, another at (2000, 0)
        // on a 150% monitor to its right.
        let a = PhysicalPosition::new(100, 50);
        let b = PhysicalPosition::new(2000, 0);
        let g = to_global(a, PhysicalPosition::new(1990.0, 75.0));
        assert_eq!(g, (2090.0, 125.0));
        assert_eq!(to_local(b, 1.5, g), Point::new(60.0, 125.0 / 1.5));
        assert_eq!(to_local(a, 1.0, g), Point::new(1990.0, 75.0));
        // A window whose client point (30, 20) logical is under `g`.
        assert_eq!(
            window_position(g, Vec2::new(30.0, 20.0), 1.5, (0, 0)),
            PhysicalPosition::new(2045, 95)
        );
        // With a system title bar of 31 px and 8 px borders.
        assert_eq!(
            window_position(g, Vec2::new(30.0, 20.0), 1.0, (8, 31)),
            PhysicalPosition::new(2052, 74)
        );
    }

    #[test]
    fn pair_mut_returns_both_in_order() {
        let mut v = [1, 2, 3];
        let (a, b) = pair_mut(&mut v, 2, 0);
        std::mem::swap(a, b);
        assert_eq!(v, [3, 2, 1]);
    }

    /// Moving a tab between two windows keeps its renderer, history and
    /// page: nothing is reloaded.
    #[test]
    fn moving_a_tab_between_windows_keeps_its_renderer() {
        let net = NetClient::launch_in_process(NetConfig::default()).expect("network");
        let options = RendererOptions {
            system_fonts: false,
            ..RendererOptions::default()
        };
        let mut shell_a = shell(&["one", "two"]);
        let mut shell_b = shell(&["three"]);
        let mut tabs_a: Vec<Tab> = Vec::new();
        let mut tabs_b: Vec<Tab> = Vec::new();
        for info in shell_a.tabs() {
            let mut tab = Tab::new(info.id, net.clone(), None, options, Viewport::default());
            tab.navigate("data:text/html,<p>first", NavAction::Push, 0.0);
            tab.navigate("data:text/html,<p>second", NavAction::Push, 0.0);
            tabs_a.push(tab);
        }
        let moved = shell_a.tabs()[1].id;
        let before = {
            let t = tabs_a.iter().find(|t| t.id == moved).unwrap();
            (t.renderer_starts(), t.has_renderer(), t.url.clone())
        };
        assert_eq!((before.0, before.1), (1, true));

        assert!(transfer_tab(
            (&mut shell_a, &mut tabs_a),
            (&mut shell_b, &mut tabs_b),
            moved,
            0,
            true,
        ));
        assert_eq!(shell_a.tabs().len(), 1);
        assert_eq!(tabs_a.len(), 1);
        assert_eq!(shell_b.tabs()[0].id, moved);
        assert_eq!(shell_b.active_tab(), 0);
        let tab = tabs_b.iter_mut().find(|t| t.id == moved).expect("moved");
        // Same renderer (none started), same state.
        assert_eq!(
            (tab.renderer_starts(), tab.has_renderer(), tab.url.clone()),
            before
        );
        // The new window's viewport goes to the same renderer.
        tab.resize(Viewport {
            width: 640.0,
            height: 480.0,
            ..Viewport::default()
        });
        assert_eq!(tab.renderer_starts(), 1);
        // Unknown tabs are not moved.
        assert!(!transfer_tab(
            (&mut shell_a, &mut tabs_a),
            (&mut shell_b, &mut tabs_b),
            moved,
            0,
            true,
        ));
        for t in tabs_a.into_iter().chain(tabs_b) {
            t.close();
        }
    }
}
