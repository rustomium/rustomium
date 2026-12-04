//! The retained widget tree: structure, layout, hit testing, focus, input
//! dispatch and painting.

use std::fmt;

use rustomium_gfx::{DisplayList, Point, Rect, Shape, Size};
use rustomium_text::FontContext;

use crate::clipboard::{Clipboard, MemoryClipboard};
use crate::event::{CursorKind, InputEvent, Key, Modifiers, NamedKey, PointerButton};
use crate::theme::Theme;
use crate::widget::{
    Action, ActionKind, Align, Axis, EventCx, Justify, LayoutCx, Length, PaintCx, Semantics, Style,
    Widget, WidgetEvent, WidgetId, WidgetState,
};
use crate::widgets::Panel;

const DOUBLE_CLICK_TIME: f64 = 0.5;
const DOUBLE_CLICK_DISTANCE: f32 = 4.0;

struct Node {
    widget: Box<dyn Widget>,
    style: Style,
    parent: Option<WidgetId>,
    children: Vec<WidgetId>,
    rect: Rect,
    /// Accessibility annotation set by the application.
    semantics: Option<Semantics>,
}

struct Slot {
    generation: u32,
    node: Option<Node>,
}

/// A retained-mode widget tree with its interaction state.
pub struct Ui {
    slots: Vec<Slot>,
    free: Vec<u32>,
    root: WidgetId,
    theme: Theme,
    fonts: FontContext,
    size: Size,
    hovered: Option<WidgetId>,
    pressed: Option<(WidgetId, PointerButton)>,
    focused: Option<WidgetId>,
    focus_visible: bool,
    window_active: bool,
    pointer: Option<Point>,
    mods: Modifiers,
    last_click: Option<(f64, Point, WidgetId, u32)>,
    actions: Vec<Action>,
    needs_layout: bool,
    needs_redraw: bool,
    time: f64,
    /// Where text fields copy to and paste from.
    clipboard: Box<dyn Clipboard>,
}

impl fmt::Debug for Ui {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Ui")
            .field("nodes", &(self.slots.len() - self.free.len()))
            .field("size", &self.size)
            .field("hovered", &self.hovered)
            .field("focused", &self.focused)
            .finish_non_exhaustive()
    }
}

impl Ui {
    /// Creates a tree whose root is a full-size column.
    pub fn new(theme: Theme, fonts: FontContext) -> Self {
        let mut ui = Self {
            slots: Vec::new(),
            free: Vec::new(),
            root: WidgetId {
                index: 0,
                generation: 0,
            },
            theme,
            fonts,
            size: Size::new(800.0, 600.0),
            hovered: None,
            pressed: None,
            focused: None,
            focus_visible: false,
            window_active: true,
            pointer: None,
            mods: Modifiers::default(),
            last_click: None,
            actions: Vec::new(),
            needs_layout: true,
            needs_redraw: true,
            time: 0.0,
            clipboard: Box::new(MemoryClipboard::default()),
        };
        ui.root = ui.alloc(Node {
            widget: Box::new(Panel::new()),
            style: Style::column(),
            parent: None,
            children: Vec::new(),
            rect: Rect::ZERO,
            semantics: None,
        });
        ui
    }

    fn alloc(&mut self, node: Node) -> WidgetId {
        if let Some(index) = self.free.pop() {
            let slot = &mut self.slots[index as usize];
            slot.node = Some(node);
            WidgetId {
                index,
                generation: slot.generation,
            }
        } else {
            self.slots.push(Slot {
                generation: 0,
                node: Some(node),
            });
            WidgetId {
                index: (self.slots.len() - 1) as u32,
                generation: 0,
            }
        }
    }

    fn node(&self, id: WidgetId) -> Option<&Node> {
        self.slots
            .get(id.index as usize)
            .filter(|s| s.generation == id.generation)
            .and_then(|s| s.node.as_ref())
    }

    fn node_mut(&mut self, id: WidgetId) -> Option<&mut Node> {
        self.slots
            .get_mut(id.index as usize)
            .filter(|s| s.generation == id.generation)
            .and_then(|s| s.node.as_mut())
    }

    /// The root node.
    pub fn root(&self) -> WidgetId {
        self.root
    }

    /// Whether `id` refers to a live node.
    pub fn contains(&self, id: WidgetId) -> bool {
        self.node(id).is_some()
    }

