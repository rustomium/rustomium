//! "Leave site?": closing tabs and windows whose pages may ask the user to
//! stay (`beforeunload`, see `crate::tab::leaving`), and the prompt.

use winit::event_loop::ActiveEventLoop;

use super::{App, WindowState, page};

impl App {
    /// The user closes window `index`: its pages that may ask to stay are
    /// asked first.
    pub(super) fn ask_to_close_window(&mut self, event_loop: &ActiveEventLoop, index: usize) {
        let Some(state) = self.windows.get_mut(index) else {
            return;
        };
        state.closing = true;
        let mut asked = false;
        for tab in state.tabs.iter_mut().filter(|t| t.asks_before_closing()) {
            tab.ask_to_close();
            asked = true;
        }
        if !asked {
            self.close_window(event_loop, index);
        }
    }

    /// The user closes tab `id` of the current window, whose page has to be
    /// asked.
    pub(super) fn ask_to_close_tab(&mut self, id: u64) {
        let Some(state) = self.windows.get_mut(self.current) else {
            return;
        };
        if let Some(tab) = state.tabs.iter_mut().find(|t| t.id == id) {
            tab.ask_to_close();
        }
    }

    /// Closes the tabs whose pages (or the user) agreed, and a closing
    /// window once all of its did.
    pub(super) fn close_closable(&mut self, event_loop: &ActiveEventLoop) {
        for id in std::mem::take(&mut self.closable) {
            let Some(index) = self
                .windows
                .iter()
                .position(|w| w.tabs.iter().any(|t| t.id == id))
            else {
                continue;
            };
            let state = &mut self.windows[index];
            state.shell.set_tab_asks(id, false);
            if let Some(tab) = state.tabs.iter_mut().find(|t| t.id == id) {
                tab.may_close();
            }
            if state.closing || state.tabs.len() == 1 {
                match state.tabs.iter().find(|t| t.asks_before_closing()) {
                    // Its answer, or its prompt, is next.
                    Some(waiting) => activate(state, waiting.id),
                    None => self.close_window(event_loop, index),
                }
            } else if let Some(i) = state.shell.tab_index(id) {
                state.shell.close_tab(i);
                state.window.request_redraw();
                let current = std::mem::replace(&mut self.current, index);
                self.sync_tabs();
                self.current = current;
            }
        }
    }
}

fn activate(state: &mut WindowState, id: u64) {
    if let Some(i) = state.shell.tab_index(id) {
        state.shell.activate_tab(i);
    }
}

/// The page of tab `id` wants the user asked.
pub(super) fn confirm(state: &mut WindowState, id: u64, closing: bool) {
    if closing {
        activate(state, id);
    }
    page::ask_leave(id);
}
