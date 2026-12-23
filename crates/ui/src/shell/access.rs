//! Accessibility of the browser shell: roles and names of the window's
//! controls, the tree handed to the platform (AccessKit), actions from
//! assistive technologies, and keyboard access (Tab order, F6 panes,
//! Alt+Shift+T, arrow keys in the tab strip and menus).

use accesskit::Role;

use super::BrowserShell;
use crate::event::{Key, KeyEvent, NamedKey};
use crate::widget::{Semantics, WidgetId};
use crate::widgets::TextField;

/// The shell's part of a window's accessibility tree.
#[derive(Debug)]
pub struct ShellAccessTree {
    /// Top-level nodes (children of the window node), in order.
    pub top: Vec<accesskit::NodeId>,
    /// Every node.
    pub nodes: Vec<(accesskit::NodeId, accesskit::Node)>,
    /// The focused widget's node (`None`: the page has the focus).
    pub focus: Option<accesskit::NodeId>,
    /// The content area's node: the page's tree goes under it.
    pub content: accesskit::NodeId,
}

/// Keyboard panes, in F6 order.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Pane {
    Toolbar,
    Page,
    Strip,
    Find,
}

fn named(role: Role, label: &str) -> Option<Semantics> {
    Some(Semantics::new(role).label(label))
}

impl BrowserShell {
    /// Names icon-only buttons and gives containers their roles (called
    /// before every accessibility update; cheap).
    fn refresh_semantics(&mut self) {
        let ui = &mut self.ui;
        ui.set_semantics(self.strip, named(Role::TabList, "Tabs"));
        ui.set_semantics(self.new_tab, {
            let mut s = Semantics::new(Role::Button).label("New tab");
            s.shortcut = Some("Ctrl+T".into());
            Some(s)
        });
        ui.set_semantics(self.minimize, named(Role::Button, "Minimize"));
        ui.set_semantics(
            self.maximize,
            named(
                Role::Button,
                if self.maximized {
                    "Restore"
                } else {
                    "Maximize"
                },
            ),
        );
        ui.set_semantics(self.close, named(Role::Button, "Close"));
        ui.set_semantics(self.toolbar, named(Role::Toolbar, "Navigation"));
        ui.set_semantics(self.back, {
            let mut s = Semantics::new(Role::Button).label("Back");
            s.shortcut = Some("Alt+Left".into());
            Some(s)
        });
        ui.set_semantics(self.forward, {
            let mut s = Semantics::new(Role::Button).label("Forward");
            s.shortcut = Some("Alt+Right".into());
            Some(s)
        });
        let loading = self.tabs.get(self.active).is_some_and(|t| t.loading);
        ui.set_semantics(self.reload, {
            let mut s = Semantics::new(Role::Button).label(if loading { "Stop" } else { "Reload" });
            s.shortcut = Some(if loading { "Esc" } else { "Ctrl+R" }.into());
            Some(s)
        });
        let bookmarked = self
            .ui
            .widget::<TextField>(self.omnibox)
            .is_some_and(|f| f.trailing_active);
        let dropdown = self.omnibox_dropdown_open();
        let suggestions = self.autocomplete.bubble();
        let ui = &mut self.ui;
        ui.set_semantics(self.omnibox, {
            let mut s = Semantics::new(Role::EditableComboBox).label("Address and search bar");
            s.expanded = Some(dropdown);
            s.shortcut = Some("Ctrl+L".into());
            s.description = bookmarked.then(|| "Bookmarked".to_owned());
            Some(s)
        });
        ui.set_semantics(suggestions, named(Role::ListBox, "Suggestions"));
        if let Some(profile) = self.profile {
            ui.set_semantics(profile, named(Role::Button, "Profile"));
        }
        let menu_open = self.menu_open();
        let ui = &mut self.ui;
        ui.set_semantics(self.menu, {
            let mut s = Semantics::new(Role::Button).label("Customize and control rustOmium");
            s.has_popup = true;
            s.expanded = Some(menu_open);
            Some(s)
        });
        let ui = &mut self.ui;
        ui.set_semantics(self.find.row, named(Role::Search, "Find in page"));
        ui.set_semantics(self.find.field, {
            let mut s = Semantics::new(Role::SearchInput).label("Find in page");
            s.shortcut = Some("Ctrl+F".into());
            Some(s)
        });
        ui.set_semantics(self.find.prev, named(Role::Button, "Previous match"));
        ui.set_semantics(self.find.next, named(Role::Button, "Next match"));
        ui.set_semantics(self.find.close, named(Role::Button, "Close find bar"));
        ui.set_semantics(self.pdf.row, named(Role::Toolbar, "PDF viewer"));
        ui.set_semantics(self.pdf.page, named(Role::TextInput, "Page number"));
        ui.set_semantics(self.pdf.zoom_out, named(Role::Button, "Zoom out"));
        ui.set_semantics(self.pdf.zoom_in, named(Role::Button, "Zoom in"));
        ui.set_semantics(self.pdf.fit, named(Role::Button, "Fit to width"));
        ui.set_semantics(self.pdf.download, named(Role::Button, "Download PDF"));
        ui.set_semantics(self.content, named(Role::Pane, "Page content"));
        for (i, n) in self.tab_nodes.iter().enumerate() {
            let Some(info) = self.tabs.get(i) else {
                continue;
            };
            let mut s = Semantics::new(Role::Tab).label(info.title.clone());
            if info.loading {
                s.description = Some("Loading".into());
            }
            self.ui.set_semantics(n.tab, Some(s));
            self.ui.set_semantics(n.close, {
                let mut s = Semantics::new(Role::Button).label("Close tab");
                s.shortcut = Some("Ctrl+W".into());
                Some(s)
            });
            if let Some(a) = n.audio {
                let muted = info.audio == super::TabAudio::Muted;
                self.ui.set_semantics(
                    a,
                    named(
                        Role::Button,
                        if muted { "Unmute site" } else { "Mute site" },
                    ),
                );
            }
            if let Some(c) = n.capture {
                let name = match info.capture {
                    (true, true) => "This tab is using your camera and microphone: stop",
                    (true, false) => "This tab is using your camera: stop",
                    _ => "This tab is using your microphone: stop",
                };
                self.ui.set_semantics(c, named(Role::Button, name));
            }
        }
        self.annotate_overlays();
    }

