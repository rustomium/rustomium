//! The context menu of the browser's text fields (the omnibox, the find
//! bar, prompt fields): Undo, Cut, Copy, Paste, Paste and go (omnibox),
//! Delete, Select all. Opened with a right click on a field, Shift+F10 or
//! the context menu key; entries that cannot apply are disabled.

use rustomium_gfx::Point;

use super::BrowserShell;
use crate::clipboard::sanitize_single_line;
use crate::event::{InputEvent, Key, KeyEvent, NamedKey, PointerButton};
use crate::widget::{WidgetEvent, WidgetId};
use crate::widgets::{ContextMenu, EditCommand, MenuItem, MenuResponse, TextField};

/// What an entry of the field menu does.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FieldMenuAction {
    /// An editing command on the field.
    Edit(EditCommand),
    /// Replace the omnibox text with the clipboard text and go there.
    PasteAndGo,
}

/// The menu and the field it edits.
#[derive(Debug)]
pub(super) struct FieldMenu {
    pub(super) menu: ContextMenu,
    field: Option<WidgetId>,
    actions: Vec<FieldMenuAction>,
}

impl FieldMenu {
    pub(super) fn new(menu: ContextMenu) -> Self {
        Self {
            menu,
            field: None,
            actions: Vec::new(),
        }
    }
}

fn shortcut(key: char) -> String {
    if cfg!(target_os = "macos") {
        format!("\u{2318}{}", key.to_ascii_uppercase())
    } else {
        format!("Ctrl+{}", key.to_ascii_uppercase())
    }
}

impl BrowserShell {
    /// The text fields' context menu (tests, accessibility).
    pub fn field_menu(&self) -> &ContextMenu {
        &self.field_menu.menu
    }

    /// The actions of the open field menu's entries, in order.
    pub fn field_menu_actions(&self) -> &[FieldMenuAction] {
        &self.field_menu.actions
    }

    /// Opens the context menu of text field `field` at `at` (window
    /// coordinates). The field takes the focus if it does not have it.
    pub fn open_field_menu(&mut self, field: WidgetId, at: Point, keyboard: bool) {
        if self.ui.widget::<TextField>(field).is_none() {
            return;
        }
        self.close_popups();
        if self.ui.focused() != Some(field) {
            self.ui.focus(field);
        }
        let clip = self
            .ui
            .clipboard()
            .read_text()
            .map(|t| sanitize_single_line(&t))
            .filter(|t| !t.is_empty());
        let has_clip = clip.is_some();
        let Some(f) = self.ui.widget::<TextField>(field) else {
            return;
        };
        let mut items = Vec::new();
        let mut actions = Vec::new();
        let mut add = |item: MenuItem, action: FieldMenuAction| {
            items.push(item);
            actions.push(action);
        };
        use EditCommand as E;
        use FieldMenuAction::Edit;
        add(
            MenuItem::new("Undo")
                .shortcut(shortcut('z'))
                .enabled(f.can(E::Undo, has_clip)),
            Edit(E::Undo),
        );
        add(
            MenuItem::new("Cut")
                .shortcut(shortcut('x'))
                .enabled(f.can(E::Cut, has_clip))
                .separator(),
            Edit(E::Cut),
        );
        add(
            MenuItem::new("Copy")
                .shortcut(shortcut('c'))
                .enabled(f.can(E::Copy, has_clip)),
            Edit(E::Copy),
        );
        add(
            MenuItem::new("Paste")
                .shortcut(shortcut('v'))
                .enabled(f.can(E::Paste, has_clip)),
            Edit(E::Paste),
        );
        if field == self.omnibox {
            add(
                MenuItem::new("Paste and go").enabled(has_clip),
                FieldMenuAction::PasteAndGo,
            );
        }
        add(
            MenuItem::new("Delete").enabled(f.can(E::Delete, has_clip)),
            Edit(E::Delete),
        );
        add(
            MenuItem::new("Select all")
                .shortcut(shortcut('a'))
                .enabled(f.can(E::SelectAll, has_clip))
                .separator(),
            Edit(E::SelectAll),
        );
        self.field_menu.field = Some(field);
        self.field_menu.actions = actions;
        self.field_menu.menu.open(&mut self.ui, items, at, keyboard);
        self.ui.request_redraw();
    }