    /// Adds `widget` as the last child of `parent`.
    ///
    /// # Panics
    ///
    /// Panics if `parent` is not a live node.
    pub fn add(&mut self, parent: WidgetId, widget: impl Widget, style: Style) -> WidgetId {
        let count = self.node(parent).expect("live parent").children.len();
        self.insert(parent, count, widget, style)
    }

    /// Inserts `widget` as child number `index` of `parent`.
    ///
    /// # Panics
    ///
    /// Panics if `parent` is not a live node.
    pub fn insert(
        &mut self,
        parent: WidgetId,
        index: usize,
        widget: impl Widget,
        style: Style,
    ) -> WidgetId {
        assert!(self.contains(parent), "live parent");
        let id = self.alloc(Node {
            widget: Box::new(widget),
            style,
            parent: Some(parent),
            children: Vec::new(),
            rect: Rect::ZERO,
            semantics: None,
        });
        let children = &mut self.node_mut(parent).expect("live parent").children;
        let index = index.min(children.len());
        children.insert(index, id);
        self.invalidate();
        id
    }

    /// Removes a node and its subtree. Removing the root is ignored.
    pub fn remove(&mut self, id: WidgetId) {
        if id == self.root || !self.contains(id) {
            return;
        }
        if let Some(parent) = self.node(id).and_then(|n| n.parent)
            && let Some(p) = self.node_mut(parent)
        {
            p.children.retain(|&c| c != id);
        }
        self.free_subtree(id);
        self.invalidate();
    }

    /// Removes all children of `id`.
    pub fn clear_children(&mut self, id: WidgetId) {
        let children = self
            .node_mut(id)
            .map(|n| std::mem::take(&mut n.children))
            .unwrap_or_default();
        for child in children {
            self.free_subtree(child);
        }
        self.invalidate();
    }

    fn free_subtree(&mut self, id: WidgetId) {
        let children = self
            .node(id)
            .map(|n| n.children.clone())
            .unwrap_or_default();
        for child in children {
            self.free_subtree(child);
        }
        if self.hovered == Some(id) {
            self.hovered = None;
        }
        if self.pressed.is_some_and(|(p, _)| p == id) {
            self.pressed = None;
        }
        if self.focused == Some(id) {
            self.focused = None;
        }
        let slot = &mut self.slots[id.index as usize];
        slot.node = None;
        slot.generation = slot.generation.wrapping_add(1);
        self.free.push(id.index);
    }

    /// Children of a node.
    pub fn children(&self, id: WidgetId) -> &[WidgetId] {
        self.node(id).map_or(&[], |n| n.children.as_slice())
    }

    /// Parent of a node.
    pub fn parent(&self, id: WidgetId) -> Option<WidgetId> {
        self.node(id).and_then(|n| n.parent)
    }

    /// Laid-out rectangle of a node (lays out first if needed).
    pub fn rect(&mut self, id: WidgetId) -> Rect {
        self.layout();
        self.node(id).map_or(Rect::ZERO, |n| n.rect)
    }

    /// The style of a node.
    pub fn style(&self, id: WidgetId) -> Option<&Style> {
        self.node(id).map(|n| &n.style)
    }

    /// Mutable access to the style of a node (marks layout dirty).
    pub fn style_mut(&mut self, id: WidgetId) -> Option<&mut Style> {
        self.invalidate();
        self.node_mut(id).map(|n| &mut n.style)
    }

    /// Typed access to a widget.
    pub fn widget<T: Widget>(&self, id: WidgetId) -> Option<&T> {
        self.node(id).and_then(|n| n.widget.as_any().downcast_ref())
    }

    /// Typed mutable access to a widget (marks layout and paint dirty).
    pub fn widget_mut<T: Widget>(&mut self, id: WidgetId) -> Option<&mut T> {
        self.invalidate();
        self.node_mut(id)
            .and_then(|n| n.widget.as_any_mut().downcast_mut())
    }

    /// Like [`Ui::widget_mut`], without invalidating layout and paint
    /// (for state that does not show, e.g. a background tab's page).
    pub fn widget_mut_quiet<T: Widget>(&mut self, id: WidgetId) -> Option<&mut T> {
        self.node_mut(id)
            .and_then(|n| n.widget.as_any_mut().downcast_mut())
    }

    /// Marks layout and paint dirty.
    pub fn invalidate(&mut self) {
        self.needs_layout = true;
        self.needs_redraw = true;
    }

    /// The theme.
    pub fn theme(&self) -> &Theme {
        &self.theme
    }

