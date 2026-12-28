//! Window glue for downloads, passwords and the app menu: shell commands
//! from the downloads bubble, the password bubble, the sign-in dropdown
//! and the menu; renderer reports routed to `downloads.rs` and
//! `passwords.rs`; the downloads list shown in every window.

use std::sync::atomic::{AtomicU64, Ordering};

use rustomium_renderer::PdfCommand;
use rustomium_ui::{BrowserShell, DownloadCommand, MenuCommand, PdfAction, ShellCommand, TabInfo};
use winit::event_loop::ActiveEventLoop;

use super::{App, NEW_TAB_URL};
use crate::partition::Partition;
use crate::passwords::{self, Outcome};
use crate::tab::{LoginEvent, NavAction, Tab};

/// Downloads list version last shown in the windows.
static SHOWN_VERSION: AtomicU64 = AtomicU64::new(0);
/// Download entries in the bubble.
const BUBBLE_ITEMS: usize = 5;

/// Applies a password manager outcome to `tab` (in `shell`).
pub(super) fn apply_password_outcome(shell: &mut BrowserShell, tab: &mut Tab, outcome: Outcome) {
    let id = tab.id;
    let active = shell.tabs().get(shell.active_tab()).map(|t| t.id) == Some(id);
    match outcome {
        Outcome::None => {}
        Outcome::Fill {
            origin,
            username,
            password,
        } => tab.fill_credentials(origin, username, password),
        Outcome::FillGenerated { origin, password } => tab.fill_generated(origin, password),
        Outcome::Prompt(view) => {
            if active {
                shell.show_password_prompt(Some(view));
            }
        }
        Outcome::Dropdown(rect, items) => {
            if active {
                shell.show_autofill(id, rect, items);
            }
        }
        Outcome::HideDropdown => shell.hide_autofill(),
        Outcome::Kill(reason) => {
            tab.kill_renderer(&reason);
            shell.hide_autofill();
            shell.set_page(id, None);
            shell.set_tab_loading(id, false);
            shell.set_tab_title(id, "Aw, Snap!");
        }
    }
}

/// A password manager report from `tab`'s renderer.
pub(super) fn login_event(shell: &mut BrowserShell, tab: &mut Tab, event: LoginEvent) {
    // Private windows neither save nor fill passwords.
    if tab.partition().is_private() {
        return;
    }
    let lock = tab.renderer_lock();
    let committed = tab.url.clone();
    let id = tab.id;
    let outcome = match event {
        LoginEvent::FormsFound(url) => passwords::forms_found(lock.as_ref(), &committed, &url),
        LoginEvent::FieldFocused(url, field) => {
            passwords::field_focused(id, lock.as_ref(), &committed, &url, field)
        }
        LoginEvent::Submitted(url, username, password) => {
            passwords::submitted(id, lock.as_ref(), &committed, &url, &username, &password)
        }
    };
    apply_password_outcome(shell, tab, outcome);
}

impl App {
    /// Handles the shell commands of these features; `false` if `command`
    /// is not one of them.
    pub(super) fn feature_command(
        &mut self,
        event_loop: &ActiveEventLoop,
        command: &ShellCommand,
    ) -> bool {
        match command {
            ShellCommand::Download(cmd) => self.download_command(cmd),
            ShellCommand::Pdf { tab, action } => self.pdf_action(*tab, *action),
            ShellCommand::PasswordPrompt(answer) => {
                if let Some(state) = self.windows.get(self.current)
                    && let Some(id) = state
                        .shell
                        .tabs()
                        .get(state.shell.active_tab())
                        .map(|t| t.id)
                {
                    passwords::answer(id, *answer);
                }
            }
            ShellCommand::AutofillPick { tab, index } => {
                let Some(state) = self.windows.get_mut(self.current) else {
                    return true;
                };
                let shell = &mut state.shell;
                if let Some(t) = state.tabs.iter_mut().find(|t| t.id == *tab) {
                    let lock = t.renderer_lock();
                    let committed = t.url.clone();
                    let outcome = passwords::pick(*tab, *index, lock.as_ref(), &committed);
                    apply_password_outcome(shell, t, outcome);
                }
            }
            ShellCommand::Menu(cmd) => self.menu_command(event_loop, *cmd),
            ShellCommand::Bookmark(cmd) => self.bookmark_command(cmd),
            ShellCommand::PagePrompt(answer) => self.prompt_answered(answer),
            ShellCommand::PopupsBlockedClicked => self.popups_clicked(),
            ShellCommand::HardReload => {
                let Some(state) = self.windows.get_mut(self.current) else {
                    return true;
                };
                if let Some(id) = state
                    .shell
                    .tabs()
                    .get(state.shell.active_tab())
                    .map(|t| t.id)
                {
                    let scroll = state.shell.page_scroll(id).y;
                    if let Some(t) = state.tabs.iter_mut().find(|t| t.id == id) {
                        t.hard_reload(scroll);
                    }
                }
            }
            _ => return false,
        }
        true
    }

