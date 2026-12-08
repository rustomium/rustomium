//! A context menu: a small pop-up list of commands opened at the pointer
//! (or from the keyboard), with keyboard navigation, disabled entries and
//! separators. [`ContextMenu`] owns its widgets in a [`Ui`] and turns
//! input into [`MenuResponse`]s; the owner routes input to it while it is
//! open and runs the activated entry.
//!
//! The keyboard focus stays where it was (a text field keeps its
//! selection); assistive technologies see a `Menu` with `MenuItem`s, and
//! the owner reports the highlighted item as focused
//! ([`ContextMenu::highlighted_row`]).

use rustomium_gfx::{BoxShadow, Color, CornerRadii, Insets, Point, Rect, Shape, Size, Vec2};
use rustomium_text::FontWeight;

use crate::event::{InputEvent, Key, KeyEvent, NamedKey, PointerButton};
use crate::impl_as_any;
use crate::tree::Ui;
use crate::widget::{Align, Length, PaintCx, Semantics, Style, Widget, WidgetId};
use crate::widgets::baseline_in;

/// Height of an entry.
pub const MENU_ROW_HEIGHT: f32 = 30.0;
/// Extra height of the separator above an entry.
const SEPARATOR_HEIGHT: f32 = 9.0;
/// Padding above and below the entries.
const MENU_PADDING: f32 = 6.0;
const MIN_WIDTH: f32 = 180.0;
const FONT_SIZE: f32 = 13.5;

/// One entry of a menu.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MenuItem {
    /// The text.
    pub label: String,
    /// Its keyboard shortcut, shown at the right (may be empty).
    pub shortcut: String,
    /// Whether it can be chosen now.
    pub enabled: bool,
    /// A separator line comes before it.
    pub separator: bool,
}

impl MenuItem {
    /// An enabled entry.
    pub fn new(label: impl Into<String>) -> Self {
        Self {
            label: label.into(),
            shortcut: String::new(),
            enabled: true,
            separator: false,
        }
    }

    /// Sets the shortcut text.
    pub fn shortcut(mut self, shortcut: impl Into<String>) -> Self {
        self.shortcut = shortcut.into();
        self
    }

    /// Enables or disables the entry.
    pub fn enabled(mut self, enabled: bool) -> Self {
        self.enabled = enabled;
        self
    }

    /// Puts a separator before the entry.
    pub fn separator(mut self) -> Self {
        self.separator = true;
        self
    }
}

/// What an input did to an open menu.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MenuResponse {
    /// Not the menu's (the menu is closed, or a press elsewhere that the
    /// owner should still handle; [`ContextMenu::pointer`] closed it).
    Ignored,
    /// Used by the menu (highlight moved, press inside, …).
    Handled,
    /// Entry `index` was chosen; the menu closed.
    Activated(usize),
    /// The menu closed without a choice (Escape, Tab).
    Closed,
}

/// The menu's background: rounded, bordered, with a shadow.
#[derive(Debug)]
struct MenuSurface {
    label: String,
}

impl Widget for MenuSurface {
    fn paint(&mut self, cx: &mut PaintCx<'_>) {
        let p = &cx.theme.palette;
        let radii = CornerRadii::uniform(8.0);
        cx.list.box_shadow(BoxShadow {
            rect: cx.rect,
            radii,
            offset: Vec2::new(0.0, 3.0),
            blur: 14.0,
            spread: 0.0,
            color: Color::rgba(0, 0, 0, 70),
            inset: false,
        });
        cx.list.fill(Shape::RoundedRect(cx.rect, radii), p.toolbar);
        cx.list.uniform_border(cx.rect, radii, 1.0, p.divider);
    }

    fn interactive(&self) -> bool {
        true
    }

    fn semantics(&self) -> Option<Semantics> {
        let mut s = Semantics::new(accesskit::Role::Menu);
        if !self.label.is_empty() {
            s.label = Some(self.label.clone());
        }
        Some(s)
    }

    impl_as_any!();
}

/// An entry's row.
#[derive(Debug)]
struct MenuRow {
    item: MenuItem,
    highlighted: bool,
}