    /// Replaces the theme.
    pub fn set_theme(&mut self, theme: Theme) {
        self.theme = theme;
        self.invalidate();
    }

    /// The font context.
    pub fn fonts(&mut self) -> &mut FontContext {
        &mut self.fonts
    }

    /// Sets the viewport size (logical px).
    pub fn set_size(&mut self, size: Size) {
        if size != self.size {
            self.size = size;
            self.invalidate();
        }
    }

    /// Viewport size (logical px).
    pub fn size(&self) -> Size {
        self.size
    }

    /// Sets the current time in seconds (drives double clicks and animations).
    pub fn set_time(&mut self, time: f64) {
        self.time = time;
    }

    /// Current time in seconds.
    pub fn time(&self) -> f64 {
        self.time
    }

    /// Whether something changed since the last [`paint`](Self::paint).
    pub fn needs_redraw(&self) -> bool {
        self.needs_redraw
    }

    /// Requests a repaint.
    pub fn request_redraw(&mut self) {
        self.needs_redraw = true;
    }

    /// Time at which the focused widget wants to repaint (e.g. caret blink).
    pub fn next_frame(&self) -> Option<f64> {
        let id = self.focused?;
        self.node(id)?.widget.next_frame(self.time)
    }

    /// The hovered widget (deepest interactive widget under the pointer).
    pub fn hovered(&self) -> Option<WidgetId> {
        self.hovered
    }

    /// The focused widget.
    pub fn focused(&self) -> Option<WidgetId> {
        self.focused
    }

    /// Whether the focus was reached with the keyboard (shows a ring).
    pub fn focus_visible(&self) -> bool {
        self.focused.is_some() && self.focus_visible
    }

    /// Whether the window is active.
    pub fn window_active(&self) -> bool {
        self.window_active
    }

    /// Last known pointer position.
    pub fn pointer(&self) -> Option<Point> {
        self.pointer
    }

    /// Current modifier state.
    pub fn modifiers(&self) -> Modifiers {
        self.mods
    }

    /// Forgets the pointer press in progress: the release will not click
    /// (used when a press turns into a drag handled elsewhere).
    pub fn cancel_press(&mut self) {
        if self.pressed.take().is_some() {
            self.needs_redraw = true;
        }
    }

    /// Takes the actions emitted since the last call.
    pub fn take_actions(&mut self) -> Vec<Action> {
        std::mem::take(&mut self.actions)
    }

    /// Cursor for the hovered widget.
    pub fn cursor(&self) -> CursorKind {
        self.hovered
            .and_then(|id| self.node(id))
            .map_or(CursorKind::Default, |n| n.widget.cursor())
    }

    // ---------------------------------------------------------------- layout

    /// Lays out the tree if anything changed.
    pub fn layout(&mut self) {
        if !self.needs_layout {
            return;
        }
        self.needs_layout = false;
        let root = self.root;
        self.layout_node(root, Rect::from_origin_size(Point::ZERO, self.size));
    }

    fn measure(&mut self, id: WidgetId) -> Size {
        let Some(node) = self.node(id) else {
            return Size::ZERO;
        };
        let style = node.style;
        let children: Vec<WidgetId> = node
            .children
            .iter()
            .copied()
            .filter(|&c| self.node(c).is_some_and(|n| n.style.visible))
            .collect();
        let intrinsic = if children.is_empty() {
            let theme = &self.theme;
            let fonts = &mut self.fonts;
            let node = self.slots[id.index as usize]
                .node
                .as_mut()
                .expect("live node");
            node.widget.measure(&mut LayoutCx { fonts, theme })
        } else {
            let mut main = 0.0f32;
            let mut cross = 0.0f32;
            for (i, &c) in children.iter().enumerate() {
                let cs = self.node(c).map(|n| n.style).unwrap_or_default();
                let size = self.measure(c);
                let (m, x, mm, mx) = match style.direction {
                    Axis::Row => (
                        size.width,
                        size.height,
                        cs.margin.horizontal(),
                        cs.margin.vertical(),
                    ),
                    Axis::Column => (
                        size.height,
                        size.width,
                        cs.margin.vertical(),
                        cs.margin.horizontal(),
                    ),
                };
                main += m + mm + if i > 0 { style.gap } else { 0.0 };
                cross = cross.max(x + mx);
            }
            match style.direction {
                Axis::Row => Size::new(
                    main + style.padding.horizontal(),
                    cross + style.padding.vertical(),
                ),
                Axis::Column => Size::new(
                    cross + style.padding.horizontal(),
                    main + style.padding.vertical(),
                ),
            }
        };
        Size::new(
            match style.width {
                Length::Fixed(v) => v,
                _ => intrinsic.width,
            },
            match style.height {
                Length::Fixed(v) => v,
                _ => intrinsic.height,
            },
        )
    }

