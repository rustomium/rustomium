//! Bookmarks in the shell (FEA-002): the bookmarks bar under the toolbar
//! (Ctrl+Shift+B shows or hides it; bookmarks that do not fit go to a »
//! menu; folders open dropdown menus; a middle click opens a bookmark in
//! a new tab; dragging a bookmark onto another one moves it there), and
//! the star's dialog (name, folder, Remove, Done).
//!
//! The application owns the bookmarks: it hands the bar's tree to
//! [`BrowserShell::set_bookmarks_bar`] and the dialog's contents to
//! [`BrowserShell::show_bookmark_editor`], and carries out the
//! [`BookmarkCommand`]s.

use rustomium_gfx::{CornerRadii, Insets, Point, Rect, Size};
use rustomium_text::FontWeight;

use super::overlays::{TextButton, focus_ring, hidden_bubble, set_height, set_visible};
use super::{BrowserShell, ShellCommand};
use crate::event::{CursorKind, InputEvent, Key, KeyEvent, NamedKey, PointerButton};
use crate::icons::{Icon, draw_icon};
use crate::impl_as_any;
use crate::theme::Theme;
use crate::tree::Ui;
use crate::widget::{
    Align, Justify, LayoutCx, Length, PaintCx, Semantics, Style, Widget, WidgetId,
};
use crate::widgets::{
    Button, ContextMenu, Label, MenuItem, MenuResponse, Panel, TextField, baseline_in,
};

/// Height of the bookmarks bar.
pub const BOOKMARKS_BAR_HEIGHT: f32 = 32.0;
/// Widest bookmark button.
const ITEM_MAX_WIDTH: f32 = 170.0;
const ITEM_GAP: f32 = 2.0;
const BAR_PADDING: f32 = 8.0;
const CHEVRON_WIDTH: f32 = 28.0;
const EDITOR_WIDTH: f32 = 340.0;
/// Pointer travel that turns a press on a bookmark into a drag.
const DRAG_SLOP: f32 = 5.0;

/// A bookmark or folder of the bar.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BookmarkItem {
    /// The bookmark's id.
    pub id: i64,
    /// Title (folder name).
    pub title: String,
    /// The address; `None` for a folder.
    pub url: Option<String>,
    /// A folder's contents.
    pub children: Vec<BookmarkItem>,
}

/// A folder the star's dialog can save to.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BookmarkFolder {
    /// Its id.
    pub id: i64,
    /// Its name.
    pub title: String,
    /// Nesting depth (top folders: 0).
    pub depth: usize,
}

/// The star's dialog.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BookmarkEditorView {
    /// The bookmark.
    pub id: i64,
    /// Its name.
    pub title: String,
    /// The folder it is in.
    pub folder: i64,
    /// The folders it can go to.
    pub folders: Vec<BookmarkFolder>,
    /// It was just added ("Bookmark added") rather than already there
    /// ("Edit bookmark").
    pub added: bool,
}

/// What the user did with bookmarks.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BookmarkCommand {
    /// Open a bookmark in the active tab or a new background tab.
    Open {
        /// The address.
        url: String,
        /// In a new tab (middle click).
        new_tab: bool,
    },
    /// The star's dialog closed: keep the bookmark with this name in this
    /// folder.
    Save {
        /// The bookmark.
        id: i64,
        /// Its name.
        title: String,
        /// Its folder.
        folder: i64,
    },
    /// The star's dialog's Remove.
    Remove {
        /// The bookmark.
        id: i64,
    },
    /// A bookmark of the bar was dragged to another place in it: move it
    /// into folder `parent` at `index` (counted without the moved one).
    Move {
        /// The bookmark.
        id: i64,
        /// The folder (the bar's id: [`BrowserShell::set_bookmarks_bar`]).
        parent: i64,
        /// Its new index.
        index: usize,
    },
    /// Ctrl+Shift+B: show or hide the bookmarks bar.
    ToggleBar,
}

/// A button of the bar: an icon and the title.
#[derive(Debug)]
struct BarItem {
    title: String,
    folder: bool,
    /// The drop target of a drag (a line at its left edge).
    drop_before: bool,
}

