//! Omnibox autocompletion: the suggestion dropdown under the omnibox and
//! Chrome-style inline completion.
//!
//! While the user types, the shell asks the application for suggestions
//! (debounced: [`BrowserShell::take_omnibox_query`]); the answer
//! ([`BrowserShell::set_omnibox_suggestions`]) lists rows (a search or
//! "go to" row for the typed text, history matches) and may complete the
//! text inline: the completed part is selected, so typing goes on over
//! it and Backspace or Delete removes it. No inline completion is asked
//! for while the user deletes text.
//!
//! Keys while the dropdown is open: Up/Down select a row (its text shows
//! in the omnibox), Enter goes to the selected row, Escape first restores
//! the typed text and then closes the dropdown, Shift+Delete removes the
//! selected history row from the history. The pointer: hovering
//! highlights a row, a click goes there.

use rustomium_gfx::{Point, Rect, Shape, Vec2};
use rustomium_text::FontWeight;

use super::{BrowserShell, ShellCommand};
use crate::event::{CursorKind, InputEvent, Key, KeyEvent, NamedKey, PointerButton};
use crate::icons::{Icon, draw_icon};
use crate::impl_as_any;
use crate::tree::Ui;
use crate::widget::{Align, Length, PaintCx, Semantics, Style, Widget, WidgetId};
use crate::widgets::{TextField, baseline_in};

/// Time between the last edit and the suggestion query (seconds).
pub const OMNIBOX_DEBOUNCE: f64 = 0.03;
/// Most rows shown.
pub const MAX_SUGGESTIONS: usize = 8;
const ROW_HEIGHT: f32 = 36.0;
const PADDING: f32 = 6.0;

/// What a suggestion row is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SuggestionKind {
    /// Search for the typed text.
    Search,
    /// Go to the typed address.
    Url,
    /// A page from the history (Shift+Delete removes it).
    History,
    /// A bookmark.
    Bookmark,
}

/// A row of the omnibox dropdown.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OmniboxSuggestion {
    /// What it is.
    pub kind: SuggestionKind,
    /// The main text: the query, the address, or the page title.
    pub title: String,
    /// The second text: the shown URL, or "Search with …" (may be empty).
    pub detail: String,
    /// Where it goes (an absolute URL).
    pub url: String,
    /// The omnibox text while the row is selected with the arrow keys.
    pub fill: String,
}

/// A suggestion request for the application.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OmniboxQuery {
    /// Answer with this id ([`BrowserShell::set_omnibox_suggestions`]).
    pub id: u64,
    /// The typed text.
    pub text: String,
    /// Whether an inline completion may be offered (the user added text
    /// at the end rather than deleting).
    pub allow_inline: bool,
}

/// State of the dropdown.
#[derive(Debug)]
pub(super) struct Autocomplete {
    bubble: WidgetId,
    rows: Vec<WidgetId>,
    suggestions: Vec<OmniboxSuggestion>,
    selected: Option<usize>,
    /// The text the user typed (without the inline completion).
    typed: String,
    /// The completion shown after `typed` (selected in the field).
    inline: Option<String>,
    /// The next query and when it is due.
    pending: Option<(OmniboxQuery, f64)>,
    /// Id of the last query handed out (older answers are dropped).
    asked: u64,
    next_id: u64,
    /// The rows answer the current `typed` text.
    fresh: bool,
    /// The row pressed with the pointer (goes there on release).
    armed: Option<usize>,
}

impl Autocomplete {
    pub(super) fn new(ui: &mut Ui, content: WidgetId) -> Self {
        let anchor = ui.add(
            content,
            crate::widgets::Panel::new(),
            Style::fixed(0.0, 0.0)
                .align(Align::Start)
                .align_self(Align::Start),
        );
        let bubble = super::overlays::hidden_bubble(ui, anchor, 400.0);
        if let Some(s) = ui.style_mut(bubble) {
            s.padding = rustomium_gfx::Insets::new(PADDING, 0.0, PADDING, 0.0);
        }
        Self {
            bubble,
            rows: Vec::new(),
            suggestions: Vec::new(),
            selected: None,
            typed: String::new(),
            inline: None,
            pending: None,
            asked: 0,
            next_id: 1,
            fresh: false,
            armed: None,
        }
    }