impl Widget for MenuRow {
    fn paint(&mut self, cx: &mut PaintCx<'_>) {
        let p = &cx.theme.palette;
        let mut r = cx.rect;
        if self.item.separator {
            let y = (r.y0 + SEPARATOR_HEIGHT / 2.0).round() - 0.5;
            cx.list
                .fill_rect(Rect::new(r.x0, y, r.x1, y + 1.0), p.divider);
            r.y0 += SEPARATOR_HEIGHT;
        }
        if self.highlighted && self.item.enabled {
            cx.list
                .fill_rect(Rect::new(r.x0, r.y0, r.x1, r.y1), p.hover_overlay);
        }
        let color = if self.item.enabled {
            p.text
        } else {
            p.icon_disabled
        };
        let style = cx.theme.text_style(FONT_SIZE, FontWeight::NORMAL);
        let mut right = r.x1 - 16.0;
        if !self.item.shortcut.is_empty() {
            let shaped = cx.fonts.shape(&self.item.shortcut, &style);
            right -= shaped.width;
            let sc = if self.item.enabled {
                p.text_secondary
            } else {
                p.icon_disabled
            };
            cx.list
                .text(&shaped, Point::new(right, baseline_in(r, &shaped)), sc);
            right -= 24.0;
        }
        let x = r.x0 + 16.0;
        let shaped = cx
            .fonts
            .shape_truncated(&self.item.label, &style, (right - x).max(0.0));
        cx.list
            .text(&shaped, Point::new(x, baseline_in(r, &shaped)), color);
    }

    fn interactive(&self) -> bool {
        true
    }

    fn semantics(&self) -> Option<Semantics> {
        let mut s = Semantics::new(accesskit::Role::MenuItem).label(self.item.label.clone());
        if !self.item.shortcut.is_empty() {
            s.shortcut = Some(self.item.shortcut.clone());
        }
        s.disabled = !self.item.enabled;
        s.selected = Some(self.highlighted);
        Some(s)
    }

    impl_as_any!();
}

/// A context menu living in a [`Ui`] (see the module documentation).
#[derive(Debug)]
pub struct ContextMenu {
    anchor: WidgetId,
    surface: WidgetId,
    rows: Vec<WidgetId>,
    items: Vec<MenuItem>,
    highlighted: Option<usize>,
    open: bool,
    /// Where it opened (window coordinates).
    at: Point,
    size: Size,
    /// The entry pressed with the pointer (activates on release over it).
    armed: Option<usize>,
    /// A middle click activates entries too ([`ContextMenu::set_middle_click`]).
    middle_click: bool,
    /// The last activation was a middle click.
    by_middle: bool,
}

impl ContextMenu {
    /// Adds a hidden menu under `parent` (a container that paints above
    /// what the menu may cover, without clipping; the shell uses the
    /// content area).
    pub fn new(ui: &mut Ui, parent: WidgetId, label: &str) -> Self {
        let mut anchor_style = Style::fixed(0.0, 0.0)
            .align(Align::Start)
            .align_self(Align::Start);
        anchor_style.raised = true;
        let anchor = ui.add(parent, crate::widgets::Panel::new(), anchor_style);
        let mut style = Style::column()
            .width(Length::Fixed(MIN_WIDTH))
            .height(Length::Fixed(10.0))
            .padding(Insets::new(MENU_PADDING, 0.0, MENU_PADDING, 0.0))
            .align(Align::Start);
        style.visible = false;
        let surface = ui.add(
            anchor,
            MenuSurface {
                label: label.to_owned(),
            },
            style,
        );
        Self {
            anchor,
            surface,
            rows: Vec::new(),
            items: Vec::new(),
            highlighted: None,
            open: false,
            at: Point::new(0.0, 0.0),
            size: Size::new(MIN_WIDTH, 10.0),
            armed: None,
            middle_click: false,
            by_middle: false,
        }
    }

    /// Lets a middle click choose an entry (bookmark menus: open in a new
    /// tab); see [`ContextMenu::activated_by_middle`].
    pub fn set_middle_click(&mut self, on: bool) {
        self.middle_click = on;
    }

    /// Whether the last [`MenuResponse::Activated`] came from a middle
    /// click.
    pub fn activated_by_middle(&self) -> bool {
        self.by_middle
    }

    /// Whether it is open.
    pub fn is_open(&self) -> bool {
        self.open
    }

    /// The entries.
    pub fn items(&self) -> &[MenuItem] {
        &self.items
    }