fn item_width(ui: &mut Ui, title: &str) -> f32 {
    let style = ui.theme().text_style(12.5, FontWeight::NORMAL);
    let text = ui.fonts().shape(title, &style).width;
    (text + 16.0 + 6.0 + 18.0)
        .clamp(30.0, ITEM_MAX_WIDTH)
        .ceil()
}

impl Widget for BarItem {
    fn measure(&mut self, cx: &mut LayoutCx<'_>) -> Size {
        let style = cx.theme.text_style(12.5, FontWeight::NORMAL);
        let text = cx.fonts.shape(&self.title, &style).width;
        Size::new(
            (text + 16.0 + 6.0 + 18.0)
                .clamp(30.0, ITEM_MAX_WIDTH)
                .ceil(),
            26.0,
        )
    }

    fn paint(&mut self, cx: &mut PaintCx<'_>) {
        let p = &cx.theme.palette;
        let r = cx.rect;
        if cx.state.pressed {
            cx.list.fill_rounded_rect(r, 6.0, p.pressed_overlay);
        } else if cx.state.hot {
            cx.list.fill_rounded_rect(r, 6.0, p.hover_overlay);
        }
        let c = r.center();
        let icon = Rect::new(r.x0 + 8.0, c.y - 8.0, r.x0 + 24.0, c.y + 8.0);
        draw_icon(
            cx.list,
            if self.folder {
                Icon::Folder
            } else {
                Icon::Globe
            },
            icon,
            p.icon,
        );
        let style = cx.theme.text_style(12.5, FontWeight::NORMAL);
        let x = icon.x1 + 6.0;
        let shaped = cx
            .fonts
            .shape_truncated(&self.title, &style, (r.x1 - 8.0 - x).max(0.0));
        cx.list
            .text(&shaped, Point::new(x, baseline_in(r, &shaped)), p.text);
        if self.drop_before {
            cx.list
                .fill_rect(Rect::new(r.x0 - 2.0, r.y0, r.x0, r.y1), p.accent);
        }
        if cx.state.focus_visible {
            focus_ring(cx, r, 6.0);
        }
    }

    fn interactive(&self) -> bool {
        true
    }

    fn focusable(&self) -> bool {
        true
    }

    fn focus_on_click(&self) -> bool {
        false
    }

    fn semantics(&self) -> Option<Semantics> {
        let mut s = Semantics::new(accesskit::Role::Button).label(self.title.clone());
        s.has_popup = self.folder;
        Some(s)
    }

    fn cursor(&self) -> CursorKind {
        CursorKind::Pointer
    }

    impl_as_any!();
}

/// The dialog's folder picker: the folder's name and a chevron.
#[derive(Debug)]
struct PickerButton {
    text: String,
}

impl Widget for PickerButton {
    fn paint(&mut self, cx: &mut PaintCx<'_>) {
        let p = &cx.theme.palette;
        let r = cx.rect;
        cx.list.uniform_border(
            r.inflate(-0.5, -0.5),
            CornerRadii::uniform(6.0),
            1.0,
            p.divider,
        );
        if cx.state.hot || cx.state.pressed {
            cx.list.fill_rounded_rect(r, 6.0, p.hover_overlay);
        }
        let style = cx.theme.text_style(13.0, FontWeight::NORMAL);
        let shaped = cx
            .fonts
            .shape_truncated(&self.text, &style, (r.width() - 40.0).max(0.0));
        cx.list.text(
            &shaped,
            Point::new(r.x0 + 10.0, baseline_in(r, &shaped)),
            p.text,
        );
        let c = r.center();
        draw_icon(
            cx.list,
            Icon::ChevronDown,
            Rect::new(r.x1 - 26.0, c.y - 8.0, r.x1 - 10.0, c.y + 8.0),
            p.icon,
        );
        if cx.state.focus_visible {
            focus_ring(cx, r, 6.0);
        }
    }

    fn interactive(&self) -> bool {
        true
    }

    fn focusable(&self) -> bool {
        true
    }

    fn focus_on_click(&self) -> bool {
        false
    }

    fn semantics(&self) -> Option<Semantics> {
        let mut s = Semantics::new(accesskit::Role::ComboBox).label("Folder");
        s.value = Some(self.text.clone());
        s.has_popup = true;
        Some(s)
    }

    fn cursor(&self) -> CursorKind {
        CursorKind::Pointer
    }

    impl_as_any!();
}