    /// The shell's accessibility nodes (bounds in logical px).
    pub fn accessibility_tree(&mut self) -> ShellAccessTree {
        self.refresh_semantics();
        let (top, mut nodes) = self.ui.accessibility_nodes();
        // The omnibox points at its selected suggestion.
        if let Some(row) = self.dropdown_active_row() {
            let omnibox = self.ui.access_id(self.omnibox);
            let row = self.ui.access_id(row);
            let list = self.ui.access_id(self.autocomplete.bubble());
            if let Some((_, n)) = nodes.iter_mut().find(|(id, _)| *id == omnibox) {
                n.set_active_descendant(row);
                n.set_controls(vec![list]);
            }
        }
        // An open menu's highlighted entry has the focus for assistive
        // technologies (the keyboard focus stays in the field).
        let focus = self
            .field_menu
            .menu
            .highlighted_row()
            .or(self.ui.focused())
            .map(|f| self.ui.access_id(f));
        ShellAccessTree {
            top,
            nodes,
            focus,
            content: self.ui.access_id(self.content),
        }
    }

    /// Performs an assistive technology's action on a shell node. Returns
    /// whether the node is the shell's.
    pub fn accessibility_action(
        &mut self,
        node: accesskit::NodeId,
        action: accesskit::Action,
        data: Option<&accesskit::ActionData>,
    ) -> bool {
        let Some(id) = self.ui.widget_of_access_id(node) else {
            return false;
        };
        if id == self.content {
            if action == accesskit::Action::Focus {
                self.ui.blur();
            }
            return true;
        }
        self.ui.accessibility_action(id, action, data);
        self.process_actions();
        self.ui.request_redraw();
        true
    }

    fn pane_of(&self, id: Option<WidgetId>) -> Pane {
        let Some(id) = id else { return Pane::Page };
        if self.ui_contains(self.strip, id) {
            Pane::Strip
        } else if self.ui_contains(self.find.row, id) {
            Pane::Find
        } else {
            Pane::Toolbar
        }
    }

    fn ui_contains(&self, ancestor: WidgetId, id: WidgetId) -> bool {
        self.ui.is_ancestor_or_self(ancestor, id)
    }

    fn focus_pane(&mut self, pane: Pane) {
        match pane {
            Pane::Page => self.ui.blur(),
            Pane::Toolbar => {
                self.ui.focus_with_keyboard(self.omnibox);
                if let Some(field) = self.ui.widget_mut::<TextField>(self.omnibox) {
                    field.select_all();
                }
            }
            Pane::Strip => {
                if let Some(n) = self.tab_nodes.get(self.active) {
                    let tab = n.tab;
                    self.ui.focus_with_keyboard(tab);
                }
            }
            Pane::Find => {
                let field = self.find.field;
                self.ui.focus_with_keyboard(field);
            }
        }
        self.ui.request_redraw();
    }

    /// The open pop-up or dialog that traps Tab, if focus is inside one.
    fn focus_trap(&self) -> Option<WidgetId> {
        let f = self.ui.focused()?;
        self.overlay_bubbles()
            .into_iter()
            .find(|&b| self.ui.is_shown(b) && self.ui.is_ancestor_or_self(b, f))
    }

