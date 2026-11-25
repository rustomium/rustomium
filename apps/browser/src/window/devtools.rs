//! The windowed browser as a DevTools protocol target
//! (`--remote-debugging-port`, see `crate::devtools`): every tab of every
//! window is a page target; new targets open in the first window.

use rustomium_net::NetClient;
use rustomium_ui::TabInfo as ShellTab;
use winit::event_loop::ActiveEventLoop;

use super::App;
use crate::devtools::Browser;
use crate::tab::{NavAction, Tab};

impl App {
    /// Runs the protocol hub (client messages, tab events) and the shell
    /// commands its actions produced.
    pub(super) fn run_devtools(&mut self, event_loop: &ActiveEventLoop) {
        let Some(mut devtools) = self.devtools.take() else {
            return;
        };
        devtools.run(self);
        let closing = devtools.closing() || self.devtools_quit;
        self.devtools = Some(devtools);
        // Closing a window's last tab asks to close the window.
        for i in 0..self.windows.len() {
            let commands = match self.windows.get_mut(i) {
                Some(w) => w.shell.take_commands(),
                None => continue,
            };
            if commands.is_empty() {
                continue;
            }
            self.current = i;
            for c in commands {
                self.execute(event_loop, c);
            }
        }
        if closing {
            event_loop.exit();
        }
    }
}

impl Browser for App {
    fn tab_ids(&self) -> Vec<u64> {
        self.windows
            .iter()
            .flat_map(|w| w.shell.tabs().iter().map(|t| t.id))
            .filter(|id| self.tab(*id).is_some())
            .collect()
    }

    fn tab(&self, id: u64) -> Option<&Tab> {
        self.windows
            .iter()
            .flat_map(|w| w.tabs.iter())
            .find(|t| t.id == id)
    }

    fn tab_mut(&mut self, id: u64) -> Option<&mut Tab> {
        self.windows
            .iter_mut()
            .flat_map(|w| w.tabs.iter_mut())
            .find(|t| t.id == id)
    }

    fn create_tab(&mut self, url: &str, background: bool) -> Option<u64> {
        if self.windows.is_empty() {
            return None;
        }
        self.current = 0;
        let viewport = self.viewport();
        let net = self.net()?;
        let options = self.options.renderer;
        let waker = Some(self.waker.clone());
        let state = self.windows.first_mut()?;
        let index = state.shell.tabs().len();
        let id = state
            .shell
            .insert_tab(index, ShellTab::with_url(url, url), !background);
        let mut tab = Tab::new(id, net, waker, options, viewport);
        tab.set_hidden(background);
        tab.navigate(url, NavAction::Push, 0.0);
        state.tabs.push(tab);
        Self::update_chrome(state);
        state.window.request_redraw();
        self.update_visibility();
        Some(id)
    }

    fn close_tab(&mut self, id: u64) -> bool {
        let Some(w) = self
            .windows
            .iter()
            .position(|w| w.shell.tab_index(id).is_some())
        else {
            return false;
        };
        if let Some(index) = self.windows[w].shell.tab_index(id) {
            self.windows[w].shell.close_tab(index);
        }
        self.current = w;
        self.sync_tabs();
        if let Some(state) = self.windows.get(w) {
            state.window.request_redraw();
        }
        true
    }

    fn activate_tab(&mut self, id: u64) -> bool {
        let Some(w) = self
            .windows
            .iter()
            .position(|w| w.shell.tab_index(id).is_some())
        else {
            return false;
        };
        let state = &mut self.windows[w];
        if let Some(index) = state.shell.tab_index(id) {
            state.shell.activate_tab(index);
        }
        state.window.focus_window();
        Self::update_chrome(state);
        state.window.request_redraw();
        self.update_visibility();
        true
    }

    fn close_browser(&mut self) {
        self.devtools_quit = true;
    }

    fn net(&mut self) -> Option<NetClient> {
        App::net(self)
    }
}
