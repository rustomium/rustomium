//! The windowed browser as a DevTools protocol target
//! (`--remote-debugging-port`, see `crate::devtools`): every tab of every
//! window is a page target; new targets open in the first browser window.
//!
//! It also has the built-in developer tools (F12, Ctrl+Shift+I): a window
//! of their own per inspected tab (undocked, as Chrome can show them),
//! whose one tab shows `rustomium://devtools` (see
//! `crate::devtools::frontend`). F12 in a browser window opens the tools
//! of its active tab or closes them; F12 in a tools window closes it. The
//! tools stay attached to their tab while it navigates or moves to another
//! window, and close with it. Without `--remote-debugging-port` the hub
//! runs only while tools windows are open, and opens no socket.

use rustomium_net::NetClient;
use rustomium_ui::TabInfo as ShellTab;
use winit::dpi::LogicalSize;
use winit::event_loop::ActiveEventLoop;

use super::App;
use super::manager::NewWindow;
use crate::devtools::Browser;
use crate::tab::{NavAction, Tab};

impl App {
    /// Runs the protocol hub (client messages, tab events) and the shell
    /// commands its actions produced.
    pub(super) fn run_devtools(&mut self, event_loop: &ActiveEventLoop) {
        let inbox = std::mem::take(&mut self.devtools_inbox);
        let Some(mut devtools) = self.devtools.take() else {
            return;
        };
        for (page, message) in inbox {
            match message {
                Some(data) => devtools.frontend_message(page, data),
                None => devtools.frontend_reloaded(page),
            }
        }
        devtools.run(self);
        let closing = devtools.closing() || self.devtools_quit;
        let closed = devtools.take_closed_frontends();
        // Without a server the hub only serves open tools windows.
        if devtools.has_server() || devtools.has_frontends() {
            self.devtools = Some(devtools);
        }
        // Tools whose tab closed close too.
        for page in closed {
            if let Some(i) = self.devtools_window_of_page(page) {
                self.close_window(event_loop, i);
            }
        }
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

impl App {
    /// F12 / Ctrl+Shift+I: in a browser window, opens the developer tools
    /// of its active tab (or closes them if open); in a tools window,
    /// closes it.
    pub(super) fn toggle_devtools(&mut self, event_loop: &ActiveEventLoop) {
        let Some(state) = self.windows.get(self.current) else {
            return;
        };
        if state.devtools_for.is_some() {
            let index = self.current;
            self.close_window(event_loop, index);
            return;
        }
        let Some(tab) = state
            .shell
            .tabs()
            .get(state.shell.active_tab())
            .map(|t| t.id)
        else {
            return;
        };
        let open = self
            .devtools
            .as_ref()
            .and_then(|d| d.frontend_page(tab))
            .and_then(|page| self.devtools_window_of_page(page));
        match open {
            Some(i) => self.close_window(event_loop, i),
            None => self.open_devtools(event_loop, tab),
        }
    }

    /// Opens a developer tools window for tab `inspected`.
    fn open_devtools(&mut self, event_loop: &ActiveEventLoop, inspected: u64) {
        let source = self.current;
        let Some(state) = self.windows.get(source) else {
            return;
        };
        let size = LogicalSize::new(1000.0, 680.0).to_physical(state.window.scale_factor());
        // Next to the browser window, as far as the screen allows.
        let position = state.window.outer_position().ok().map(|p| {
            let width = state.window.outer_size().width as i32;
            let x = state.window.current_monitor().map_or(p.x + 60, |m| {
                let right = m.position().x + m.size().width as i32;
                (p.x + width)
                    .min(right - size.width as i32)
                    .max(m.position().x)
            });
            winit::dpi::PhysicalPosition::new(x, p.y + 40)
        });
        if self.devtools.is_none() {
            self.devtools = Some(crate::devtools::start_local(self.waker.clone()));
        }
        let init = NewWindow {
            tabs: Vec::new(),
            position,
            size: Some(size),
            devtools_for: Some(inspected),
            partition: crate::partition::Partition::Normal,
        };
        let Some(index) = self.open_window(event_loop, init, Vec::new()) else {
            return;
        };
        let page = self.windows[index].shell.tabs().first().map(|t| t.id);
        if let (Some(page), Some(devtools)) = (page, self.devtools.as_mut()) {
            devtools.attach_frontend(page, inspected);
        }
        self.windows[index].window.focus_window();
        self.current = source;
    }

    /// The window showing developer tools page tab `page`.
    fn devtools_window_of_page(&self, page: u64) -> Option<usize> {
        self.windows
            .iter()
            .position(|w| w.devtools_for.is_some() && w.tabs.iter().any(|t| t.id == page))
    }

    /// A developer tools window with these page tabs closed.
    pub(super) fn devtools_pages_closed(&mut self, pages: &[u64]) {
        let Some(mut devtools) = self.devtools.take() else {
            return;
        };
        for page in pages {
            devtools.detach_frontend(self, *page);
        }
        if devtools.has_server() || devtools.has_frontends() {
            self.devtools = Some(devtools);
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
        // The first browser window (not a developer tools window).
        let first = self.windows.iter().position(|w| w.devtools_for.is_none())?;
        self.current = first;
        let viewport = self.viewport();
        let net = self.net()?;
        let options = self.options.renderer;
        let waker = Some(self.waker.clone());
        let state = self.windows.get_mut(first)?;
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