    /// Keyboard focus movement: Tab/Shift+Tab while the UI has focus, F6 /
    /// Shift+F6 between panes, Alt+Shift+T to the toolbar, arrow keys in
    /// the tab strip and menus. Returns whether the key was used.
    pub(super) fn focus_key(&mut self, key: &KeyEvent) -> bool {
        let mods = key.mods;
        if self.panel {
            return false;
        }
        match key.key {
            Key::Named(NamedKey::F6) if !mods.ctrl && !mods.alt => {
                let mut panes = vec![Pane::Page, Pane::Toolbar, Pane::Strip];
                if self.find_open() {
                    panes.push(Pane::Find);
                }
                let current = self.pane_of(self.ui.focused());
                let i = panes.iter().position(|&p| p == current).unwrap_or(0);
                let n = panes.len();
                let next = if mods.shift {
                    (i + n - 1) % n
                } else {
                    (i + 1) % n
                };
                self.close_popups();
                self.focus_pane(panes[next]);
                return true;
            }
            _ => {}
        }
        if mods.alt && mods.shift && !mods.ctrl && key.is_char('t') {
            let stops = self.ui.tab_stops(self.toolbar);
            if let Some(&first) = stops.first() {
                self.ui.focus_with_keyboard(first);
                self.ui.request_redraw();
            }
            return true;
        }
        let Some(focused) = self.ui.focused() else {
            return false;
        };
        // Arrow keys between tabs.
        if let Some(i) = self.tab_nodes.iter().position(|n| n.tab == focused)
            && !mods.ctrl
            && !mods.alt
        {
            let count = self.tab_nodes.len();
            let target = match key.key {
                Key::Named(NamedKey::ArrowRight) => Some((i + 1) % count),
                Key::Named(NamedKey::ArrowLeft) => Some((i + count - 1) % count),
                Key::Named(NamedKey::Home) => Some(0),
                Key::Named(NamedKey::End) => Some(count - 1),
                Key::Named(NamedKey::Delete) => {
                    self.user_closes_tab(i);
                    self.focus_pane(Pane::Strip);
                    return true;
                }
                _ => None,
            };
            if let Some(t) = target {
                let tab = self.tab_nodes[t].tab;
                self.ui.focus_with_keyboard(tab);
                self.ui.request_redraw();
                return true;
            }
        }
        // Arrow keys in an open pop-up's list.
        if let Some(bubble) = self.focus_trap()
            && matches!(
                key.key,
                Key::Named(
                    NamedKey::ArrowDown | NamedKey::ArrowUp | NamedKey::Home | NamedKey::End
                )
            )
            && !self.ui.widget::<TextField>(focused).is_some()
        {
            let stops = self.ui.tab_stops(bubble);
            if !stops.is_empty() {
                let n = stops.len();
                let p = stops.iter().position(|&s| s == focused);
                let next = match (key.key.clone(), p) {
                    (Key::Named(NamedKey::Home), _) => 0,
                    (Key::Named(NamedKey::End), _) => n - 1,
                    (Key::Named(NamedKey::ArrowDown), Some(p)) => (p + 1) % n,
                    (Key::Named(NamedKey::ArrowUp), Some(p)) => (p + n - 1) % n,
                    (Key::Named(NamedKey::ArrowUp), None) => n - 1,
                    _ => 0,
                };
                self.ui.focus_with_keyboard(stops[next]);
                self.ui.request_redraw();
                return true;
            }
        }
        if key.key == Key::Named(NamedKey::Tab) && !mods.ctrl && !mods.alt {
            let back = mods.shift;
            if let Some(bubble) = self.focus_trap() {
                let stops = self.ui.tab_stops(bubble);
                if !stops.is_empty() {
                    let n = stops.len();
                    let p = stops.iter().position(|&s| s == focused).unwrap_or(0);
                    let next = if back { (p + n - 1) % n } else { (p + 1) % n };
                    self.ui.focus_with_keyboard(stops[next]);
                }
                self.ui.request_redraw();
                return true;
            }
            let root = self.ui.root();
            // Pop-ups are not in the window's Tab order (they are reached
            // when they open, or with the arrow keys).
            let bubbles = self.overlay_bubbles();
            let stops: Vec<WidgetId> = self
                .ui
                .tab_stops(root)
                .into_iter()
                .filter(|&s| !bubbles.iter().any(|&b| self.ui.is_ancestor_or_self(b, s)))
                .collect();
            // A focused tab that is not the strip's stop counts as the stop.
            let anchor = if self.tab_nodes.iter().any(|n| n.tab == focused) {
                self.tab_nodes.get(self.active).map_or(focused, |n| n.tab)
            } else {
                focused
            };
            match stops.iter().position(|&s| s == anchor) {
                Some(p) if !back && p + 1 < stops.len() => {
                    self.ui.focus_with_keyboard(stops[p + 1]);
                }
                Some(p) if back && p > 0 => {
                    self.ui.focus_with_keyboard(stops[p - 1]);
                }
                // Past either end: the page gets the focus.
                _ => self.ui.blur(),
            }
            self.ui.request_redraw();
            return true;
        }
        false
    }
}