    fn layout_node(&mut self, id: WidgetId, rect: Rect) {
        let Some(node) = self.node_mut(id) else {
            return;
        };
        node.rect = rect;
        let style = node.style;
        let children: Vec<WidgetId> = node.children.clone();
        let children: Vec<(WidgetId, Style)> = children
            .into_iter()
            .filter_map(|c| self.node(c).map(|n| (c, n.style)))
            .filter(|(_, s)| s.visible)
            .collect();
        if children.is_empty() {
            return;
        }
        let content = rect.inset(style.padding);
        let row = style.direction == Axis::Row;
        let (main_len, cross_len) = if row {
            (content.width(), content.height())
        } else {
            (content.height(), content.width())
        };
        let main_of = |s: &Style| if row { s.width } else { s.height };
        let cross_of = |s: &Style| if row { s.height } else { s.width };
        let margin_main = |s: &Style| {
            if row {
                s.margin.horizontal()
            } else {
                s.margin.vertical()
            }
        };
        let margin_cross = |s: &Style| {
            if row {
                s.margin.vertical()
            } else {
                s.margin.horizontal()
            }
        };

        // Base sizes.
        let n = children.len();
        let mut sizes = vec![0.0f32; n];
        let mut measured = vec![None; n];
        let mut used = style.gap * (n.saturating_sub(1)) as f32;
        for (i, (c, s)) in children.iter().enumerate() {
            sizes[i] = match main_of(s) {
                Length::Fixed(v) => v,
                Length::Fit => {
                    let m = self.measure(*c);
                    measured[i] = Some(m);
                    if row { m.width } else { m.height }
                }
                Length::Flex(_) => s.min_main,
            };
            used += sizes[i] + margin_main(s);
        }

        // Flex distribution with min/max clamping.
        let mut remaining = main_len - used;
        let mut frozen: Vec<bool> = children
            .iter()
            .map(|(_, s)| !matches!(main_of(s), Length::Flex(_)))
            .collect();
        let has_flex = frozen.iter().any(|f| !f);
        if has_flex {
            // Flex items start from 0 (their min is re-applied by clamping).
            for (i, (_, s)) in children.iter().enumerate() {
                if !frozen[i] {
                    remaining += s.min_main;
                    sizes[i] = 0.0;
                }
            }
            loop {
                let grow: f32 = children
                    .iter()
                    .enumerate()
                    .filter(|(i, _)| !frozen[*i])
                    .map(|(_, (_, s))| match main_of(s) {
                        Length::Flex(g) => g.max(0.0),
                        _ => 0.0,
                    })
                    .sum();
                if grow <= 0.0 {
                    break;
                }
                let available = remaining.max(0.0);
                let mut changed = false;
                for (i, (_, s)) in children.iter().enumerate() {
                    if frozen[i] {
                        continue;
                    }
                    let g = match main_of(s) {
                        Length::Flex(g) => g.max(0.0),
                        _ => 0.0,
                    };
                    let share = available * g / grow;
                    let clamped = share.clamp(s.min_main, s.max_main.max(s.min_main));
                    if (clamped - share).abs() > 0.001 {
                        sizes[i] = clamped;
                        frozen[i] = true;
                        remaining -= clamped;
                        changed = true;
                    }
                }
                if !changed {
                    for (i, (_, s)) in children.iter().enumerate() {
                        if !frozen[i] {
                            let g = match main_of(s) {
                                Length::Flex(g) => g.max(0.0),
                                _ => 0.0,
                            };
                            sizes[i] = available * g / grow;
                        }
                    }
                    remaining = 0.0;
                    break;
                }
            }
        }
        let leftover = remaining.max(0.0);
        let mut cursor = match (has_flex, style.justify) {
            (false, Justify::Center) => leftover / 2.0,
            (false, Justify::End) => leftover,
            _ => 0.0,
        };

        for (i, (c, s)) in children.iter().enumerate() {
            let cross = match cross_of(s) {
                Length::Fixed(v) => v,
                Length::Flex(_) => cross_len - margin_cross(s),
                Length::Fit => {
                    let m = measured[i].unwrap_or_else(|| self.measure(*c));
                    if row { m.height } else { m.width }
                }
            };
            let (m_start, m_end, c_start, c_end) = if row {
                (s.margin.left, s.margin.right, s.margin.top, s.margin.bottom)
            } else {
                (s.margin.top, s.margin.bottom, s.margin.left, s.margin.right)
            };
            let free_cross = cross_len - cross - c_start - c_end;
            let cross_pos = match s.align_self.unwrap_or(style.align) {
                Align::Start => c_start,
                Align::Center => c_start + free_cross / 2.0,
                Align::End => c_start + free_cross,
            };
            let main_pos = cursor + m_start;
            let child_rect = if row {
                Rect::from_xywh(
                    content.x0 + main_pos,
                    content.y0 + cross_pos,
                    sizes[i],
                    cross,
                )
            } else {
                Rect::from_xywh(
                    content.x0 + cross_pos,
                    content.y0 + main_pos,
                    cross,
                    sizes[i],
                )
            };
            self.layout_node(*c, child_rect.translate(s.offset));
            cursor += m_start + sizes[i] + m_end + style.gap;
        }
    }

