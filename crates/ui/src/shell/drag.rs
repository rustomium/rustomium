//! Tab dragging in the shell (UI-004): press on a tab and drag it along
//! the strip to reorder (the other tabs slide out of the way), drag it out
//! of the strip to tear it off ([`ShellCommand::DetachTab`]), and the
//! insertion marker shown while a tab from another window hovers the
//! strip. Moving tabs between windows is the application's job; it uses
//! [`BrowserShell::detach_tab`] / [`BrowserShell::attach_tab`], which carry
//! the page view and scroll position along.

use std::collections::HashMap;

use rustomium_gfx::{Point, Rect, Vec2};

use super::{BrowserShell, ShellCommand, TabInfo, WindowRegion};
use crate::content::PageState;
use crate::event::{InputEvent, PointerButton};
use crate::impl_as_any;
use crate::tab_drag::{
    Slide, clamp_tab_x, exceeds_drag_threshold, index_after_move, insertion_index, insertion_x,
    is_tear_off, move_item, over_strip, slot_index, step_index,
};
use crate::tree::Ui;
use crate::widget::{Length, PaintCx, Style, Widget, WidgetId};

/// A press on a tab that may become (or is) a drag.
#[derive(Clone, Copy, Debug)]
struct Press {
    tab: u64,
    at: Point,
    /// Pointer position relative to the tab's top-left corner.
    grab: Vec2,
    /// Past the drag threshold.
    active: bool,
    /// Left edge of the dragged tab (while active).
    x0: f32,
}

/// Drag state of a shell.
#[derive(Debug)]
pub(super) struct DragState {
    marker: WidgetId,
    press: Option<Press>,
    slides: HashMap<u64, Slide>,
    /// A dropped tab sliding into its slot stays on top until it arrives.
    landing: Option<u64>,
}

impl DragState {
    /// Adds the insertion marker overlay to the tab strip `strip`.
    pub(super) fn new(ui: &mut Ui, strip: WidgetId) -> Self {
        // Zero width: it takes no space and paints at an absolute position.
        let marker = ui.add(
            strip,
            DropMarker::default(),
            Style::default()
                .width(Length::Fixed(0.0))
                .height(Length::Flex(1.0)),
        );
        Self {
            marker,
            press: None,
            slides: HashMap::new(),
            landing: None,
        }
    }
}

/// The insertion marker for a tab dropped from another window.
#[derive(Debug, Default)]
struct DropMarker {
    /// x, top, bottom.
    at: Option<(f32, f32, f32)>,
}

impl Widget for DropMarker {
    fn paint(&mut self, cx: &mut PaintCx<'_>) {
        let Some((x, y0, y1)) = self.at else { return };
        let accent = cx.theme.palette.accent;
        cx.list
            .fill_rounded_rect(Rect::new(x - 1.5, y0 + 3.0, x + 1.5, y1 - 3.0), 1.5, accent);
        cx.list
            .fill_rounded_rect(Rect::new(x - 4.5, y0 + 1.0, x + 4.5, y0 + 4.0), 1.5, accent);
    }

    impl_as_any!();
}

/// A tab taken out of a shell with [`BrowserShell::detach_tab`], to be
/// attached to another one: the tab's model plus its page view and scroll
/// position (the renderer itself is owned by the application).
#[derive(Clone, Debug)]
pub struct DetachedTab {
    /// The tab (id, title, URL, omnibox text).
    pub info: TabInfo,
    page: PageState,
}

impl DetachedTab {
    /// A detached tab without a page (e.g. a tab restored from a session).
    pub fn new(info: TabInfo) -> Self {
        Self {
            info,
            page: PageState::default(),
        }
    }

    /// The scroll offset the page had (or is animating to).
    pub fn scroll(&self) -> Vec2 {
        self.page.target()
    }
}

impl BrowserShell {
    /// Handles tab-drag input; returns `true` if the event was consumed.
    pub(super) fn drag_input(&mut self, event: &InputEvent) -> bool {
        match event {
            InputEvent::PointerDown { pos, button } => {
                self.drag.press = None;
                if *button == PointerButton::Primary
                    && self.window_region(*pos) == WindowRegion::Client
                    && let Some(i) = self.tab_at(*pos)
                    && let Some(r) = self.tab_rect(i)
                {
                    self.drag.press = Some(Press {
                        tab: self.tabs[i].id,
                        at: *pos,
                        grab: Vec2::new(pos.x - r.x0, pos.y - r.y0),
                        active: false,
                        x0: r.x0,
                    });
                }
                false
            }
            InputEvent::PointerMove(pos) => {
                let Some(press) = self.drag.press else {
                    return false;
                };
                if !press.active {
                    if !exceeds_drag_threshold(press.at, *pos) {
                        return false;
                    }
                    // The press no longer clicks anything, and nothing
                    // shows hover feedback while a tab is dragged.
                    self.ui.cancel_press();
                    self.ui.handle(&InputEvent::PointerLeave);
                    if self.tabs.len() == 1 {
                        // Dragging a window's only tab moves the window.
                        self.drag.press = None;
                        self.commands.push(ShellCommand::DetachTab {
                            tab: press.tab,
                            grab: press.grab,
                        });
                        return true;
                    }
                    if let Some(p) = self.drag.press.as_mut() {
                        p.active = true;
                    }
                }
                self.drag_to(*pos);
                true
            }
            InputEvent::PointerUp {
                button: PointerButton::Primary,
                ..
            } => {
                let Some(press) = self.drag.press.take() else {
                    return false;
                };
                if !press.active {
                    return false;
                }
                // Drop: the tab slides from where it is into its slot.
                if let Some(i) = self.tab_index(press.tab)
                    && let Some(slot) = self.tab_rect(i)
                {
                    let from = press.x0 - slot.x0;
                    if from.abs() > 0.5 {
                        let start = self.ui.time();
                        self.drag.slides.insert(press.tab, Slide { from, start });
                        self.drag.landing = Some(press.tab);
                    }
                }
                self.ui.refresh_hover();
                self.ui.request_redraw();
                true
            }
            _ => false,
        }
    }