/// What an entry of the bookmarks menu does.
#[derive(Clone, Debug)]
enum MenuTarget {
    /// Opens a bookmark.
    Open(String),
    /// Shows a folder's contents (in the same menu).
    Folder(Vec<BookmarkItem>),
    /// Picks a folder in the star's dialog.
    Pick(i64),
    /// Nothing (the "(empty)" entry).
    None,
}

/// The star's dialog's widgets.
#[derive(Debug)]
struct Editor {
    view: BookmarkEditorView,
    folder: i64,
    name: WidgetId,
    picker: WidgetId,
    remove: WidgetId,
    done: WidgetId,
    close: WidgetId,
}

/// Widgets and state of the bookmarks UI.
#[derive(Debug)]
pub(super) struct BookmarksUi {
    bar: WidgetId,
    chevron: WidgetId,
    empty: WidgetId,
    buttons: Vec<WidgetId>,
    items: Vec<BookmarkItem>,
    /// The bar's folder id.
    bar_id: i64,
    /// Shown (as the application asked).
    shown: bool,
    /// The first item that does not fit (`items.len()`: all fit).
    hidden_from: usize,
    /// (window width, generation) the overflow was computed for.
    fitted: Option<(u32, u64)>,
    generation: u64,
    menu: ContextMenu,
    menu_targets: Vec<MenuTarget>,
    /// The menu was opened from the keyboard (submenus too).
    menu_keyboard: bool,
    /// Where the menu opened (folders open in place).
    menu_at: Point,
    editor_bubble: WidgetId,
    editor: Option<Editor>,
    /// A press on a bar item (index, where) that may become a drag.
    press: Option<(usize, Point)>,
    /// The drop target while dragging.
    drop: Option<usize>,
}

impl BookmarksUi {
    /// Adds the (hidden) bar to `root`; call between the toolbar and the
    /// divider.
    pub(super) fn add_bar(ui: &mut Ui, root: WidgetId) -> WidgetId {
        let bar = ui.add(
            root,
            Panel::filled(|t| t.palette.toolbar),
            Style::row()
                .height(Length::Fixed(BOOKMARKS_BAR_HEIGHT))
                .padding(Insets::new(0.0, BAR_PADDING, 2.0, BAR_PADDING))
                .gap(ITEM_GAP)
                .align(Align::Center),
        );
        if let Some(s) = ui.style_mut(bar) {
            s.visible = false;
            s.clip = true;
        }
        ui.set_semantics(
            bar,
            Some(Semantics::new(accesskit::Role::Toolbar).label("Bookmarks")),
        );
        bar
    }

    pub(super) fn new(ui: &mut Ui, bar: WidgetId, content: WidgetId) -> Self {
        let empty = ui.add(
            bar,
            Label::new(
                "For quick access, put your bookmarks here: click the star in the address bar.",
            )
            .size(12.5)
            .color(|t: &Theme| t.palette.text_secondary),
            Style::default()
                .width(Length::Flex(1.0))
                .height(Length::Fixed(24.0))
                .margin(Insets::new(0.0, 0.0, 0.0, 6.0)),
        );
        let chevron = ui.add(
            bar,
            Button::new(Icon::MoreChevrons).icon_size(16.0),
            Style::fixed(CHEVRON_WIDTH, 26.0),
        );
        if let Some(s) = ui.style_mut(chevron) {
            s.visible = false;
        }
        ui.set_semantics(
            chevron,
            Some({
                let mut s = Semantics::new(accesskit::Role::Button).label("More bookmarks");
                s.has_popup = true;
                s
            }),
        );
        let menu = ContextMenu::new(ui, content, "Bookmarks");
        let a = ui.add(
            content,
            Panel::new(),
            Style::fixed(0.0, 0.0)
                .align(Align::Start)
                .align_self(Align::Start),
        );
        let editor_bubble = hidden_bubble(ui, a, EDITOR_WIDTH);
        Self {
            bar,
            chevron,
            empty,
            buttons: Vec::new(),
            items: Vec::new(),
            bar_id: 0,
            shown: false,
            hidden_from: 0,
            fitted: None,
            generation: 0,
            menu,
            menu_targets: Vec::new(),
            menu_keyboard: false,
            menu_at: Point::new(0.0, 0.0),
            editor_bubble,
            editor: None,
            press: None,
            drop: None,
        }
    }