    // ----------------------------------------------------------- hit testing

    /// The deepest interactive widget at `pos`.
    pub fn hit_test(&mut self, pos: Point) -> Option<WidgetId> {
        self.layout();
        self.hit_node(self.root, pos)
    }

    fn hit_node(&self, id: WidgetId, pos: Point) -> Option<WidgetId> {
        let node = self.node(id)?;
        if !node.style.visible {
            return None;
        }
        let inside = node.rect.contains(pos);
        if node.style.clip && !inside {
            return None;
        }
        for child in self.paint_order(&node.children).into_iter().rev() {
            if let Some(hit) = self.hit_node(child, pos) {
                return Some(hit);
            }
        }
        (inside && node.widget.interactive()).then_some(id)
    }

    /// `children` in painting order: raised nodes (see [`Style::raised`])
    /// after the others, each group in tree order.
    fn paint_order(&self, children: &[WidgetId]) -> Vec<WidgetId> {
        let raised = |c: &WidgetId| self.node(*c).is_some_and(|n| n.style.raised);
        let mut order: Vec<WidgetId> = children.iter().copied().filter(|c| !raised(c)).collect();
        order.extend(children.iter().copied().filter(raised));
        order
    }

    /// Whether `ancestor` is `id` or one of its ancestors.
    pub fn is_ancestor_or_self(&self, ancestor: WidgetId, mut id: WidgetId) -> bool {
        loop {
            if id == ancestor {
                return true;
            }
            match self.parent(id) {
                Some(p) => id = p,
                None => return false,
            }
        }
    }

    fn state_of(&self, id: WidgetId) -> WidgetState {
        let hovered = self
            .hovered
            .is_some_and(|h| self.is_ancestor_or_self(id, h));
        let hot = self.hovered == Some(id);
        WidgetState {
            hovered,
            hot,
            pressed: self
                .pressed
                .is_some_and(|(p, b)| p == id && b == PointerButton::Primary)
                && hot,
            focused: self.focused == Some(id),
            focus_visible: self.focused == Some(id) && self.focus_visible,
            window_active: self.window_active,
        }
    }

    // ----------------------------------------------------------------- focus

    /// Installs the clipboard text fields use (the system clipboard).
    pub fn set_clipboard(&mut self, clipboard: Box<dyn Clipboard>) {
        self.clipboard = clipboard;
    }

    /// The clipboard.
    pub fn clipboard(&mut self) -> &mut dyn Clipboard {
        &mut *self.clipboard
    }

    /// Delivers `event` to widget `id` (as if it had happened to it, e.g.
    /// a key routed by the application); returns whether it was handled.
    pub fn send_event(&mut self, id: WidgetId, event: &WidgetEvent) -> bool {
        let handled = self.dispatch(id, event);
        self.needs_redraw = true;
        handled
    }

    /// Moves keyboard focus to `id` (if focusable).
    pub fn focus(&mut self, id: WidgetId) {
        self.set_focus(Some(id), false);
    }

    /// Clears keyboard focus.
    pub fn blur(&mut self) {
        self.set_focus(None, false);
    }