    fn download_command(&mut self, cmd: &DownloadCommand) {
        let m = crate::downloads::manager();
        let id = match cmd {
            DownloadCommand::Resume(id) | DownloadCommand::Retry(id) => Some(*id),
            _ => None,
        };
        // Private windows' downloads resume on the private service.
        let net = match id {
            Some(id) if crate::downloads::is_private_id(id) => crate::partition::private_net(),
            Some(_) => self.net(),
            None => None,
        };
        match cmd {
            DownloadCommand::Open(id) => m.open(*id),
            DownloadCommand::Keep(id) => m.keep(*id),
            DownloadCommand::Discard(id) => m.discard(*id),
            DownloadCommand::Cancel(id) => m.cancel(*id),
            DownloadCommand::Pause(id) => m.pause(*id),
            DownloadCommand::Resume(id) => {
                if let Some(net) = net {
                    m.resume(&net, *id);
                }
            }
            DownloadCommand::Retry(id) => {
                if let Some(net) = net {
                    m.retry(&net, *id);
                }
            }
            DownloadCommand::ShowAll => self.open_page("rustomium://downloads/"),
        }
    }

    fn menu_command(&mut self, event_loop: &ActiveEventLoop, cmd: MenuCommand) {
        match cmd {
            MenuCommand::NewTab => {
                if let Some(state) = self.windows.get_mut(self.current) {
                    state.shell.add_tab();
                }
                self.sync_tabs();
            }
            MenuCommand::NewWindow => {
                self.open_window(event_loop, super::NewWindow::default(), Vec::new());
            }
            MenuCommand::NewPrivateWindow => {
                let init = super::NewWindow {
                    partition: crate::partition::Partition::Private,
                    ..super::NewWindow::default()
                };
                self.open_window(event_loop, init, Vec::new());
            }
            MenuCommand::History => self.open_page("rustomium://history/"),
            MenuCommand::Downloads => self.open_page("rustomium://downloads/"),
            MenuCommand::Bookmarks => self.open_page("rustomium://bookmarks/"),
            MenuCommand::Passwords => self.open_page("rustomium://passwords/"),
            MenuCommand::Settings => self.open_page("rustomium://settings/"),
            MenuCommand::TaskManager => self.open_task_manager(),
            MenuCommand::DevTools => self.toggle_devtools(event_loop),
            MenuCommand::ToggleTracing => {
                if crate::tracing::recording() {
                    self.open_page("rustomium://tracing/stop");
                } else {
                    // No page: it would be part of the trace.
                    crate::tracing::start();
                    eprintln!("rustomium: tracing (Ctrl+Shift+Alt+T again stops and saves)");
                }
            }
            MenuCommand::SavePage => self.save_page(),
            MenuCommand::Print => {
                if let Some(state) = self.windows.get_mut(self.current)
                    && let Some(id) = state
                        .shell
                        .tabs()
                        .get(state.shell.active_tab())
                        .map(|t| t.id)
                {
                    super::print::request(id, None);
                }
                self.open_print_previews();
            }
        }
    }

