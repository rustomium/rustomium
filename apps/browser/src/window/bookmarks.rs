//! Window glue for bookmarks: the star (adds the page and opens its
//! dialog), the dialog's Save and Remove, the bookmarks bar (opening,
//! middle click to a new tab, drag to reorder, Ctrl+Shift+B), and keeping
//! every window's bar and star up to date.
//!
//! Private windows use the normal profile's bookmarks (as Chrome does): a
//! bookmark added there is kept, but nothing else of the private session
//! is (no history, no title updates).

use rustomium_features::bookmarks::BAR;
use rustomium_ui::{BookmarkCommand, BrowserShell, TabInfo};

use super::App;
use crate::tab::NavAction;

/// The star (or Ctrl+D) on page `url`: bookmarks it in the last used
/// folder if it is not yet, and opens the dialog.
pub(super) fn star(shell: &mut BrowserShell, url: &str, title: &str) {
    let folder = crate::profile::bookmark_folder();
    let view = crate::profile::change_bookmarks(|b| {
        let (id, added) = b
            .bookmark_page(url, title, folder, crate::profile::now())
            .ok()?;
        crate::bookmarks::editor_view(b, id, added)
    })
    .flatten();
    shell.set_bookmarked(view.is_some());
    shell.show_bookmark_editor(view);
}

impl App {
    /// A bookmark command of the current window's shell.
    pub(super) fn bookmark_command(&mut self, cmd: &BookmarkCommand) {
        let now = crate::profile::now();
        match cmd {
            BookmarkCommand::Open { url, new_tab } => self.open_bookmark(url, *new_tab),
            BookmarkCommand::Save { id, title, folder } => {
                crate::profile::change_bookmarks(|b| {
                    let _ = b.update(*id, title, None, now);
                    if b.get(*id)
                        .ok()
                        .flatten()
                        .is_some_and(|n| n.parent != *folder)
                    {
                        let _ = b.move_to(*id, *folder, None, now);
                    }
                });
                crate::profile::set_bookmark_folder(*folder);
            }
            BookmarkCommand::Remove { id } => {
                crate::profile::change_bookmarks(|b| {
                    let _ = b.remove(*id, now);
                });
            }
            BookmarkCommand::Move { id, parent, index } => {
                crate::profile::change_bookmarks(|b| {
                    let _ = b.move_to(*id, *parent, Some(*index), now);
                });
            }
            BookmarkCommand::ToggleBar => {
                crate::profile::set_show_bookmarks_bar(!crate::profile::show_bookmarks_bar());
            }
        }
        self.refresh_bookmarks();
    }

    /// Opens a bookmark in the active tab, or in a new background tab
    /// after it.
    fn open_bookmark(&mut self, url: &str, new_tab: bool) {
        let Some(state) = self.windows.get_mut(self.current) else {
            return;
        };
        let active = state.shell.active_tab();
        if new_tab {
            state
                .shell
                .insert_tab(active + 1, TabInfo::with_url(url, url), false);
            self.sync_tabs();
            return;
        }
        let Some(id) = state.shell.tabs().get(active).map(|t| t.id) else {
            return;
        };
        let scroll = state.shell.page_scroll(id).y;
        if let Some(t) = state.tabs.iter_mut().find(|t| t.id == id) {
            t.navigate(url, NavAction::Push, scroll);
        }
        state.shell.set_tab_url(id, url);
    }

    /// Brings every window's bookmarks bar and star up to date when the
    /// bookmarks (or the bar's visibility) changed; resizes the pages of
    /// windows whose bar appeared or went away.
    pub(super) fn refresh_bookmarks(&mut self) {
        let version = crate::profile::bookmarks_version();
        if self.windows.iter().all(|w| w.bookmarks_shown == version) {
            return;
        }
        let show = crate::profile::show_bookmarks_bar();
        let items = crate::profile::with_bookmarks(crate::bookmarks::bar_items).unwrap_or_default();
        let mut resized = Vec::new();
        for (i, state) in self.windows.iter_mut().enumerate() {
            if state.bookmarks_shown == version {
                continue;
            }
            state.bookmarks_shown = version;
            let before = state.shell.bookmarks_bar_visible();
            state.shell.set_bookmarks_bar(show, BAR, items.clone());
            if state.shell.bookmarks_bar_visible() != before {
                resized.push(i);
            }
            let url = state
                .shell
                .tabs()
                .get(state.shell.active_tab())
                .map(|t| t.url.clone());
            state
                .shell
                .set_bookmarked(url.is_some_and(|u| crate::profile::is_bookmarked(&u)));
            state.window.request_redraw();
        }
        let current = self.current;
        for i in resized {
            self.current = i;
            self.sync_tabs();
        }
        self.current = current;
    }
}