    fn set_focus(&mut self, id: Option<WidgetId>, by_pointer: bool) {
        let id = id.filter(|&i| self.node(i).is_some_and(|n| n.widget.focusable()));
        if id == self.focused {
            return;
        }
        if let Some(old) = self.focused.take() {
            self.dispatch(old, &WidgetEvent::FocusLost);
        }
        self.focused = id;
        self.focus_visible = id.is_some() && !by_pointer;
        if let Some(new) = id {
            self.dispatch(new, &WidgetEvent::FocusGained { by_pointer });
        }
        self.needs_redraw = true;
    }

    fn focus_order(&self, id: WidgetId, out: &mut Vec<WidgetId>) {
        let Some(node) = self.node(id) else { return };
        if !node.style.visible {
            return;
        }
        if node.widget.tab_stop() && !node.semantics.as_ref().is_some_and(|s| s.disabled) {
            out.push(id);
        }
        for &c in &node.children {
            self.focus_order(c, out);
        }
    }

    /// The Tab stops under `scope`, in tree order (visible, focusable).
    pub fn tab_stops(&self, scope: WidgetId) -> Vec<WidgetId> {
        let mut order = Vec::new();
        self.focus_order(scope, &mut order);
        order
    }

    /// Whether `id` and its ancestors are visible.
    pub fn is_shown(&self, mut id: WidgetId) -> bool {
        loop {
            match self.node(id) {
                Some(n) if n.style.visible => {}
                _ => return false,
            }
            match self.parent(id) {
                Some(p) => id = p,
                None => return true,
            }
        }
    }

    /// Moves keyboard focus to `id` as if reached with the keyboard (with a
    /// focus ring). Returns whether it took focus.
    pub fn focus_with_keyboard(&mut self, id: WidgetId) -> bool {
        self.set_focus(Some(id), false);
        self.focused == Some(id)
    }

    /// Moves focus to the next (or previous) focusable widget.
    pub fn focus_next(&mut self, backwards: bool) {
        let mut order = Vec::new();
        self.focus_order(self.root, &mut order);
        if order.is_empty() {
            return;
        }
        let pos = self
            .focused
            .and_then(|f| order.iter().position(|&o| o == f));
        let next = match (pos, backwards) {
            (None, false) => 0,
            (None, true) => order.len() - 1,
            (Some(p), false) => (p + 1) % order.len(),
            (Some(p), true) => (p + order.len() - 1) % order.len(),
        };
        self.set_focus(Some(order[next]), false);
    }

    // -------------------------------------------------------------- dispatch

    fn dispatch(&mut self, id: WidgetId, event: &WidgetEvent) -> bool {
        let state = self.state_of(id);
        let theme = &self.theme;
        let fonts = &mut self.fonts;
        let clipboard = &mut *self.clipboard;
        let Some(node) = self
            .slots
            .get_mut(id.index as usize)
            .filter(|s| s.generation == id.generation)
            .and_then(|s| s.node.as_mut())
        else {
            return false;
        };
        let mut cx = EventCx {
            fonts,
            theme,
            rect: node.rect,
            state,
            time: self.time,
            id,
            actions: &mut self.actions,
            clipboard,
            redraw: false,
        };
        let handled = node.widget.event(&mut cx, event);
        let redraw = cx.redraw;
        if redraw {
            self.needs_redraw = true;
            self.needs_layout = true;
        }
        handled
    }

    fn update_hover(&mut self) {
        let new = self.pointer.and_then(|p| self.hit_test(p));
        if new != self.hovered {
            self.hovered = new;
            self.needs_redraw = true;
        }
    }

    /// Re-runs hit testing at the last pointer position (after tree changes).
    pub fn refresh_hover(&mut self) {
        self.update_hover();
    }

