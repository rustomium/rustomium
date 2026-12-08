//! Single-line editable text field (used for the omnibox): caret,
//! selection, keyboard editing, clipboard (Ctrl+C/X/V, Ctrl+A) and undo
//! (Ctrl+Z, Ctrl+Y / Ctrl+Shift+Z).

use rustomium_gfx::{CornerRadii, Point, Rect, Shape, Size};
use rustomium_text::{FontWeight, ShapedText, segment};

use crate::clipboard::{Clipboard, sanitize_single_line};
use crate::event::{CursorKind, Key, NamedKey, PointerButton};
use crate::icons::{Icon, draw_icon};
use crate::impl_as_any;
use crate::widget::{ActionKind, EventCx, LayoutCx, PaintCx, Widget, WidgetEvent};
use crate::widgets::baseline_in;

const BLINK_HALF_PERIOD: f64 = 0.53;
/// What a password field shows for each character.
const BULLET: char = '\u{2022}';
/// Most undo steps kept.
const UNDO_LIMIT: usize = 100;

/// An editing command (keyboard shortcuts, context menus).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EditCommand {
    /// Undo the last edit.
    Undo,
    /// Redo the last undone edit.
    Redo,
    /// Copy the selection and delete it.
    Cut,
    /// Copy the selection.
    Copy,
    /// Replace the selection with the clipboard text (cleaned for one line).
    Paste,
    /// Delete the selection.
    Delete,
    /// Select the whole text.
    SelectAll,
}

/// The state an undo step restores.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Snapshot {
    text: String,
    caret: usize,
    anchor: usize,
}

/// Kinds of edits; consecutive typing (or deleting) is one undo step.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum EditKind {
    Typing,
    Deleting,
    Other,
}

/// A single-line text field with caret, selection and keyboard editing.
#[derive(Debug, Clone)]
pub struct TextField {
    text: String,
    caret: usize,
    anchor: usize,
    /// Placeholder shown when empty.
    pub placeholder: String,
    /// Icon drawn at the start of the field.
    pub leading_icon: Option<Icon>,
    /// Icon drawn at the end of the field.
    pub trailing_icon: Option<Icon>,
    /// The trailing icon is "on" (drawn in the accent colour, e.g. a
    /// bookmarked page's star). Clicking the icon emits a click action.
    pub trailing_active: bool,
    /// The trailing icon was pressed ([`TextField::take_trailing_click`]).
    trailing_clicked: bool,
    /// Font size.
    pub size: f32,
    /// A password field: the text shows as bullets.
    pub secret: bool,
    committed: String,
    scroll: f32,
    focused: bool,
    dragging: bool,
    focus_click: bool,
    activity: f64,
    undo: Vec<Snapshot>,
    redo: Vec<Snapshot>,
    /// The kind of the last edit, while further edits of that kind join
    /// its undo step.
    coalesce: Option<EditKind>,
}

impl TextField {
    /// An empty field.
    pub fn new() -> Self {
        Self {
            text: String::new(),
            caret: 0,
            anchor: 0,
            placeholder: String::new(),
            leading_icon: None,
            trailing_icon: None,
            trailing_active: false,
            trailing_clicked: false,
            size: 14.0,
            secret: false,
            committed: String::new(),
            scroll: 0.0,
            focused: false,
            dragging: false,
            focus_click: false,
            activity: 0.0,
            undo: Vec::new(),
            redo: Vec::new(),
            coalesce: None,
        }
    }

    /// Sets the placeholder.
    pub fn placeholder(mut self, text: impl Into<String>) -> Self {
        self.placeholder = text.into();
        self
    }

    /// Makes it a password field (the text shows as bullets).
    pub fn secret(mut self) -> Self {
        self.secret = true;
        self
    }