    pub(super) fn bubble(&self) -> WidgetId {
        self.bubble
    }
}

/// Byte ranges of `text` where a word of `query` occurs (ASCII
/// case-insensitive), merged.
fn matched_ranges(text: &str, query: &str) -> Vec<std::ops::Range<usize>> {
    let mut marks = vec![false; text.len()];
    for term in query.split_whitespace() {
        let n = term.len();
        if n == 0 || n > text.len() {
            continue;
        }
        for (i, _) in text.char_indices() {
            if text
                .get(i..i + n)
                .is_some_and(|s| s.eq_ignore_ascii_case(term))
            {
                marks[i..i + n].iter_mut().for_each(|m| *m = true);
            }
        }
    }
    let mut out: Vec<std::ops::Range<usize>> = Vec::new();
    let mut i = 0;
    while i < marks.len() {
        if marks[i] {
            let start = i;
            while i < marks.len() && marks[i] {
                i += 1;
            }
            out.push(start..i);
        } else {
            i += 1;
        }
    }
    out
}

/// A dropdown row.
#[derive(Debug)]
struct SuggestionRow {
    suggestion: OmniboxSuggestion,
    /// The typed text (bold where it matches).
    query: String,
    selected: bool,
}

impl SuggestionRow {
    /// Draws `text` from `x`, matched parts bold, up to `max_x`; returns
    /// the end.
    fn draw_text(
        cx: &mut PaintCx<'_>,
        text: &str,
        query: &str,
        x: f32,
        max_x: f32,
        color: rustomium_gfx::Color,
        r: Rect,
    ) -> f32 {
        let ranges = matched_ranges(text, query);
        let mut pieces: Vec<(&str, bool)> = Vec::new();
        let mut at = 0;
        for m in ranges {
            if m.start > at {
                pieces.push((&text[at..m.start], false));
            }
            pieces.push((&text[m.clone()], true));
            at = m.end;
        }
        if at < text.len() {
            pieces.push((&text[at..], false));
        }
        let mut x = x;
        for (piece, bold) in pieces {
            if x >= max_x {
                break;
            }
            let weight = if bold {
                FontWeight::BOLD
            } else {
                FontWeight::NORMAL
            };
            let style = cx.theme.text_style(14.0, weight);
            let shaped = cx.fonts.shape_truncated(piece, &style, max_x - x);
            cx.list
                .text(&shaped, Point::new(x, baseline_in(r, &shaped)), color);
            x += shaped.width;
        }
        x
    }
}