    /// Follows the pointer with the dragged tab: reorders when it covers
    /// half of a neighbour, tears it off when it leaves the strip.
    fn drag_to(&mut self, pos: Point) {
        let Some(press) = self.drag.press else { return };
        let Some(from) = self.tab_index(press.tab) else {
            self.drag.press = None;
            return;
        };
        let strip = self.ui.rect(self.strip);
        let size = self.ui.size();
        if self.tabs.len() > 1 && is_tear_off(strip, size, pos) {
            self.drag.press = None;
            self.commands.push(ShellCommand::DetachTab {
                tab: press.tab,
                grab: press.grab,
            });
            self.ui.request_redraw();
            return;
        }
        let slots = self.tab_slots();
        let (Some(first), Some(last)) = (slots.first(), slots.last()) else {
            return;
        };
        let width = slots[from].width();
        let x0 = clamp_tab_x(pos.x - press.grab.x, width, first.x0, last.x1);
        if let Some(p) = self.drag.press.as_mut() {
            p.x0 = x0;
        }
        let to = slot_index(&slots, x0 + width / 2.0);
        if to != from {
            self.move_tab(from, to);
        }
        self.ui.request_redraw();
    }

    /// The tab whose body (not its close button) is at `pos`.
    fn tab_at(&mut self, pos: Point) -> Option<usize> {
        let hit = self.ui.hit_test(pos)?;
        self.tab_nodes.iter().position(|n| n.tab == hit)
    }

    /// Rectangles of the tabs in strip order as laid out (without drag
    /// offsets).
    pub fn tab_slots(&mut self) -> Vec<Rect> {
        let nodes: Vec<WidgetId> = self.tab_nodes.iter().map(|n| n.tab).collect();
        nodes
            .into_iter()
            .map(|id| {
                let r = self.ui.rect(id);
                let offset = self.ui.style(id).map_or(Vec2::ZERO, |s| s.offset);
                r.translate(Vec2::new(-offset.x, -offset.y))
            })
            .collect()
    }

    /// The rectangle of tab `index` as laid out (without drag offsets).
    pub fn tab_rect(&mut self, index: usize) -> Option<Rect> {
        let id = self.tab_nodes.get(index)?.tab;
        let r = self.ui.rect(id);
        let offset = self.ui.style(id).map_or(Vec2::ZERO, |s| s.offset);
        Some(r.translate(Vec2::new(-offset.x, -offset.y)))
    }

    /// Whether a tab is being dragged along the strip.
    pub fn is_dragging_tab(&self) -> bool {
        self.drag.press.is_some_and(|p| p.active)
    }

    /// Abandons a tab press or drag (the tab slides back into its slot).
    pub fn cancel_tab_drag(&mut self) {
        if let Some(press) = self.drag.press.take()
            && press.active
            && let Some(i) = self.tab_index(press.tab)
            && let Some(slot) = self.tab_rect(i)
        {
            let start = self.ui.time();
            let from = press.x0 - slot.x0;
            self.drag.slides.insert(press.tab, Slide { from, start });
            self.drag.landing = Some(press.tab);
            self.ui.request_redraw();
        }
    }

    /// Moves the tab at `from` to index `to` (clamped); the tabs in
    /// between slide over. The active tab stays active.
    pub fn move_tab(&mut self, from: usize, to: usize) {
        let count = self.tabs.len();
        if from >= count {
            return;
        }
        let to = to.min(count - 1);
        if from == to {
            return;
        }
        let now = self.ui.time();
        let before: Vec<(u64, f32)> = self
            .tab_slots()
            .iter()
            .zip(&self.tabs)
            .map(|(r, t)| {
                let slide = self.drag.slides.get(&t.id).map_or(0.0, |s| s.offset(now));
                (t.id, r.x0 + slide)
            })
            .collect();
        move_item(&mut self.tabs, from, to);
        self.active = index_after_move(self.active, from, to);
        self.rebuild_tabs();
        let dragged = self.drag.press.filter(|p| p.active).map(|p| p.tab);
        let slots = self.tab_slots();
        for (slot, tab) in slots.iter().zip(&self.tabs) {
            if Some(tab.id) == dragged {
                continue;
            }
            if let Some(&(_, old)) = before.iter().find(|(id, _)| *id == tab.id) {
                let from = old - slot.x0;
                if from.abs() > 0.5 {
                    self.drag.slides.insert(tab.id, Slide { from, start: now });
                }
            }
        }
        self.commands.push(ShellCommand::TabsReordered);
        self.ui.request_redraw();
    }