    /// The highlighted entry.
    pub fn highlighted(&self) -> Option<usize> {
        self.highlighted
    }

    /// The menu's container widget.
    pub fn surface(&self) -> WidgetId {
        self.surface
    }

    /// The entries' row widgets.
    pub fn rows(&self) -> &[WidgetId] {
        &self.rows
    }

    /// The highlighted entry's row (the accessibility focus while open).
    pub fn highlighted_row(&self) -> Option<WidgetId> {
        self.rows.get(self.highlighted?).copied()
    }

    /// The entry of row widget `id`.
    pub fn row_index(&self, id: WidgetId) -> Option<usize> {
        self.rows.iter().position(|&r| r == id)
    }

    /// Opens the menu with `items` with its top-left corner at `at`
    /// (window coordinates; it moves to stay in the window). From the
    /// keyboard (`keyboard`), the first enabled entry is highlighted.
    pub fn open(&mut self, ui: &mut Ui, items: Vec<MenuItem>, at: Point, keyboard: bool) {
        ui.clear_children(self.surface);
        self.rows.clear();
        let style = ui.theme().text_style(FONT_SIZE, FontWeight::NORMAL);
        let mut width = MIN_WIDTH;
        let mut height = 2.0 * MENU_PADDING;
        for item in &items {
            let label = ui.fonts().shape(&item.label, &style).width;
            let shortcut = if item.shortcut.is_empty() {
                0.0
            } else {
                ui.fonts().shape(&item.shortcut, &style).width + 24.0
            };
            width = width.max((label + shortcut + 32.0).ceil());
            let h = MENU_ROW_HEIGHT
                + if item.separator {
                    SEPARATOR_HEIGHT
                } else {
                    0.0
                };
            height += h;
            let row = ui.add(
                self.surface,
                MenuRow {
                    item: item.clone(),
                    highlighted: false,
                },
                Style::default()
                    .width(Length::Flex(1.0))
                    .height(Length::Fixed(h)),
            );
            self.rows.push(row);
        }
        if let Some(s) = ui.style_mut(self.surface) {
            s.width = Length::Fixed(width);
            s.height = Length::Fixed(height);
            s.visible = true;
        }
        self.items = items;
        self.size = Size::new(width, height);
        self.at = at;
        self.open = true;
        self.armed = None;
        self.highlighted = None;
        if keyboard {
            self.highlighted = self.step(None, true);
        }
        self.sync_rows(ui);
        self.position(ui);
        ui.invalidate();
    }

    /// Closes the menu.
    pub fn close(&mut self, ui: &mut Ui) {
        if !self.open {
            return;
        }
        self.open = false;
        self.highlighted = None;
        self.armed = None;
        if let Some(s) = ui.style_mut(self.surface) {
            s.visible = false;
        }
        ui.clear_children(self.surface);
        self.rows.clear();
        ui.invalidate();
    }

    /// Places the menu at its opening point, inside the window (call
    /// before painting: the window may have been resized).
    pub fn position(&mut self, ui: &mut Ui) {
        if !self.open {
            return;
        }
        let window = ui.size();
        let origin = ui.rect(self.anchor);
        let mut x = self.at.x + 1.0;
        let mut y = self.at.y + 1.0;
        if x + self.size.width > window.width - 4.0 {
            x = (self.at.x - self.size.width).max(4.0);
        }
        if y + self.size.height > window.height - 4.0 {
            y = (self.at.y - self.size.height).max(4.0);
        }
        let offset = Vec2::new(x - origin.x0, y - origin.y0);
        if let Some(s) = ui.style_mut(self.surface)
            && s.offset != offset
        {
            s.offset = offset;
            ui.invalidate();
        }
    }

    /// The next enabled entry after `from` (or before it), wrapping.
    fn step(&self, from: Option<usize>, forward: bool) -> Option<usize> {
        let n = self.items.len();
        if n == 0 {
            return None;
        }
        let mut i = match (from, forward) {
            (None, true) => n - 1,
            (None, false) => 0,
            (Some(i), _) => i,
        };
        for _ in 0..n {
            i = if forward {
                (i + 1) % n
            } else {
                (i + n - 1) % n
            };
            if self.items[i].enabled {
                return Some(i);
            }
        }
        None
    }