    /// Closes the field menu.
    pub fn close_field_menu(&mut self) {
        self.field_menu.menu.close(&mut self.ui);
        self.field_menu.field = None;
    }

    /// Runs entry `index` of the field menu (it has closed).
    fn run_field_menu(&mut self, index: usize) {
        let field = self.field_menu.field.take();
        let (Some(field), Some(&action)) = (field, self.field_menu.actions.get(index)) else {
            return;
        };
        match action {
            FieldMenuAction::Edit(command) => {
                self.ui.send_event(field, &WidgetEvent::Edit(command));
                self.process_actions();
            }
            FieldMenuAction::PasteAndGo => {
                let text = self
                    .ui
                    .clipboard()
                    .read_text()
                    .map(|t| sanitize_single_line(&t))
                    .unwrap_or_default();
                if !text.is_empty() {
                    if let Some(f) = self.ui.widget_mut::<TextField>(field) {
                        let len = text.len();
                        f.set_edit_text(text.clone(), len, len);
                    }
                    self.submit_omnibox(text);
                }
            }
        }
        self.ui.request_redraw();
    }

    fn handle_menu_response(&mut self, r: MenuResponse) -> bool {
        match r {
            MenuResponse::Ignored => false,
            MenuResponse::Handled => {
                self.ui.request_redraw();
                true
            }
            MenuResponse::Closed => {
                self.field_menu.field = None;
                self.ui.request_redraw();
                true
            }
            MenuResponse::Activated(i) => {
                self.run_field_menu(i);
                true
            }
        }
    }

    /// Input for the field menu: while it is open it takes the keys and
    /// the presses inside it; a right click on a text field (or Shift+F10,
    /// the context menu key) opens it. Returns whether the event was used.
    pub(super) fn field_menu_input(&mut self, event: &InputEvent) -> bool {
        if self.field_menu.menu.is_open() {
            match event {
                InputEvent::Key(key) => {
                    let r = self.field_menu.menu.key(&mut self.ui, key);
                    return self.handle_menu_response(r);
                }
                InputEvent::Text(_) => return true,
                InputEvent::WindowFocus(false) => {
                    self.close_field_menu();
                    return false;
                }
                _ => {
                    let r = self.field_menu.menu.pointer(&mut self.ui, event);
                    if r == MenuResponse::Ignored {
                        if !self.field_menu.menu.is_open() {
                            self.field_menu.field = None;
                        }
                        // A right click elsewhere may open it again below.
                    } else {
                        return self.handle_menu_response(r);
                    }
                }
            }
        }
        match event {
            InputEvent::PointerDown {
                pos,
                button: PointerButton::Secondary,
            } => {
                let Some(hit) = self.ui.hit_test(*pos) else {
                    return false;
                };
                if self.ui.widget::<TextField>(hit).is_none() || self.panel {
                    return false;
                }
                self.open_field_menu(hit, *pos, false);
                true
            }
            InputEvent::Key(key) if is_menu_key(key) => {
                let Some(field) = self
                    .ui
                    .focused()
                    .filter(|&f| self.ui.widget::<TextField>(f).is_some())
                else {
                    return false;
                };
                let r = self.ui.rect(field);
                self.open_field_menu(field, Point::new(r.x0 + 24.0, r.y1 - 4.0), true);
                true
            }
            _ => false,
        }
    }

    /// A click action on a menu entry (assistive technologies); `true` if
    /// `source` is one.
    pub(super) fn field_menu_click(&mut self, source: WidgetId) -> bool {
        let Some(i) = self.field_menu.menu.row_index(source) else {
            return false;
        };
        let r = self.field_menu.menu.activate(&mut self.ui, i);
        self.handle_menu_response(r);
        true
    }

    /// Closes the field menu when its field lost the focus.
    pub(super) fn sync_field_menu(&mut self) {
        if self.field_menu.menu.is_open() && self.ui.focused() != self.field_menu.field {
            self.close_field_menu();
        }
    }
}

/// Shift+F10 or the context menu key.
fn is_menu_key(key: &KeyEvent) -> bool {
    match key.key {
        Key::Named(NamedKey::ContextMenu) => true,
        Key::Named(NamedKey::F10) => key.mods.shift && !key.mods.ctrl && !key.mods.alt,
        _ => false,
    }
}