impl Widget for SuggestionRow {
    fn paint(&mut self, cx: &mut PaintCx<'_>) {
        let p = cx.theme.palette;
        let r = cx.rect;
        if self.selected {
            cx.list.fill_rect(r, p.hover_overlay);
            cx.list.fill_rect(
                Rect::new(r.x0, r.y0 + 6.0, r.x0 + 3.0, r.y1 - 6.0),
                p.accent,
            );
        } else if cx.state.hot {
            cx.list.fill_rect(r, p.hover_overlay.with_alpha(0.5));
        }
        let icon = match self.suggestion.kind {
            SuggestionKind::Search => Icon::Search,
            SuggestionKind::Url => Icon::Globe,
            SuggestionKind::History => Icon::History,
            SuggestionKind::Bookmark => Icon::Star,
        };
        let c = Point::new(r.x0 + 22.0, r.center().y);
        draw_icon(
            cx.list,
            icon,
            Rect::new(c.x - 9.0, c.y - 9.0, c.x + 9.0, c.y + 9.0),
            p.icon,
        );
        cx.list.push_clip(Shape::Rect(r));
        let max_x = r.x1 - 16.0;
        let mut x = r.x0 + 40.0;
        let s = &self.suggestion;
        if !s.title.is_empty() {
            x = Self::draw_text(cx, &s.title, &self.query, x, max_x, p.text, r);
        }
        if !s.detail.is_empty() && x < max_x - 40.0 {
            let style = cx.theme.text_style(14.0, FontWeight::NORMAL);
            if !s.title.is_empty() {
                let dash = cx.fonts.shape(" \u{2013} ", &style);
                cx.list.text(
                    &dash,
                    Point::new(x, baseline_in(r, &dash)),
                    p.text_secondary,
                );
                x += dash.width;
            }
            // The URL in the accent colour, search hints in grey.
            let color = if matches!(s.kind, SuggestionKind::History | SuggestionKind::Bookmark) {
                p.accent
            } else {
                p.text_secondary
            };
            let query = if matches!(s.kind, SuggestionKind::History | SuggestionKind::Bookmark) {
                self.query.as_str()
            } else {
                ""
            };
            Self::draw_text(cx, &s.detail, query, x, max_x, color, r);
        }
        cx.list.pop();
    }

    fn interactive(&self) -> bool {
        true
    }

    fn semantics(&self) -> Option<Semantics> {
        let s = &self.suggestion;
        let label = if s.detail.is_empty() {
            s.title.clone()
        } else if s.title.is_empty() {
            s.detail.clone()
        } else {
            format!("{} \u{2013} {}", s.title, s.detail)
        };
        let mut sem = Semantics::new(accesskit::Role::ListBoxOption).label(label);
        sem.selected = Some(self.selected);
        if s.kind == SuggestionKind::History {
            sem.description = Some("History, Shift+Delete removes it".into());
        } else if s.kind == SuggestionKind::Bookmark {
            sem.description = Some("Bookmark".into());
        }
        Some(sem)
    }

    fn cursor(&self) -> CursorKind {
        CursorKind::Pointer
    }

    impl_as_any!();
}

impl BrowserShell {
    /// Whether the omnibox dropdown is shown.
    pub fn omnibox_dropdown_open(&self) -> bool {
        self.ui.is_shown(self.autocomplete.bubble) && !self.autocomplete.rows.is_empty()
    }

    /// The dropdown's rows (shown or not).
    pub fn omnibox_suggestions(&self) -> &[OmniboxSuggestion] {
        &self.autocomplete.suggestions
    }

    /// The selected dropdown row.
    pub fn omnibox_selected(&self) -> Option<usize> {
        self.autocomplete.selected
    }

    /// The dropdown's row widgets (tests).
    pub fn omnibox_rows(&self) -> &[WidgetId] {
        &self.autocomplete.rows
    }

    /// The text the user typed in the omnibox (without inline completion).
    pub fn omnibox_typed(&self) -> &str {
        &self.autocomplete.typed
    }

    /// The suggestion query to answer, once the user paused typing
    /// ([`OMNIBOX_DEBOUNCE`] after the last edit; see
    /// [`BrowserShell::next_frame`]).
    pub fn take_omnibox_query(&mut self) -> Option<OmniboxQuery> {
        let due = self.autocomplete.pending.as_ref()?.1;
        if self.ui.time() + 1e-9 < due {
            return None;
        }
        let (query, _) = self.autocomplete.pending.take()?;
        self.autocomplete.asked = query.id;
        Some(query)
    }

    /// When the pending suggestion query is due.
    pub(super) fn omnibox_due(&self) -> Option<f64> {
        self.autocomplete.pending.as_ref().map(|p| p.1)
    }