    pub(super) fn editor_bubble(&self) -> WidgetId {
        self.editor_bubble
    }

    pub(super) fn menu_surface(&self) -> WidgetId {
        self.menu.surface()
    }
}

fn menu_entries(items: &[BookmarkItem]) -> (Vec<MenuItem>, Vec<MenuTarget>) {
    if items.is_empty() {
        return (
            vec![MenuItem::new("(empty)").enabled(false)],
            vec![MenuTarget::None],
        );
    }
    items
        .iter()
        .map(|i| {
            let title = if i.title.is_empty() {
                i.url.clone().unwrap_or_default()
            } else {
                i.title.clone()
            };
            match &i.url {
                Some(url) => (MenuItem::new(title), MenuTarget::Open(url.clone())),
                None => (
                    MenuItem::new(title).shortcut("›"),
                    MenuTarget::Folder(i.children.clone()),
                ),
            }
        })
        .unzip()
}

impl BrowserShell {
    /// Shows (`visible`) or hides the bookmarks bar with the bar folder's
    /// (`bar_id`) contents.
    pub fn set_bookmarks_bar(&mut self, visible: bool, bar_id: i64, items: Vec<BookmarkItem>) {
        let visible = visible && !self.panel;
        let b = &mut self.bookmarks;
        b.bar_id = bar_id;
        if items != b.items {
            for id in std::mem::take(&mut b.buttons) {
                self.ui.remove(id);
            }
            let index = self
                .ui
                .children(b.bar)
                .iter()
                .position(|&c| c == b.empty)
                .unwrap_or(0);
            for (i, item) in items.iter().enumerate() {
                let button = self.ui.insert(
                    b.bar,
                    index + i,
                    BarItem {
                        title: if item.title.is_empty() {
                            item.url.clone().unwrap_or_default()
                        } else {
                            item.title.clone()
                        },
                        folder: item.url.is_none(),
                        drop_before: false,
                    },
                    Style::default().height(Length::Fixed(26.0)),
                );
                b.buttons.push(button);
            }
            b.items = items;
            b.generation += 1;
            b.fitted = None;
            b.press = None;
            b.drop = None;
            if self.bookmarks.menu.is_open() {
                self.bookmarks.menu.close(&mut self.ui);
            }
        }
        let b = &mut self.bookmarks;
        set_visible(&mut self.ui, b.empty, b.items.is_empty());
        if b.shown != visible {
            b.shown = visible;
            set_visible(&mut self.ui, b.bar, visible);
        }
        self.ui.invalidate();
    }

    /// Whether the bookmarks bar is shown.
    pub fn bookmarks_bar_visible(&self) -> bool {
        self.bookmarks.shown
    }

    /// The bar's bookmark buttons in order, and whether each is shown (the
    /// others are in the » menu) (tests).
    pub fn bookmark_bar_buttons(&mut self) -> Vec<(WidgetId, bool)> {
        self.fit_bookmarks_bar();
        let b = &self.bookmarks;
        b.buttons
            .iter()
            .enumerate()
            .map(|(i, &w)| (w, i < b.hidden_from))
            .collect()
    }

    /// The bar's » button (tests).
    pub fn bookmark_overflow_button(&self) -> WidgetId {
        self.bookmarks.chevron
    }

    /// Whether the bookmarks menu (a folder, », the folder picker) is open.
    pub fn bookmark_menu_open(&self) -> bool {
        self.bookmarks.menu.is_open()
    }

    /// The bookmarks menu's entries and row widgets (tests).
    pub fn bookmark_menu_entries(&self) -> Vec<(String, WidgetId)> {
        let m = &self.bookmarks.menu;
        m.items()
            .iter()
            .zip(m.rows())
            .map(|(i, &r)| (i.label.clone(), r))
            .collect()
    }

    /// Whether the star's dialog is open.
    pub fn bookmark_editor_open(&self) -> bool {
        self.bookmarks.editor.is_some()
    }

    /// The star's dialog's (name field, folder picker, Remove, Done)
    /// (tests).
    pub fn bookmark_editor_widgets(&self) -> Option<(WidgetId, WidgetId, WidgetId, WidgetId)> {
        let e = self.bookmarks.editor.as_ref()?;
        Some((e.name, e.picker, e.remove, e.done))
    }