    /// The text as shown: bullets for a password field.
    fn display_text(&self) -> std::borrow::Cow<'_, str> {
        if self.secret {
            std::borrow::Cow::Owned(BULLET.to_string().repeat(self.text.chars().count()))
        } else {
            std::borrow::Cow::Borrowed(&self.text)
        }
    }

    /// A byte offset into the text as an offset into the shown text.
    fn shown_offset(&self, offset: usize) -> usize {
        if self.secret {
            self.text[..offset.min(self.text.len())].chars().count() * BULLET.len_utf8()
        } else {
            offset
        }
    }

    /// An offset into the shown text as a byte offset into the text.
    fn text_offset(&self, offset: usize) -> usize {
        if self.secret {
            let n = offset / BULLET.len_utf8();
            self.text
                .char_indices()
                .nth(n)
                .map_or(self.text.len(), |(i, _)| i)
        } else {
            offset
        }
    }

    /// Sets the leading icon.
    pub fn leading_icon(mut self, icon: Icon) -> Self {
        self.leading_icon = Some(icon);
        self
    }

    /// Whether the field's `Click` came from its trailing icon (true once
    /// per press; the field also clicks on every release, like any
    /// widget, and that is no press on the icon).
    pub fn take_trailing_click(&mut self) -> bool {
        std::mem::take(&mut self.trailing_clicked)
    }

    /// Sets the trailing icon.
    pub fn trailing_icon(mut self, icon: Icon) -> Self {
        self.trailing_icon = Some(icon);
        self
    }

    /// The current text.
    pub fn text(&self) -> &str {
        &self.text
    }

    /// Replaces the text (caret to the end, no selection) and makes it the
    /// value restored by Escape; forgets the undo history.
    pub fn set_text(&mut self, text: impl Into<String>) {
        self.text = text.into();
        self.committed = self.text.clone();
        self.caret = self.text.len();
        self.anchor = self.caret;
        self.scroll = 0.0;
        self.undo.clear();
        self.redo.clear();
        self.coalesce = None;
    }

    /// Shows `text` with the selection `anchor..caret` (clamped) without
    /// making it an edit: the undo history and the value restored by
    /// Escape stay (the omnibox's inline completion and suggestion
    /// previews).
    pub fn set_edit_text(&mut self, text: impl Into<String>, anchor: usize, caret: usize) {
        self.text = text.into();
        self.anchor = self.clamp(anchor);
        self.caret = self.clamp(caret);
        self.coalesce = None;
    }

    /// The value Escape restores (the last submitted or set text).
    pub fn committed(&self) -> &str {
        &self.committed
    }

    /// Whether some text is selected.
    pub fn has_selection(&self) -> bool {
        self.caret != self.anchor
    }

    /// The selected text, if any.
    pub fn selected_text(&self) -> Option<&str> {
        let sel = self.selection();
        (!sel.is_empty()).then(|| &self.text[sel])
    }

    /// Whether there is an edit to undo.
    pub fn can_undo(&self) -> bool {
        !self.undo.is_empty()
    }

    /// Whether there is an undone edit to redo.
    pub fn can_redo(&self) -> bool {
        !self.redo.is_empty()
    }

    /// Whether `command` would do something now (`clipboard_has_text`:
    /// the clipboard holds text, for Paste). Copy and Cut are never
    /// available in a password field.
    pub fn can(&self, command: EditCommand, clipboard_has_text: bool) -> bool {
        match command {
            EditCommand::Undo => self.can_undo(),
            EditCommand::Redo => self.can_redo(),
            EditCommand::Cut | EditCommand::Copy => self.has_selection() && !self.secret,
            EditCommand::Delete => self.has_selection(),
            EditCommand::Paste => clipboard_has_text,
            EditCommand::SelectAll => {
                !self.text.is_empty() && self.selection() != (0..self.text.len())
            }
        }
    }

    /// Performs `command`; returns whether the text changed.
    pub fn apply(&mut self, command: EditCommand, clipboard: &mut dyn Clipboard) -> bool {
        let before = self.text.clone();
        match command {
            EditCommand::Undo => {
                self.undo_step();
            }
            EditCommand::Redo => {
                self.redo_step();
            }
            EditCommand::Copy => {
                if let Some(t) = self.selected_text().filter(|_| !self.secret) {
                    clipboard.write_text(t);
                }
            }
            EditCommand::Cut => {
                if let Some(t) = self.selected_text().filter(|_| !self.secret) {
                    clipboard.write_text(t);
                    self.edit(EditKind::Other, "");
                }
            }
            EditCommand::Paste => {
                if let Some(text) = clipboard.read_text() {
                    self.paste(&text);
                }
            }
            EditCommand::Delete => {
                if self.has_selection() {
                    self.edit(EditKind::Other, "");
                }
            }
            EditCommand::SelectAll => self.select_all(),
        }
        self.text != before
    }

    /// Pastes `text` (cleaned for one line: see
    /// [`sanitize_single_line`]) over the selection, as one undo step.
    pub fn paste(&mut self, text: &str) {
        let clean = sanitize_single_line(text);
        if clean.is_empty() && !self.has_selection() {
            return;
        }
        self.edit(EditKind::Other, &clean);
    }

    /// Replaces the selection with `with`, recording an undo step (joined
    /// to the previous one for consecutive typing or deleting).
    fn edit(&mut self, kind: EditKind, with: &str) {
        if kind == EditKind::Other || self.coalesce != Some(kind) {
            self.undo.push(Snapshot {
                text: self.text.clone(),
                caret: self.caret,
                anchor: self.anchor,
            });
            if self.undo.len() > UNDO_LIMIT {
                self.undo.remove(0);
            }
        }
        self.redo.clear();
        self.replace_selection(with);
        self.coalesce = (kind != EditKind::Other).then_some(kind);
    }

    fn snapshot(&self) -> Snapshot {
        Snapshot {
            text: self.text.clone(),
            caret: self.caret,
            anchor: self.anchor,
        }
    }

    fn restore(&mut self, s: Snapshot) {
        self.text = s.text;
        self.anchor = self.clamp(s.anchor);
        self.caret = self.clamp(s.caret);
        self.coalesce = None;
    }

    fn undo_step(&mut self) -> bool {
        let Some(s) = self.undo.pop() else {
            return false;
        };
        self.redo.push(self.snapshot());
        self.restore(s);
        true
    }

    fn redo_step(&mut self) -> bool {
        let Some(s) = self.redo.pop() else {
            return false;
        };
        self.undo.push(self.snapshot());
        self.restore(s);
        true
    }

    /// Selected byte range (may be empty).
    pub fn selection(&self) -> std::ops::Range<usize> {
        self.caret.min(self.anchor)..self.caret.max(self.anchor)
    }

    /// Caret byte offset.
    pub fn caret(&self) -> usize {
        self.caret
    }

    /// Selects the whole text.
    pub fn select_all(&mut self) {
        self.anchor = 0;
        self.caret = self.text.len();
    }

    /// Sets the selection (`anchor..caret`, clamped to char boundaries).
    pub fn set_selection(&mut self, anchor: usize, caret: usize) {
        self.anchor = self.clamp(anchor);
        self.caret = self.clamp(caret);
    }

    fn clamp(&self, mut i: usize) -> usize {
        i = i.min(self.text.len());
        while !self.text.is_char_boundary(i) {
            i -= 1;
        }
        i
    }

    fn text_rect(&self, rect: Rect) -> Rect {
        let left = if self.leading_icon.is_some() {
            40.0
        } else {
            16.0
        };
        let right = if self.trailing_icon.is_some() {
            40.0
        } else {
            16.0
        };
        Rect::new(
            rect.x0 + left,
            rect.y0,
            (rect.x1 - right).max(rect.x0 + left),
            rect.y1,
        )
    }

    fn shaped(
        &self,
        cx_fonts: &mut rustomium_text::FontContext,
        theme: &crate::Theme,
    ) -> ShapedText {
        let style = theme.text_style(self.size, FontWeight::NORMAL);
        cx_fonts.shape(&self.display_text(), &style)
    }

    fn replace_selection(&mut self, with: &str) {
        let sel = self.selection();
        self.text.replace_range(sel.clone(), with);
        self.caret = sel.start + with.len();
        self.anchor = self.caret;
    }

    fn move_caret(&mut self, to: usize, extend: bool) {
        self.coalesce = None;
        self.caret = self.clamp(to);
        if !extend {
            self.anchor = self.caret;
        }
    }

    fn offset_at(&self, cx: &mut EventCx<'_>, pos: Point) -> usize {
        let shaped = self.shaped(cx.fonts, cx.theme);
        let tr = self.text_rect(cx.rect);
        let hit = self.text_offset(shaped.hit_test(pos.x - tr.x0 + self.scroll));
        // Snap to a grapheme boundary.
        let bounds = segment::grapheme_boundaries(&self.text);
        bounds
            .iter()
            .copied()
            .min_by_key(|b| b.abs_diff(hit))
            .unwrap_or(0)
    }

    fn handle_key(&mut self, cx: &mut EventCx<'_>, key: &crate::KeyEvent) -> bool {
        let mods = key.mods;
        let text_before = self.text.clone();
        let sel = self.selection();
        match &key.key {
            Key::Named(NamedKey::ArrowLeft) => {
                let to = if !sel.is_empty() && !mods.shift {
                    sel.start
                } else if mods.word() {
                    segment::prev_word_boundary(&self.text, self.caret)
                } else {
                    segment::prev_grapheme_boundary(&self.text, self.caret)
                };
                self.move_caret(to, mods.shift);
            }
            Key::Named(NamedKey::ArrowRight) => {
                let to = if !sel.is_empty() && !mods.shift {
                    sel.end
                } else if mods.word() {
                    segment::next_word_boundary(&self.text, self.caret)
                } else {
                    segment::next_grapheme_boundary(&self.text, self.caret)
                };
                self.move_caret(to, mods.shift);
            }
            Key::Named(NamedKey::Home | NamedKey::ArrowUp) => self.move_caret(0, mods.shift),
            Key::Named(NamedKey::End | NamedKey::ArrowDown) => {
                self.move_caret(self.text.len(), mods.shift);
            }
            Key::Named(NamedKey::Backspace) => {
                if sel.is_empty() {
                    let from = if mods.word() {
                        segment::prev_word_boundary(&self.text, self.caret)
                    } else {
                        segment::prev_grapheme_boundary(&self.text, self.caret)
                    };
                    self.anchor = from;
                }
                if self.has_selection() {
                    self.edit(EditKind::Deleting, "");
                }
            }
            Key::Named(NamedKey::Delete) => {
                if sel.is_empty() {
                    let to = if mods.word() {
                        segment::next_word_boundary(&self.text, self.caret)
                    } else {
                        segment::next_grapheme_boundary(&self.text, self.caret)
                    };
                    self.anchor = to;
                }
                if self.has_selection() {
                    self.edit(EditKind::Deleting, "");
                }
            }
            Key::Named(NamedKey::Enter) => {
                self.committed = self.text.clone();
                cx.emit(ActionKind::Submit(self.text.clone()));
            }
            Key::Named(NamedKey::Escape) => {
                if self.text == self.committed {
                    return false;
                }
                let before = self.snapshot();
                self.undo.push(before);
                self.redo.clear();
                self.coalesce = None;
                self.text = self.committed.clone();
                self.select_all();
                cx.emit(ActionKind::Cancel);
                cx.emit(ActionKind::TextChanged(self.text.clone()));
            }
            Key::Character(_) if mods.command() && !mods.alt => {
                let command = if key.is_char('a') && !mods.shift {
                    EditCommand::SelectAll
                } else if key.is_char('c') && !mods.shift {
                    EditCommand::Copy
                } else if key.is_char('x') && !mods.shift {
                    EditCommand::Cut
                } else if key.is_char('v') && !mods.shift {
                    EditCommand::Paste
                } else if key.is_char('z') && !mods.shift {
                    EditCommand::Undo
                } else if key.is_char('z') || key.is_char('y') && !mods.shift {
                    EditCommand::Redo
                } else {
                    return false;
                };
                self.apply(command, cx.clipboard);
            }
            Key::Character(_) | Key::Named(NamedKey::Space) => {
                if mods.ctrl || mods.meta || mods.alt && cfg!(not(target_os = "macos")) {
                    return false;
                }
                let Some(text) = key.text.as_deref().or(match &key.key {
                    Key::Named(NamedKey::Space) => Some(" "),
                    _ => None,
                }) else {
                    return false;
                };
                let text: String = text.chars().filter(|c| !c.is_control()).collect();
                if text.is_empty() {
                    return false;
                }
                self.edit(EditKind::Typing, &text);
            }
            _ => return false,
        }
        if self.text != text_before {
            cx.emit(ActionKind::TextChanged(self.text.clone()));
        }
        self.activity = cx.time;
        cx.request_redraw();
        true
    }
}