    /// The answer to query `id`: the rows (at most [`MAX_SUGGESTIONS`]
    /// show; with an inline completion, the completed page should be the
    /// first) and the text completing the typed text inline. Ignored when
    /// the user typed on since, or left the omnibox.
    pub fn set_omnibox_suggestions(
        &mut self,
        id: u64,
        mut suggestions: Vec<OmniboxSuggestion>,
        inline: Option<String>,
    ) {
        let ac = &self.autocomplete;
        if id != ac.asked || ac.pending.is_some() || self.ui.focused() != Some(self.omnibox) {
            return;
        }
        suggestions.truncate(MAX_SUGGESTIONS);
        let typed = ac.typed.clone();
        let field_ok = self
            .ui
            .widget::<TextField>(self.omnibox)
            .is_some_and(|f| f.text() == typed && f.caret() == typed.len());
        self.autocomplete.inline = None;
        if let Some(completion) = inline.filter(|c| !c.is_empty() && field_ok) {
            if let Some(f) = self.ui.widget_mut::<TextField>(self.omnibox) {
                let end = typed.len() + completion.len();
                f.set_edit_text(format!("{typed}{completion}"), typed.len(), end);
            }
            self.autocomplete.inline = Some(completion);
        }
        self.autocomplete.selected = (!suggestions.is_empty()).then_some(0);
        self.autocomplete.suggestions = suggestions;
        self.autocomplete.fresh = true;
        self.build_dropdown();
    }

    /// Rebuilds the rows and shows (or hides) the dropdown.
    fn build_dropdown(&mut self) {
        let bubble = self.autocomplete.bubble;
        self.ui.clear_children(bubble);
        self.autocomplete.rows.clear();
        self.autocomplete.armed = None;
        let query = self.autocomplete.typed.clone();
        for (i, s) in self
            .autocomplete
            .suggestions
            .clone()
            .into_iter()
            .enumerate()
        {
            let row = self.ui.add(
                bubble,
                SuggestionRow {
                    suggestion: s,
                    query: query.clone(),
                    selected: self.autocomplete.selected == Some(i),
                },
                Style::default()
                    .width(Length::Flex(1.0))
                    .height(Length::Fixed(ROW_HEIGHT)),
            );
            self.autocomplete.rows.push(row);
        }
        let n = self.autocomplete.rows.len();
        super::overlays::set_height(&mut self.ui, bubble, n as f32 * ROW_HEIGHT + 2.0 * PADDING);
        super::overlays::set_visible(&mut self.ui, bubble, n > 0);
        self.ui.refresh_hover();
        self.ui.invalidate();
    }

    fn sync_selection(&mut self) {
        let selected = self.autocomplete.selected;
        for (i, &r) in self.autocomplete.rows.iter().enumerate() {
            if let Some(row) = self.ui.widget_mut::<SuggestionRow>(r) {
                row.selected = Some(i) == selected;
            }
        }
        self.ui.request_redraw();
    }

    /// Hides the dropdown and forgets the rows and any pending query.
    pub fn close_omnibox_dropdown(&mut self) {
        let ac = &mut self.autocomplete;
        ac.pending = None;
        ac.inline = None;
        ac.selected = None;
        ac.fresh = false;
        ac.armed = None;
        if !ac.suggestions.is_empty() || !ac.rows.is_empty() {
            ac.suggestions.clear();
            self.build_dropdown();
        }
    }

    /// The user edited the omnibox text: ask for suggestions (after the
    /// debounce).
    pub(super) fn omnibox_edited(&mut self, text: &str) {
        let previous = std::mem::replace(&mut self.autocomplete.typed, text.to_owned());
        self.autocomplete.inline = None;
        if text.trim().is_empty() {
            self.close_omnibox_dropdown();
            return;
        }
        let at_end = self
            .ui
            .widget::<TextField>(self.omnibox)
            .is_some_and(|f| f.caret() == text.len() && !f.has_selection());
        let allow_inline = at_end && text.len() > previous.len() && text.starts_with(&previous);
        let id = self.autocomplete.next_id;
        self.autocomplete.next_id += 1;
        self.autocomplete.pending = Some((
            OmniboxQuery {
                id,
                text: text.to_owned(),
                allow_inline,
            },
            self.ui.time() + OMNIBOX_DEBOUNCE,
        ));
        self.autocomplete.fresh = false;
        if self.autocomplete.selected.take().is_some() {
            self.sync_selection();
        }
    }

