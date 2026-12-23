//! Session restore glue (FEA-003): records every window's tabs (order,
//! active tab, back/forward entries with titles and scroll positions) in
//! the profile's session log, and reopens them on the next start, after a
//! normal exit or a crash (see `rustomium_features::session`).

use rustomium_features::session::{Command, EntryState, SessionState, TabState};
use rustomium_ui::TabInfo;
use winit::event_loop::ActiveEventLoop;

use super::{App, NewWindow, trace};
use crate::history::Entry;
use crate::tab::NavAction;

fn window_key(id: winit::window::WindowId) -> u64 {
    u64::from(id)
}

impl App {
    /// Appends what changed since the last call to the session log. The
    /// last window closing is not recorded, so it is what comes back.
    pub(super) fn save_session(&mut self) {
        // Only private windows left: the last normal window is what comes
        // back, as if it had been the last window.
        if !self
            .windows
            .iter()
            .any(|w| w.devtools_for.is_none() && !w.partition.is_private())
        {
            return;
        }
        let mut commands = Vec::new();
        let saved = crate::profile::with_session(|log| log.state().clone()).unwrap_or_default();
        let mut live_tabs = Vec::new();
        let mut live_windows = Vec::new();
        // Developer tools windows are not restored, private windows leave
        // no trace.
        for w in self
            .windows
            .iter()
            .filter(|w| w.devtools_for.is_none() && !w.partition.is_private())
        {
            let wid = window_key(w.id);
            live_windows.push(wid);
            let previous = saved.windows.iter().find(|s| s.id == wid);
            if previous.is_none() {
                commands.push(Command::Window { id: wid });
            }
            let order: Vec<u64> = w.shell.tabs().iter().map(|t| t.id).collect();
            for (index, id) in order.iter().enumerate() {
                let Some(tab) = w.tabs.iter().find(|t| t.id == *id) else {
                    continue;
                };
                let entries: Vec<EntryState> = tab
                    .history
                    .entries()
                    .iter()
                    .map(|e| EntryState {
                        url: e.url.clone(),
                        title: e.title.clone(),
                        scroll_y: e.scroll_y,
                    })
                    .collect();
                if entries.is_empty() {
                    continue;
                }
                live_tabs.push(*id);
                commands.push(Command::Tab {
                    window: wid,
                    index,
                    tab: TabState {
                        id: *id,
                        entries,
                        current: tab.history.index().unwrap_or(0),
                    },
                });
            }
            let saved_order: Vec<u64> = previous
                .map(|p| p.tabs.iter().map(|t| t.id).collect())
                .unwrap_or_default();
            let live_order: Vec<u64> = order
                .iter()
                .copied()
                .filter(|t| live_tabs.contains(t))
                .collect();
            if !saved_order.is_empty() && saved_order != live_order {
                commands.push(Command::Order {
                    window: wid,
                    tabs: live_order,
                });
            }
            if let Some(active) = w.shell.tabs().get(w.shell.active_tab()).map(|t| t.id)
                && previous.and_then(|p| p.active) != Some(active)
            {
                commands.push(Command::Active {
                    window: wid,
                    tab: active,
                });
            }
        }
        for w in &saved.windows {
            if !live_windows.contains(&w.id) {
                commands.push(Command::CloseWindow { id: w.id });
                continue;
            }
            for t in &w.tabs {
                if !live_tabs.contains(&t.id) {
                    commands.push(Command::CloseTab { id: t.id });
                }
            }
        }
        if commands.is_empty() {
            return;
        }
        crate::profile::with_session(|log| {
            for c in commands {
                log.append(c);
            }
        });
    }

    /// Reopens the windows of a previous session; `false` if there was
    /// nothing to restore.
    pub(super) fn restore_session(
        &mut self,
        event_loop: &ActiveEventLoop,
        state: SessionState,
    ) -> bool {
        let mut restored = false;
        for saved in state.windows.iter().filter(|w| !w.tabs.is_empty()) {
            let mut state = match self.create_window(event_loop, NewWindow::default()) {
                Ok(s) => s,
                Err(e) => {
                    eprintln!("rustomium: {e}");
                    continue;
                }
            };
            let infos: Vec<TabInfo> = saved
                .tabs
                .iter()
                .map(|t| {
                    let e = &t.entries[t.current.min(t.entries.len() - 1)];
                    let title = if e.title.is_empty() { &e.url } else { &e.title };
                    TabInfo::with_url(title, &e.url)
                })
                .collect();
            let active = saved
                .active
                .and_then(|a| saved.tabs.iter().position(|t| t.id == a))
                .unwrap_or(0);
            state.shell.set_tabs(infos, active);
            state.window.request_redraw();
            self.windows.push(state);
            self.current = self.windows.len() - 1;
            self.redraw();
            self.sync_tabs();
            // Put back the back/forward lists and reload the current entry
            // with its scroll position.
            if let Some(w) = self.windows.get_mut(self.current) {
                let order: Vec<u64> = w.shell.tabs().iter().map(|t| t.id).collect();
                for (id, saved_tab) in order.iter().zip(&saved.tabs) {
                    let Some(tab) = w.tabs.iter_mut().find(|t| t.id == *id) else {
                        continue;
                    };
                    let entries = saved_tab
                        .entries
                        .iter()
                        .map(|e| Entry {
                            title: e.title.clone(),
                            scroll_y: e.scroll_y,
                            ..Entry::new(&e.url)
                        })
                        .collect();
                    tab.history.restore(entries, saved_tab.current);
                    if let Some(i) = tab.history.index()
                        && let Some((url, y)) =
                            tab.history.get(i).map(|e| (e.url.clone(), e.scroll_y))
                    {
                        // `navigate` stores its scroll argument in the
                        // current entry first: pass the saved one.
                        tab.navigate(&url, NavAction::GoTo(i), y);
                    }
                }
            }
            restored = true;
        }
        if restored {
            self.current = 0;
            trace(&self.options, "session restored");
        }
        restored
    }
}