impl Default for TextField {
    fn default() -> Self {
        Self::new()
    }
}

impl Widget for TextField {
    fn measure(&mut self, cx: &mut LayoutCx<'_>) -> Size {
        Size::new(200.0, cx.theme.metrics.field_height)
    }

    fn paint(&mut self, cx: &mut PaintCx<'_>) {
        let p = cx.theme.palette;
        let r = cx.rect;
        let radius = r.height() / 2.0;
        let bg = if cx.state.focused {
            p.field_focused
        } else if cx.state.hovered {
            p.field_hover
        } else {
            p.field
        };
        cx.list.fill_rounded_rect(r, radius, bg);
        if cx.state.focused {
            cx.list.uniform_border(
                r,
                CornerRadii::uniform(radius),
                cx.theme.metrics.focus_ring,
                p.accent,
            );
        }
        if let Some(icon) = self.leading_icon {
            let c = Point::new(r.x0 + 22.0, r.center().y);
            draw_icon(
                cx.list,
                icon,
                Rect::new(c.x - 9.0, c.y - 9.0, c.x + 9.0, c.y + 9.0),
                p.icon,
            );
        }
        if let Some(icon) = self.trailing_icon {
            let c = Point::new(r.x1 - 22.0, r.center().y);
            draw_icon(
                cx.list,
                icon,
                Rect::new(c.x - 9.0, c.y - 9.0, c.x + 9.0, c.y + 9.0),
                if self.trailing_active {
                    p.accent
                } else {
                    p.icon
                },
            );
        }

        let tr = self.text_rect(r);
        let style = cx.theme.text_style(self.size, FontWeight::NORMAL);
        if self.text.is_empty() {
            let shaped = cx
                .fonts
                .shape_truncated(&self.placeholder, &style, tr.width());
            let baseline = baseline_in(tr, &shaped);
            cx.list
                .text(&shaped, Point::new(tr.x0, baseline), p.text_secondary);
        }
        let shaped = cx.fonts.shape(&self.display_text(), &style);
        // Keep the caret visible.
        let caret_x = shaped.caret_x(self.shown_offset(self.caret));
        if !cx.state.focused {
            self.scroll = 0.0;
        } else if caret_x - self.scroll > tr.width() - 2.0 {
            self.scroll = caret_x - tr.width() + 2.0;
        } else if caret_x - self.scroll < 0.0 {
            self.scroll = caret_x;
        }
        self.scroll = self
            .scroll
            .min((shaped.width - tr.width() + 2.0).max(0.0))
            .max(0.0);
        let baseline = baseline_in(tr, &shaped);
        let origin_x = tr.x0 - self.scroll;
        cx.list.push_clip(Shape::Rect(tr.inflate(0.0, -2.0)));
        let sel = self.selection();
        let line_top = baseline - shaped.ascent - 1.0;
        let line_bottom = baseline + shaped.descent + 1.0;
        if cx.state.focused && !sel.is_empty() {
            let sel = self.shown_offset(sel.start)..self.shown_offset(sel.end);
            for (x0, x1) in shaped.selection_spans(sel) {
                cx.list.fill_rect(
                    Rect::new(origin_x + x0, line_top, origin_x + x1, line_bottom),
                    p.selection,
                );
            }
        }
        cx.list
            .text(&shaped, Point::new(origin_x, baseline), p.text);
        let blink_on = ((cx.time - self.activity) / BLINK_HALF_PERIOD).floor() as i64 % 2 == 0;
        if cx.state.focused && self.selection().is_empty() && blink_on {
            let x = (origin_x + caret_x).round();
            cx.list
                .fill_rect(Rect::new(x - 0.75, line_top, x + 0.75, line_bottom), p.text);
        }
        cx.list.pop();
    }