    /// Hides the bar items that do not fit and shows the » button for
    /// them (before painting).
    pub(super) fn fit_bookmarks_bar(&mut self) {
        let width = self.ui.size().width;
        let key = (width.round() as u32, self.bookmarks.generation);
        if !self.bookmarks.shown || self.bookmarks.fitted == Some(key) {
            return;
        }
        let widths: Vec<f32> = self
            .bookmarks
            .items
            .iter()
            .map(|i| {
                let t = if i.title.is_empty() {
                    i.url.as_deref().unwrap_or("")
                } else {
                    &i.title
                };
                item_width(&mut self.ui, t)
            })
            .collect();
        let room = width - 2.0 * BAR_PADDING;
        let total: f32 = widths.iter().map(|w| w + ITEM_GAP).sum();
        let hidden_from = if total <= room {
            widths.len()
        } else {
            let room = room - CHEVRON_WIDTH - ITEM_GAP;
            let mut used = 0.0;
            widths
                .iter()
                .position(|w| {
                    used += w + ITEM_GAP;
                    used > room
                })
                .unwrap_or(widths.len())
        };
        let b = &mut self.bookmarks;
        b.hidden_from = hidden_from;
        b.fitted = Some(key);
        for (i, &w) in b.buttons.iter().enumerate() {
            set_visible(&mut self.ui, w, i < hidden_from);
            if let Some(s) = self.ui.style_mut(w) {
                s.width = Length::Fixed(widths[i]);
            }
        }
        let overflow = hidden_from < b.items.len();
        set_visible(&mut self.ui, b.chevron, overflow);
        self.ui.invalidate();
    }

    fn open_bookmark_menu(
        &mut self,
        entries: (Vec<MenuItem>, Vec<MenuTarget>),
        at: Point,
        keyboard: bool,
    ) {
        let (items, targets) = entries;
        self.close_popups();
        self.bookmarks.menu_targets = targets;
        self.bookmarks.menu_at = at;
        self.bookmarks.menu_keyboard = keyboard;
        self.bookmarks.menu.set_middle_click(true);
        self.bookmarks.menu.open(&mut self.ui, items, at, keyboard);
        self.ui.request_redraw();
    }

    fn below(&mut self, id: WidgetId) -> Point {
        let r = self.ui.rect(id);
        Point::new(r.x0, r.y1 + 2.0)
    }

    /// A click on a bookmarks widget; `true` if it was one.
    pub(super) fn bookmark_click(&mut self, source: WidgetId) -> bool {
        let keyboard = self.ui.focus_visible();
        if let Some(i) = self.bookmarks.buttons.iter().position(|&b| b == source) {
            let item = self.bookmarks.items[i].clone();
            match item.url {
                Some(url) => {
                    self.commands
                        .push(ShellCommand::Bookmark(BookmarkCommand::Open {
                            url,
                            new_tab: false,
                        }));
                }
                None => {
                    let at = self.below(source);
                    self.open_bookmark_menu(menu_entries(&item.children), at, keyboard);
                }
            }
            return true;
        }
        if source == self.bookmarks.chevron {
            let hidden = self.bookmarks.items
                [self.bookmarks.hidden_from.min(self.bookmarks.items.len())..]
                .to_vec();
            let r = self.ui.rect(source);
            let at = Point::new(r.x1 - 200.0, r.y1 + 2.0);
            self.open_bookmark_menu(menu_entries(&hidden), at, keyboard);
            return true;
        }
        let Some(e) = self.bookmarks.editor.as_ref() else {
            return false;
        };
        if source == e.picker {
            let folder = e.folder;
            let (items, targets) = e
                .view
                .folders
                .iter()
                .map(|f| {
                    let item = MenuItem::new(format!("{}{}", "    ".repeat(f.depth), f.title));
                    let item = if f.id == folder {
                        item.shortcut("•")
                    } else {
                        item
                    };
                    (item, MenuTarget::Pick(f.id))
                })
                .unzip();
            let at = self.below(source);
            // Not `open_bookmark_menu`: the dialog stays open.
            self.bookmarks.menu_targets = targets;
            self.bookmarks.menu_at = at;
            self.bookmarks.menu_keyboard = keyboard;
            self.bookmarks.menu.set_middle_click(false);
            self.bookmarks.menu.open(&mut self.ui, items, at, keyboard);
            return true;
        }
        if source == e.remove {
            let id = e.view.id;
            self.close_bookmark_editor(false);
            self.commands
                .push(ShellCommand::Bookmark(BookmarkCommand::Remove { id }));
            return true;
        }
        if source == e.done || source == e.close {
            self.close_bookmark_editor(true);
            return true;
        }
        false
    }