    /// Shows the selected row's text in the omnibox (the typed text and
    /// its inline completion for the first row).
    fn show_selection(&mut self) {
        let ac = &self.autocomplete;
        let (text, anchor) = match ac.selected {
            Some(i) if i > 0 => {
                let fill = ac.suggestions[i].fill.clone();
                let len = fill.len();
                (fill, len)
            }
            _ => match &ac.inline {
                Some(c) => (format!("{}{c}", ac.typed), ac.typed.len()),
                None => (ac.typed.clone(), ac.typed.len()),
            },
        };
        if let Some(f) = self.ui.widget_mut::<TextField>(self.omnibox) {
            let len = text.len();
            f.set_edit_text(text, anchor, len);
        }
        self.sync_selection();
    }

    /// Goes to row `index`.
    fn open_suggestion(&mut self, index: usize) {
        let Some(s) = self.autocomplete.suggestions.get(index).cloned() else {
            return;
        };
        self.close_omnibox_dropdown();
        self.submit_omnibox(s.url);
    }

    /// Keys for the focused omnibox while its dropdown is open; returns
    /// whether the key was used.
    pub(super) fn omnibox_key(&mut self, key: &KeyEvent) -> bool {
        if self.ui.focused() != Some(self.omnibox) || !self.omnibox_dropdown_open() {
            return false;
        }
        let mods = key.mods;
        if mods.ctrl || mods.alt || mods.meta {
            return false;
        }
        let n = self.autocomplete.suggestions.len();
        match key.key {
            Key::Named(NamedKey::ArrowDown) if !mods.shift => {
                let next = match self.autocomplete.selected {
                    Some(i) => (i + 1).min(n - 1),
                    None => 0,
                };
                self.autocomplete.selected = Some(next);
                self.show_selection();
                true
            }
            Key::Named(NamedKey::ArrowUp) if !mods.shift => {
                let next = match self.autocomplete.selected {
                    Some(i) => i.saturating_sub(1),
                    None => 0,
                };
                self.autocomplete.selected = Some(next);
                self.show_selection();
                true
            }
            Key::Named(NamedKey::Enter) => {
                match self.autocomplete.selected {
                    // The first row answers older text until the new rows
                    // come: go to what is in the omnibox.
                    Some(0) if !self.autocomplete.fresh => return false,
                    Some(i) => self.open_suggestion(i),
                    None => return false,
                }
                true
            }
            Key::Named(NamedKey::Escape) if !mods.shift => {
                let typed = self.autocomplete.typed.clone();
                let shown = self
                    .ui
                    .widget::<TextField>(self.omnibox)
                    .map(|f| f.text().to_owned());
                if shown.as_deref() != Some(typed.as_str()) {
                    // First Escape: back to the typed text.
                    self.autocomplete.inline = None;
                    self.autocomplete.selected = None;
                    if let Some(f) = self.ui.widget_mut::<TextField>(self.omnibox) {
                        let len = typed.len();
                        f.set_edit_text(typed, len, len);
                    }
                    self.sync_selection();
                } else {
                    self.close_omnibox_dropdown();
                }
                true
            }
            Key::Named(NamedKey::Delete) if mods.shift => {
                let Some(i) = self.autocomplete.selected else {
                    return false;
                };
                let s = &self.autocomplete.suggestions[i];
                if s.kind != SuggestionKind::History {
                    return false;
                }
                self.commands
                    .push(ShellCommand::DeleteHistoryUrl(s.url.clone()));
                if i == 0 {
                    // The completed page is gone: no inline completion.
                    self.autocomplete.inline = None;
                }
                self.autocomplete.suggestions.remove(i);
                let n = self.autocomplete.suggestions.len();
                self.autocomplete.selected = (n > 0).then(|| i.min(n - 1));
                self.build_dropdown();
                if n == 0 {
                    let typed = self.autocomplete.typed.clone();
                    if let Some(f) = self.ui.widget_mut::<TextField>(self.omnibox) {
                        let len = typed.len();
                        f.set_edit_text(typed, len, len);
                    }
                } else {
                    self.show_selection();
                }
                true
            }
            _ => false,
        }
    }