    fn event(&mut self, cx: &mut EventCx<'_>, event: &WidgetEvent) -> bool {
        match event {
            WidgetEvent::FocusGained { by_pointer } => {
                self.focused = true;
                self.focus_click = *by_pointer;
                self.select_all();
                self.activity = cx.time;
                cx.request_redraw();
                true
            }
            WidgetEvent::FocusLost => {
                self.focused = false;
                self.dragging = false;
                self.anchor = self.caret;
                self.scroll = 0.0;
                cx.request_redraw();
                true
            }
            WidgetEvent::PointerDown {
                pos,
                button: PointerButton::Primary,
                click_count,
                mods,
            } => {
                self.activity = cx.time;
                cx.request_redraw();
                if self.trailing_icon.is_some() && pos.x >= cx.rect.x1 - 40.0 {
                    // The trailing icon is a button (the omnibox star).
                    self.trailing_clicked = true;
                    cx.emit(ActionKind::Click);
                    return true;
                }
                if self.focus_click {
                    // First click into an unfocused omnibox selects everything.
                    self.focus_click = false;
                    self.select_all();
                    return true;
                }
                let offset = self.offset_at(cx, *pos);
                match click_count {
                    1 => {
                        self.move_caret(offset, mods.shift);
                        self.dragging = true;
                    }
                    2 => {
                        if let Some(word) = segment::word_at(&self.text, offset) {
                            self.anchor = word.start;
                            self.caret = word.end;
                        }
                    }
                    _ => self.select_all(),
                }
                true
            }
            WidgetEvent::PointerMove { pos, .. } if self.dragging => {
                let offset = self.offset_at(cx, *pos);
                if offset != self.caret {
                    self.caret = offset;
                    self.activity = cx.time;
                    cx.request_redraw();
                }
                true
            }
            WidgetEvent::PointerUp { .. } => {
                self.dragging = false;
                true
            }
            WidgetEvent::Key(key) => self.handle_key(cx, key),
            WidgetEvent::Edit(command) => {
                let changed = self.apply(*command, cx.clipboard);
                self.activity = cx.time;
                if changed {
                    cx.emit(ActionKind::TextChanged(self.text.clone()));
                }
                cx.request_redraw();
                true
            }
            WidgetEvent::Text(text) => {
                self.edit(EditKind::Typing, text);
                self.activity = cx.time;
                cx.emit(ActionKind::TextChanged(self.text.clone()));
                true
            }
            _ => false,
        }
    }

    fn interactive(&self) -> bool {
        true
    }

    fn focusable(&self) -> bool {
        true
    }

    fn semantics(&self) -> Option<crate::widget::Semantics> {
        let mut s = crate::widget::Semantics::new(accesskit::Role::TextInput);
        s.value = Some(if self.secret {
            "\u{2022}".repeat(self.text.chars().count())
        } else {
            self.text.clone()
        });
        if !self.placeholder.is_empty() {
            s.placeholder = Some(self.placeholder.clone());
        }
        Some(s)
    }

    fn cursor(&self) -> CursorKind {
        CursorKind::Text
    }

    fn next_frame(&self, time: f64) -> Option<f64> {
        if !self.focused || self.caret != self.anchor {
            return None;
        }
        let phase = ((time - self.activity) / BLINK_HALF_PERIOD).floor() + 1.0;
        Some(self.activity + phase * BLINK_HALF_PERIOD)
    }

    impl_as_any!();
}