    /// A middle click on a bookmark of the bar: open it in a new tab.
    pub(super) fn bookmark_middle_click(&mut self, source: WidgetId) -> bool {
        let Some(i) = self.bookmarks.buttons.iter().position(|&b| b == source) else {
            return false;
        };
        if let Some(url) = self.bookmarks.items[i].url.clone() {
            self.commands
                .push(ShellCommand::Bookmark(BookmarkCommand::Open {
                    url,
                    new_tab: true,
                }));
        }
        true
    }

    /// Enter in the dialog's name field: Done.
    pub(super) fn bookmark_submit(&mut self, source: WidgetId) -> bool {
        if self
            .bookmarks
            .editor
            .as_ref()
            .is_some_and(|e| e.name == source)
        {
            self.close_bookmark_editor(true);
            return true;
        }
        false
    }

    fn menu_chosen(&mut self, index: usize, middle: bool) {
        let Some(target) = self.bookmarks.menu_targets.get(index).cloned() else {
            return;
        };
        match target {
            MenuTarget::Open(url) => {
                self.commands
                    .push(ShellCommand::Bookmark(BookmarkCommand::Open {
                        url,
                        new_tab: middle,
                    }))
            }
            MenuTarget::Folder(children) => {
                let at = self.bookmarks.menu_at;
                let keyboard = self.bookmarks.menu_keyboard;
                self.open_bookmark_menu(menu_entries(&children), at, keyboard);
            }
            MenuTarget::Pick(folder) => {
                if let Some(e) = self.bookmarks.editor.as_mut() {
                    e.folder = folder;
                    let name = e
                        .view
                        .folders
                        .iter()
                        .find(|f| f.id == folder)
                        .map(|f| f.title.clone())
                        .unwrap_or_default();
                    let picker = e.picker;
                    if let Some(p) = self.ui.widget_mut::<PickerButton>(picker) {
                        p.text = name;
                    }
                    self.ui.request_redraw();
                }
            }
            MenuTarget::None => {}
        }
    }

    /// Input while the bookmarks menu is open, and drags on the bar;
    /// `true` if used.
    pub(super) fn bookmark_input(&mut self, event: &InputEvent) -> bool {
        if self.bookmarks.menu.is_open() {
            let r = match event {
                InputEvent::Key(key) => self.bookmarks.menu.key(&mut self.ui, key),
                InputEvent::Text(_) => return true,
                _ => self.bookmarks.menu.pointer(&mut self.ui, event),
            };
            match r {
                MenuResponse::Activated(i) => {
                    let middle = self.bookmarks.menu.activated_by_middle();
                    self.menu_chosen(i, middle);
                    return true;
                }
                MenuResponse::Handled | MenuResponse::Closed => return true,
                MenuResponse::Ignored => {}
            }
        }
        self.bookmark_drag(event)
    }

    /// Drag to reorder the bar: a press on a bookmark, a release on
    /// another one (it goes before it, or after it past its middle).
    fn bookmark_drag(&mut self, event: &InputEvent) -> bool {
        match event {
            InputEvent::PointerDown {
                pos,
                button: PointerButton::Primary,
            } => {
                let hit = self.ui.hit_test(*pos);
                self.bookmarks.press = hit.and_then(|h| {
                    self.bookmarks
                        .buttons
                        .iter()
                        .position(|&b| b == h)
                        .map(|i| (i, *pos))
                });
                false
            }
            InputEvent::PointerMove(pos) => {
                let Some((from, start)) = self.bookmarks.press else {
                    return false;
                };
                if (pos.x - start.x).abs() < DRAG_SLOP && (pos.y - start.y).abs() < DRAG_SLOP {
                    return false;
                }
                let target = self
                    .bookmark_drop_index(*pos)
                    .filter(|&t| t != from && t != from + 1);
                self.set_bookmark_drop(target);
                false
            }
            InputEvent::PointerUp {
                pos,
                button: PointerButton::Primary,
            } => {
                let Some((from, start)) = self.bookmarks.press.take() else {
                    return false;
                };
                self.set_bookmark_drop(None);
                let moved =
                    (pos.x - start.x).abs() >= DRAG_SLOP || (pos.y - start.y).abs() >= DRAG_SLOP;
                if !moved {
                    return false;
                }
                let Some(to) = self.bookmark_drop_index(*pos) else {
                    return false;
                };
                if to == from || to == from + 1 {
                    return false;
                }
                let index = if to > from { to - 1 } else { to };
                let id = self.bookmarks.items[from].id;
                let parent = self.bookmarks.bar_id;
                self.ui.cancel_press();
                self.commands
                    .push(ShellCommand::Bookmark(BookmarkCommand::Move {
                        id,
                        parent,
                        index,
                    }));
                self.ui.request_redraw();
                true
            }
            _ => false,
        }
    }