    fn set_highlight(&mut self, ui: &mut Ui, index: Option<usize>) {
        if self.highlighted != index {
            self.highlighted = index;
            self.sync_rows(ui);
            ui.request_redraw();
        }
    }

    fn sync_rows(&self, ui: &mut Ui) {
        for (i, &r) in self.rows.iter().enumerate() {
            if let Some(row) = ui.widget_mut::<MenuRow>(r) {
                row.highlighted = Some(i) == self.highlighted;
            }
        }
    }

    /// Activates entry `index` if it is enabled (closing the menu).
    pub fn activate(&mut self, ui: &mut Ui, index: usize) -> MenuResponse {
        self.by_middle = false;
        if !self.items.get(index).is_some_and(|i| i.enabled) {
            return MenuResponse::Handled;
        }
        self.close(ui);
        MenuResponse::Activated(index)
    }

    /// A key while the menu is open: arrows, Home and End move the
    /// highlight (over enabled entries), Enter and Space choose, Escape
    /// and Tab close. Other keys are swallowed.
    pub fn key(&mut self, ui: &mut Ui, key: &KeyEvent) -> MenuResponse {
        if !self.open {
            return MenuResponse::Ignored;
        }
        match key.key {
            Key::Named(NamedKey::ArrowDown) => {
                let i = self.step(self.highlighted, true);
                self.set_highlight(ui, i);
            }
            Key::Named(NamedKey::ArrowUp) => {
                let i = self.step(self.highlighted, false);
                self.set_highlight(ui, i);
            }
            Key::Named(NamedKey::Home) => {
                let i = self.step(None, true);
                self.set_highlight(ui, i);
            }
            Key::Named(NamedKey::End) => {
                let i = self.step(None, false);
                self.set_highlight(ui, i);
            }
            Key::Named(NamedKey::Enter | NamedKey::Space) => {
                return match self.highlighted {
                    Some(i) => self.activate(ui, i),
                    None => MenuResponse::Handled,
                };
            }
            Key::Named(NamedKey::Escape | NamedKey::Tab) => {
                self.close(ui);
                return MenuResponse::Closed;
            }
            _ => {}
        }
        MenuResponse::Handled
    }

    /// Pointer input while the menu is open: hovering highlights, a press
    /// and release on an enabled entry chooses it; a press elsewhere
    /// closes the menu and is [`MenuResponse::Ignored`] (the owner handles
    /// it as usual). Moves are reported as `Ignored` too (hover states).
    pub fn pointer(&mut self, ui: &mut Ui, event: &InputEvent) -> MenuResponse {
        if !self.open {
            return MenuResponse::Ignored;
        }
        let hit_row = |ui: &mut Ui, rows: &[WidgetId], pos: Point| {
            let hit = ui.hit_test(pos)?;
            rows.iter().position(|&r| r == hit)
        };
        match event {
            InputEvent::PointerMove(pos) => {
                let i = hit_row(ui, &self.rows, *pos).filter(|&i| self.items[i].enabled);
                if i.is_some() || self.inside(ui, *pos) {
                    self.set_highlight(ui, i);
                }
                MenuResponse::Ignored
            }
            InputEvent::PointerDown { pos, .. } => {
                if !self.inside(ui, *pos) {
                    self.close(ui);
                    return MenuResponse::Ignored;
                }
                self.armed = hit_row(ui, &self.rows, *pos);
                MenuResponse::Handled
            }
            InputEvent::PointerUp { pos, button } => {
                let Some(armed) = self.armed.take() else {
                    return MenuResponse::Ignored;
                };
                let middle = *button == PointerButton::Middle;
                if middle && !self.middle_click {
                    return MenuResponse::Handled;
                }
                if hit_row(ui, &self.rows, *pos) == Some(armed) {
                    let r = self.activate(ui, armed);
                    self.by_middle = middle;
                    return r;
                }
                MenuResponse::Handled
            }
            InputEvent::WindowFocus(false) => {
                self.close(ui);
                MenuResponse::Closed
            }
            _ => MenuResponse::Ignored,
        }
    }

    /// Whether `pos` is over the menu.
    pub fn inside(&self, ui: &mut Ui, pos: Point) -> bool {
        self.open
            && ui
                .hit_test(pos)
                .is_some_and(|h| ui.is_ancestor_or_self(self.surface, h))
    }
}