    /// Opens an internal page: in the active tab if it shows the new tab
    /// page, else in a new tab after it (as other browsers do).
    pub(super) fn open_page(&mut self, url: &str) {
        let Some(state) = self.windows.get_mut(self.current) else {
            return;
        };
        let active = state.shell.active_tab();
        let current = state
            .shell
            .tabs()
            .get(active)
            .map(|t| (t.id, t.url.clone()));
        match current {
            Some((id, u)) if u.is_empty() || u == NEW_TAB_URL => {
                let scroll = state.shell.page_scroll(id).y;
                if let Some(t) = state.tabs.iter_mut().find(|t| t.id == id) {
                    t.navigate(url, NavAction::Push, scroll);
                }
                state.shell.set_tab_url(id, url);
            }
            _ => {
                state
                    .shell
                    .insert_tab(active + 1, TabInfo::with_url(url, url), true);
                self.sync_tabs();
            }
        }
    }

    /// Ctrl+S: downloads the active page.
    fn save_page(&mut self) {
        let Some(state) = self.windows.get(self.current) else {
            return;
        };
        let Some(url) = state
            .shell
            .tabs()
            .get(state.shell.active_tab())
            .map(|t| t.url.clone())
            .filter(|u| u.starts_with("http://") || u.starts_with("https://"))
        else {
            return;
        };
        let partition = self.current_partition();
        if let Some(net) = self.net_for(partition) {
            let id = crate::downloads::manager().start_in(partition, &net, &url, None, None);
            self.after_download_started(id);
        }
    }

    /// A page asked for a download.
    /// A PDF toolbar control of tab `tab`: viewer commands go to its
    /// renderer; Download fetches the tab's URL through the download
    /// manager (the existing download path).
    fn pdf_action(&mut self, tab: u64, action: PdfAction) {
        let Some(state) = self.windows.get_mut(self.current) else {
            return;
        };
        let Some(t) = state.tabs.iter_mut().find(|t| t.id == tab) else {
            return;
        };
        let command = match action {
            PdfAction::GoToPage(n) => PdfCommand::GoToPage(n),
            PdfAction::ZoomIn => PdfCommand::ZoomIn,
            PdfAction::ZoomOut => PdfCommand::ZoomOut,
            PdfAction::FitWidth => PdfCommand::FitWidth,
            PdfAction::Download => {
                let url = t.url.clone();
                self.page_download(&url, None, None, None);
                return;
            }
        };
        t.pdf_command(command);
    }

    pub(super) fn page_download(
        &mut self,
        url: &str,
        suggested_name: Option<String>,
        referrer: Option<String>,
        body: Option<Box<rustomium_renderer::protocol::DownloadBody>>,
    ) {
        let partition = self.current_partition();
        if let Some(body) = body {
            let id = crate::downloads::manager().save_answer(partition, url, *body, referrer);
            self.after_download_started(id);
        } else if let Some(net) = self.net_for(partition) {
            let id = crate::downloads::manager().start_in(
                partition,
                &net,
                url,
                suggested_name,
                referrer,
            );
            self.after_download_started(id);
        }
    }

    fn after_download_started(&mut self, id: i64) {
        // This window shows the new download (and opens its bubble).
        self.refresh_downloads(true);
        if crate::profile::ask_where_to_save() {
            self.open_page(&format!("rustomium://downloads/saveas?id={id}"));
        }
    }

    /// Shows the newest downloads in every window when they changed;
    /// `started_here`: the current window opens its bubble for a new one.
    pub(super) fn refresh_downloads(&mut self, started_here: bool) {
        let m = crate::downloads::manager();
        let version = m.version();
        if !started_here && SHOWN_VERSION.swap(version, Ordering::AcqRel) == version {
            return;
        }
        SHOWN_VERSION.store(version, Ordering::Release);
        let normal = crate::downloads::views(Partition::Normal, BUBBLE_ITEMS);
        // Private windows list their own downloads only (and only while
        // one is open).
        let private = if self.windows.iter().any(|w| w.partition.is_private()) {
            crate::downloads::views(Partition::Private, BUBBLE_ITEMS)
        } else {
            Vec::new()
        };
        let current = self.current;
        for (i, state) in self.windows.iter_mut().enumerate() {
            let views = if state.partition.is_private() {
                private.clone()
            } else {
                normal.clone()
            };
            state
                .shell
                .set_downloads_with(views, started_here && i == current);
            if state.shell.needs_redraw() {
                state.window.request_redraw();
            }
        }
    }
}