    /// Where a drop at `pos` puts the dragged bookmark: before item `i`
    /// (`len`: at the end of the shown ones).
    fn bookmark_drop_index(&mut self, pos: Point) -> Option<usize> {
        let bar = self.ui.rect(self.bookmarks.bar);
        if !bar.contains(pos) {
            return None;
        }
        let shown = self.bookmarks.hidden_from.min(self.bookmarks.buttons.len());
        for i in 0..shown {
            let r = self.ui.rect(self.bookmarks.buttons[i]);
            if pos.x < r.center().x {
                return Some(i);
            }
        }
        Some(shown)
    }

    fn set_bookmark_drop(&mut self, target: Option<usize>) {
        if self.bookmarks.drop == target {
            return;
        }
        self.bookmarks.drop = target;
        for (i, &w) in self.bookmarks.buttons.iter().enumerate() {
            if let Some(b) = self.ui.widget_mut::<BarItem>(w) {
                b.drop_before = target == Some(i);
            }
        }
        self.ui.request_redraw();
    }

    /// Shows the star's dialog under the star (`None`: closes it without
    /// saving).
    pub fn show_bookmark_editor(&mut self, view: Option<BookmarkEditorView>) {
        let bubble = self.bookmarks.editor_bubble;
        self.ui.clear_children(bubble);
        if self.bookmarks.menu.is_open() {
            self.bookmarks.menu.close(&mut self.ui);
        }
        let Some(view) = view else {
            self.bookmarks.editor = None;
            set_visible(&mut self.ui, bubble, false);
            self.ui.request_redraw();
            return;
        };
        self.close_popups();
        let ui = &mut self.ui;
        let header = ui.add(
            bubble,
            Panel::new(),
            Style::row()
                .height(Length::Fixed(36.0))
                .padding(Insets::new(0.0, 8.0, 0.0, 16.0))
                .gap(10.0),
        );
        let title = if view.added {
            "Bookmark added"
        } else {
            "Edit bookmark"
        };
        ui.add(
            header,
            Label::new(title).size(15.0).weight(FontWeight::MEDIUM),
            Style::default()
                .width(Length::Flex(1.0))
                .height(Length::Flex(1.0)),
        );
        let close = ui.add(
            header,
            Button::new(Icon::Close).icon_size(16.0),
            Style::fixed(28.0, 28.0),
        );
        ui.set_semantics(
            close,
            Some(Semantics::new(accesskit::Role::Button).label("Close")),
        );
        let row = |ui: &mut Ui, name: &str| {
            let row = ui.add(
                bubble,
                Panel::new(),
                Style::row()
                    .height(Length::Fixed(40.0))
                    .padding(Insets::new(0.0, 16.0, 0.0, 16.0))
                    .gap(10.0),
            );
            ui.add(
                row,
                Label::new(name)
                    .size(13.0)
                    .color(|t: &Theme| t.palette.text_secondary),
                Style::default()
                    .width(Length::Fixed(56.0))
                    .height(Length::Flex(1.0)),
            );
            row
        };
        let name_row = row(ui, "Name");
        let mut field = TextField::new();
        field.set_text(view.title.clone());
        field.select_all();
        let name = ui.add(
            name_row,
            field,
            Style::default()
                .width(Length::Flex(1.0))
                .height(Length::Fixed(32.0)),
        );
        let folder_row = row(ui, "Folder");
        let folder_name = view
            .folders
            .iter()
            .find(|f| f.id == view.folder)
            .map(|f| f.title.clone())
            .unwrap_or_default();
        let picker = ui.add(
            folder_row,
            PickerButton { text: folder_name },
            Style::default()
                .width(Length::Flex(1.0))
                .height(Length::Fixed(32.0)),
        );
        let buttons = ui.add(
            bubble,
            Panel::new(),
            Style::row()
                .height(Length::Fixed(46.0))
                .padding(Insets::new(8.0, 16.0, 4.0, 16.0))
                .gap(8.0)
                .justify(Justify::End),
        );
        let remove = ui.add(
            buttons,
            TextButton::new("Remove", false),
            Style::default().height(Length::Fixed(30.0)),
        );
        let done = ui.add(
            buttons,
            TextButton::new("Done", true),
            Style::default().height(Length::Fixed(30.0)),
        );
        set_height(ui, bubble, 36.0 + 2.0 * 40.0 + 46.0 + 16.0);
        set_visible(ui, bubble, true);
        ui.set_semantics(
            bubble,
            Some(Semantics::new(accesskit::Role::Dialog).label(title)),
        );
        ui.focus(name);
        self.bookmarks.editor = Some(Editor {
            folder: view.folder,
            view,
            name,
            picker,
            remove,
            done,
            close,
        });
        self.ui.invalidate();
    }