    /// Moves the active tab one step left (`delta < 0`) or right
    /// (Ctrl+Shift+PageUp / PageDown).
    pub fn move_active_tab(&mut self, delta: i32) {
        let to = step_index(self.active, delta, self.tabs.len());
        self.move_tab(self.active, to);
    }

    /// Where a tab dropped at `pos` (logical px in this window) would be
    /// inserted, if `pos` is over the tab strip.
    pub fn drop_index(&mut self, pos: Point) -> Option<usize> {
        // Panel windows (the developer tools) take no tabs.
        if self.panel {
            return None;
        }
        let strip = self.ui.rect(self.strip);
        if !over_strip(strip, pos) {
            return None;
        }
        let slots = self.tab_slots();
        Some(insertion_index(&slots, pos.x))
    }

    /// Shows the insertion marker before tab `index` (after the last tab
    /// if `index` is the tab count), or hides it.
    pub fn set_drop_marker(&mut self, index: Option<usize>) {
        let slots = self.tab_slots();
        let at = index.and_then(|i| {
            let x = insertion_x(&slots, i)?;
            let r = slots.first()?;
            Some((x, r.y0, r.y1))
        });
        let marker = self.drag.marker;
        if self
            .ui
            .widget::<DropMarker>(marker)
            .is_some_and(|m| m.at != at)
            && let Some(m) = self.ui.widget_mut::<DropMarker>(marker)
        {
            m.at = at;
        }
    }

    /// Removes tab `id` from this shell for moving it to another window,
    /// with its page view and scroll position. Unlike closing, removing
    /// the last tab leaves the shell empty (the application then closes
    /// the window).
    pub fn detach_tab(&mut self, id: u64) -> Option<DetachedTab> {
        let index = self.tab_index(id)?;
        if self.find.tab == Some(id) {
            self.close_find();
        }
        if self.drag.press.is_some_and(|p| p.tab == id) {
            self.drag.press = None;
        }
        self.drag.slides.remove(&id);
        let page = self.content_view().states.remove(&id).unwrap_or_default();
        let info = self.tabs.remove(index);
        if self.active > index || self.active >= self.tabs.len() {
            self.active = self.active.saturating_sub(1);
        }
        self.rebuild_tabs();
        self.sync_omnibox();
        self.update_toolbar();
        Some(DetachedTab { info, page })
    }

    /// Inserts a tab detached from another shell at `index` (clamped);
    /// activates it if `activate`. Returns its id.
    pub fn attach_tab(&mut self, index: usize, tab: DetachedTab, activate: bool) -> u64 {
        let id = tab.info.id;
        self.content_view().states.insert(id, tab.page);
        self.insert_tab(index, tab.info, activate)
    }

    /// Replaces all tabs with detached ones (a new window for a torn-off
    /// tab). Ignored if `tabs` is empty.
    pub fn replace_tabs(&mut self, tabs: Vec<DetachedTab>, active: usize) {
        if tabs.is_empty() {
            return;
        }
        let mut infos = Vec::with_capacity(tabs.len());
        for tab in tabs {
            self.content_view().states.insert(tab.info.id, tab.page);
            infos.push(tab.info);
        }
        self.set_tabs(infos, active);
    }

    /// Applies the drag offsets (dragged tab, sliding tabs) to the tab
    /// widgets for the current time.
    pub(super) fn apply_drag_offsets(&mut self) {
        let now = self.ui.time();
        self.drag.slides.retain(|_, s| !s.done(now));
        if self
            .drag
            .landing
            .is_some_and(|id| !self.drag.slides.contains_key(&id))
        {
            self.drag.landing = None;
        }
        let dragged = self.drag.press.filter(|p| p.active);
        let slots = self.tab_slots();
        for (i, slot) in slots.iter().enumerate() {
            let (Some(tab), Some(node)) = (self.tabs.get(i), self.tab_nodes.get(i)) else {
                continue;
            };
            let (id, node) = (tab.id, node.tab);
            let x = match dragged {
                Some(p) if p.tab == id => p.x0 - slot.x0,
                _ => self.drag.slides.get(&id).map_or(0.0, |s| s.offset(now)),
            };
            let raised = dragged.is_some_and(|p| p.tab == id) || self.drag.landing == Some(id);
            let offset = Vec2::new(x, 0.0);
            if self
                .ui
                .style(node)
                .is_some_and(|s| s.offset != offset || s.raised != raised)
                && let Some(s) = self.ui.style_mut(node)
            {
                s.offset = offset;
                s.raised = raised;
            }
        }
    }

    /// Whether tabs are sliding at `now` (animation frames needed).
    pub(super) fn drag_animating(&self, now: f64) -> bool {
        self.drag.slides.values().any(|s| !s.done(now))
    }
}