    /// Handles an input event. Returns `true` if a widget consumed it.
    pub fn handle(&mut self, event: &InputEvent) -> bool {
        self.layout();
        match event {
            InputEvent::PointerMove(pos) => {
                self.pointer = Some(*pos);
                self.update_hover();
                let target = self.pressed.map(|(p, _)| p).or(self.hovered);
                if let Some(t) = target {
                    return self.dispatch(
                        t,
                        &WidgetEvent::PointerMove {
                            pos: *pos,
                            mods: self.mods,
                        },
                    );
                }
                false
            }
            InputEvent::PointerDown { pos, button } => {
                self.pointer = Some(*pos);
                self.update_hover();
                let target = self.hovered;
                let click_count = match (self.last_click, target) {
                    (Some((t, p, w, n)), Some(tg))
                        if w == tg
                            && self.time - t < DOUBLE_CLICK_TIME
                            && (p.x - pos.x).abs() <= DOUBLE_CLICK_DISTANCE
                            && (p.y - pos.y).abs() <= DOUBLE_CLICK_DISTANCE =>
                    {
                        n + 1
                    }
                    _ => 1,
                };
                if *button == PointerButton::Primary {
                    if let Some(t) = target {
                        self.last_click = Some((self.time, *pos, t, click_count));
                    }
                    let focus =
                        target.filter(|&t| self.node(t).is_some_and(|n| n.widget.focus_on_click()));
                    self.set_focus(focus, true);
                }
                self.needs_redraw = true;
                if let Some(t) = target {
                    self.pressed = Some((t, *button));
                    return self.dispatch(
                        t,
                        &WidgetEvent::PointerDown {
                            pos: *pos,
                            button: *button,
                            click_count,
                            mods: self.mods,
                        },
                    );
                }
                false
            }
            InputEvent::PointerUp { pos, button } => {
                self.pointer = Some(*pos);
                self.update_hover();
                let Some((pressed, pressed_button)) = self.pressed else {
                    return false;
                };
                if pressed_button != *button {
                    return false;
                }
                self.pressed = None;
                self.needs_redraw = true;
                let mut handled = self.dispatch(
                    pressed,
                    &WidgetEvent::PointerUp {
                        pos: *pos,
                        button: *button,
                    },
                );
                if self.hovered == Some(pressed) {
                    match button {
                        PointerButton::Primary => {
                            handled |= self.dispatch(pressed, &WidgetEvent::Click);
                            self.actions.push(Action {
                                source: pressed,
                                kind: ActionKind::Click,
                            });
                        }
                        PointerButton::Middle => self.actions.push(Action {
                            source: pressed,
                            kind: ActionKind::MiddleClick,
                        }),
                        _ => {}
                    }
                }
                handled
            }
            InputEvent::PointerLeave => {
                self.pointer = None;
                if self.hovered.take().is_some() {
                    self.needs_redraw = true;
                }
                false
            }
            InputEvent::Modifiers(mods) => {
                self.mods = *mods;
                false
            }
            InputEvent::Key(key) => {
                self.mods = key.mods;
                if let Some(f) = self.focused
                    && self.dispatch(f, &WidgetEvent::Key(key.clone()))
                {
                    return true;
                }
                match &key.key {
                    Key::Named(NamedKey::Tab) if !key.mods.ctrl && !key.mods.alt => {
                        self.focus_next(key.mods.shift);
                        true
                    }
                    Key::Named(NamedKey::Enter | NamedKey::Space) => {
                        if let Some(f) = self.focused {
                            self.dispatch(f, &WidgetEvent::Click);
                            self.actions.push(Action {
                                source: f,
                                kind: ActionKind::Click,
                            });
                            true
                        } else {
                            false
                        }
                    }
                    Key::Named(NamedKey::Escape) if self.focused.is_some() => {
                        self.blur();
                        true
                    }
                    _ => false,
                }
            }
            InputEvent::Text(text) => match self.focused {
                Some(f) => self.dispatch(f, &WidgetEvent::Text(text.clone())),
                None => false,
            },
            InputEvent::WindowFocus(active) => {
                self.window_active = *active;
                self.needs_redraw = true;
                false
            }
            InputEvent::Wheel { .. } | InputEvent::KeyUp(_) => false,
        }
    }

    // ----------------------------------------------------------------- paint

    /// Lays out (if needed) and paints the whole tree.
    pub fn paint(&mut self) -> DisplayList {
        self.layout();
        let mut list = DisplayList::new();
        let root = self.root;
        self.paint_node(root, &mut list);
        self.needs_redraw = false;
        list
    }

    fn paint_node(&mut self, id: WidgetId, list: &mut DisplayList) {
        let state = self.state_of(id);
        let (rect, clip, children) = match self.node(id) {
            Some(n) if n.style.visible => (n.rect, n.style.clip, self.paint_order(&n.children)),
            _ => return,
        };
        {
            let theme = &self.theme;
            let fonts = &mut self.fonts;
            let node = self.slots[id.index as usize]
                .node
                .as_mut()
                .expect("live node");
            node.widget.paint(&mut PaintCx {
                list,
                fonts,
                theme,
                rect,
                state,
                time: self.time,
            });
        }
        if clip {
            list.push_clip(Shape::Rect(rect));
        }
        for child in children {
            self.paint_node(child, list);
        }
        if clip {
            list.pop();
        }
        let theme = &self.theme;
        let fonts = &mut self.fonts;
        let node = self.slots[id.index as usize]
            .node
            .as_mut()
            .expect("live node");
        node.widget.paint_over(&mut PaintCx {
            list,
            fonts,
            theme,
            rect,
            state,
            time: self.time,
        });
    }
}