    /// Closes the star's dialog, saving its name and folder (`save`).
    pub(super) fn close_bookmark_editor(&mut self, save: bool) {
        let Some(e) = self.bookmarks.editor.take() else {
            return;
        };
        if save {
            let title = self
                .ui
                .widget::<TextField>(e.name)
                .map(|f| f.text().to_owned())
                .unwrap_or_default();
            self.commands
                .push(ShellCommand::Bookmark(BookmarkCommand::Save {
                    id: e.view.id,
                    title,
                    folder: e.folder,
                }));
        }
        if self.bookmarks.menu.is_open() {
            self.bookmarks.menu.close(&mut self.ui);
        }
        let had_focus = self
            .ui
            .focused()
            .is_some_and(|f| self.ui.is_ancestor_or_self(self.bookmarks.editor_bubble, f));
        if had_focus {
            self.ui.blur();
        }
        self.ui.clear_children(self.bookmarks.editor_bubble);
        set_visible(&mut self.ui, self.bookmarks.editor_bubble, false);
        self.ui.request_redraw();
    }

    /// Escape closes the dialog (keeping the bookmark and its name).
    pub(super) fn bookmark_key(&mut self, key: &KeyEvent) -> bool {
        if key.key == Key::Named(NamedKey::Escape) && self.bookmarks.editor.is_some() {
            self.close_bookmark_editor(true);
            return true;
        }
        false
    }

    /// A press outside the dialog (and its folder menu) closes it.
    pub(super) fn bookmark_pointer_down(&mut self, event: &InputEvent) {
        let InputEvent::PointerDown { pos, .. } = event else {
            return;
        };
        if self.bookmarks.editor.is_none() {
            return;
        }
        let hit = self.ui.hit_test(*pos);
        let bubble = self.bookmarks.editor_bubble;
        // The star toggles the dialog itself (on its click).
        let on_omnibox = self.ui.rect(self.omnibox).contains(*pos);
        let inside = on_omnibox || hit.is_some_and(|h| self.ui.is_ancestor_or_self(bubble, h));
        if !inside {
            self.close_bookmark_editor(true);
        }
    }

    /// Places the dialog under the star and the menu in the window.
    pub(super) fn position_bookmarks(&mut self) {
        self.fit_bookmarks_bar();
        self.bookmarks.menu.position(&mut self.ui);
        if self.bookmarks.editor.is_none() {
            return;
        }
        let content = self.ui.rect(self.content);
        let omnibox = self.ui.rect(self.omnibox);
        let id = self.bookmarks.editor_bubble;
        let max_x = (content.width() - EDITOR_WIDTH - 4.0).max(4.0);
        let x = (omnibox.x1 - EDITOR_WIDTH - content.x0).clamp(4.0, max_x);
        let offset = rustomium_gfx::Vec2::new(x, 4.0);
        if let Some(s) = self.ui.style_mut(id)
            && s.offset != offset
        {
            s.offset = offset;
            self.ui.invalidate();
        }
    }
}