    /// Pointer input over the dropdown: a press and release on a row goes
    /// there (the omnibox keeps the focus meanwhile). Returns whether the
    /// event was used.
    pub(super) fn omnibox_pointer(&mut self, event: &InputEvent) -> bool {
        if !self.omnibox_dropdown_open() {
            return false;
        }
        match event {
            InputEvent::PointerDown { pos, button } => {
                let Some(hit) = self.ui.hit_test(*pos) else {
                    return false;
                };
                if !self.ui.is_ancestor_or_self(self.autocomplete.bubble, hit) {
                    return false;
                }
                self.autocomplete.armed = (*button == PointerButton::Primary)
                    .then(|| self.autocomplete.rows.iter().position(|&r| r == hit))
                    .flatten();
                true
            }
            InputEvent::PointerUp { pos, .. } => {
                let Some(armed) = self.autocomplete.armed.take() else {
                    return false;
                };
                let hit = self.ui.hit_test(*pos);
                if hit == self.autocomplete.rows.get(armed).copied() {
                    self.open_suggestion(armed);
                }
                true
            }
            _ => false,
        }
    }

    /// Places the dropdown under the omnibox, as wide as it (before
    /// painting).
    pub(super) fn position_dropdown(&mut self) {
        let bubble = self.autocomplete.bubble;
        if self.autocomplete.rows.is_empty() {
            return;
        }
        let omnibox = self.ui.rect(self.omnibox);
        let anchor = self
            .ui
            .parent(bubble)
            .map(|a| self.ui.rect(a))
            .unwrap_or(omnibox);
        let offset = Vec2::new(omnibox.x0 - anchor.x0, omnibox.y1 + 4.0 - anchor.y0);
        let width = Length::Fixed(omnibox.width().max(200.0));
        if let Some(s) = self.ui.style_mut(bubble)
            && (s.offset != offset || s.width != width)
        {
            s.offset = offset;
            s.width = width;
            self.ui.invalidate();
        }
    }

    /// Closes the dropdown once the omnibox lost the focus.
    pub(super) fn sync_dropdown(&mut self) {
        let has = !self.autocomplete.rows.is_empty() || self.autocomplete.pending.is_some();
        if has && self.ui.focused() != Some(self.omnibox) {
            self.close_omnibox_dropdown();
        }
    }

    /// The accessibility node of the selected row (the omnibox's active
    /// descendant).
    pub(super) fn dropdown_active_row(&self) -> Option<WidgetId> {
        self.autocomplete
            .rows
            .get(self.autocomplete.selected?)
            .copied()
    }
}

#[cfg(test)]
mod tests {
    fn m(text: &str, query: &str) -> Vec<(usize, usize)> {
        super::matched_ranges(text, query)
            .into_iter()
            .map(|r| (r.start, r.end))
            .collect()
    }

    #[test]
    fn matches() {
        assert_eq!(m("Example Domain", "exa"), [(0, 3)]);
        assert_eq!(m("Example Domain", "AM do"), [(2, 4), (8, 10)]);
        assert_eq!(m("aaa", "aa"), [(0, 3)]);
        assert_eq!(m("h\u{e9}llo", "llo"), [(3, 6)]);
        assert!(m("abc", "").is_empty());
        assert!(m("ab", "abc").is_empty());
    }
}