impl Ui {
    /// Sets (or with `None` clears) the accessibility annotation of a
    /// node: role and name for containers and icon-only buttons. It is
    /// combined with the widget's own [`Widget::semantics`] (the
    /// annotation wins field by field).
    pub fn set_semantics(&mut self, id: WidgetId, semantics: Option<Semantics>) {
        if let Some(n) = self.node_mut(id) {
            n.semantics = semantics;
        }
    }

    /// The annotation of a node.
    pub fn semantics_mut(&mut self, id: WidgetId) -> Option<&mut Semantics> {
        self.node_mut(id)?.semantics.as_mut()
    }

    /// The widget of an AccessKit node id (see [`Ui::access_id`]).
    pub fn widget_of_access_id(&self, node: accesskit::NodeId) -> Option<WidgetId> {
        if node.0 & crate::access::UI_NODE_BASE == 0 {
            return None;
        }
        let index = node.0 as u32;
        let generation = ((node.0 >> 32) & 0x3fff_ffff) as u32;
        let slot = self.slots.get(index as usize)?;
        let id = WidgetId {
            index,
            generation: slot.generation,
        };
        (slot.generation & 0x3fff_ffff == generation && slot.node.is_some()).then_some(id)
    }

    fn merged_semantics(&self, id: WidgetId) -> Option<Semantics> {
        let node = self.node(id)?;
        match (node.semantics.clone(), node.widget.semantics()) {
            (Some(a), Some(w)) => Some(a.or(w)),
            (a, w) => a.or(w),
        }
    }

    /// The AccessKit nodes of the visible widgets with semantics (widgets
    /// without are flattened away) and the ids of the top-level ones.
    /// Bounds are logical px in window coordinates.
    pub fn accessibility_nodes(
        &mut self,
    ) -> (
        Vec<accesskit::NodeId>,
        Vec<(accesskit::NodeId, accesskit::Node)>,
    ) {
        self.layout();
        let mut out = Vec::new();
        let top = self.access_children(self.root, &mut out);
        (top, out)
    }

    fn access_children(
        &self,
        id: WidgetId,
        out: &mut Vec<(accesskit::NodeId, accesskit::Node)>,
    ) -> Vec<accesskit::NodeId> {
        let mut ids = Vec::new();
        let Some(node) = self.node(id) else {
            return ids;
        };
        for &c in &node.children {
            let Some(child) = self.node(c) else { continue };
            if !child.style.visible {
                continue;
            }
            match self.merged_semantics(c) {
                Some(s) if s.hidden => {}
                Some(s) => {
                    let aid = self.access_id(c);
                    let mut n = crate::access::node_for(
                        s,
                        child.rect,
                        child.widget.focusable(),
                        child.widget.interactive(),
                    );
                    n.set_children(self.access_children(c, out));
                    out.push((aid, n));
                    ids.push(aid);
                }
                None => ids.extend(self.access_children(c, out)),
            }
        }
        ids
    }

    /// Performs an assistive technology's action on a widget: `Click`
    /// (the widget's click, as Enter would), `Focus`, `SetValue` on text
    /// fields (emits [`ActionKind::TextChanged`]). Returns whether the
    /// widget exists.
    pub fn accessibility_action(
        &mut self,
        id: WidgetId,
        action: accesskit::Action,
        data: Option<&accesskit::ActionData>,
    ) -> bool {
        if !self.contains(id) {
            return false;
        }
        match action {
            accesskit::Action::Click | accesskit::Action::Expand | accesskit::Action::Collapse => {
                self.dispatch(id, &WidgetEvent::Click);
                self.actions.push(Action {
                    source: id,
                    kind: ActionKind::Click,
                });
            }
            accesskit::Action::Focus => self.set_focus(Some(id), false),
            accesskit::Action::SetValue => {
                if let Some(accesskit::ActionData::Value(v)) = data
                    && let Some(f) = self.widget_mut::<crate::widgets::TextField>(id)
                {
                    f.set_text(v.to_string());
                    let text = f.text().to_owned();
                    self.actions.push(Action {
                        source: id,
                        kind: ActionKind::TextChanged(text),
                    });
                }
            }
            _ => {}
        }
        self.needs_redraw = true;
        true
    }
}
