//! User interaction with form controls: focus (click, Tab / Shift+Tab,
//! `autofocus`), typing and IME commits into text controls, caret and
//! selection with mouse and keyboard, check boxes and radio buttons,
//! drop-down and list-box selects, range sliders, number stepping,
//! implicit submission, interactive validation, and form submission for
//! pages without scripts.
//!
//! On scripted pages the events (`beforeinput`, `input`, `change`,
//! `focus`/`blur`, `click`, `submit`, `invalid`, `reset`) go through the
//! page and activation behaviour runs in the bindings; on pages without
//! scripts the renderer applies the same `rustomium-forms` algorithms
//! directly.

use std::cell::RefCell;
use std::time::Instant;

use rustomium_bindings::media::MediaControl;
use rustomium_dom::forms::TextSelection;
use rustomium_dom::{Dom, NodeId};
use rustomium_forms::number::{parse_valid_float, serialize_float};
use rustomium_forms::types::{self, ControlKind, InputType};
use rustomium_forms::widget::{self, Widget};
use rustomium_forms::{Editor, activation, owner, submit, validity, value};
use rustomium_script::InitValue;

use super::Renderer;
use crate::forms::{Bubble, Drag, OpenPopup};
use crate::protocol::{ClickModifiers, Disposition, FromRenderer, MouseButton};

thread_local! {
    /// The renderer's clipboard (the system clipboard is not reachable
    /// from the renderer yet).
    static CLIPBOARD: RefCell<String> = const { RefCell::new(String::new()) };
}

impl Renderer {
    // ------------------------------------------------------------ helpers

    fn forms_dom<R>(&self, f: impl FnOnce(&Dom, NodeId) -> R) -> Option<R> {
        let doc = self.doc.as_ref()?;
        let (dom, document) = doc.dom()?;
        Some(f(&dom, document))
    }

    fn forms_dom_mut<R>(&mut self, f: impl FnOnce(&mut Dom, NodeId) -> R) -> Option<R> {
        let doc = self.doc.as_mut()?;
        doc.next_render_at = Instant::now();
        doc.with_dom_mut(f)
    }

    /// The focused element.
    pub(super) fn forms_focused(&mut self) -> Option<NodeId> {
        let doc = self.doc.as_mut()?;
        if doc.has_page() {
            doc.with_page(|p| p.focused()).flatten()
        } else {
            let f = doc.engine.borrow().forms.static_focus;
            f.filter(|&f| doc.dom().is_some_and(|(d, _)| d.contains(f)))
        }
    }

    /// Fires a form event; `false` if canceled. Pages without scripts
    /// have no listeners.
    fn fire(
        &mut self,
        el: NodeId,
        ty: &str,
        bubbles: bool,
        cancelable: bool,
        extra: Vec<(&'static str, InitValue)>,
    ) -> bool {
        if !self.has_page() {
            return true;
        }
        let mut init = vec![
            ("bubbles", InitValue::Bool(bubbles)),
            ("cancelable", InitValue::Bool(cancelable)),
        ];
        init.extend(extra);
        self.dispatch(el, ty, &init)
    }

    fn fire_input(&mut self, el: NodeId) {
        self.fire(el, "input", true, false, Vec::new());
    }

    fn fire_change(&mut self, el: NodeId) {
        self.fire(el, "change", true, false, Vec::new());
        // The value now counts as committed.
        let v = self.forms_dom(|d, _| value::value(d, el));
        if let Some(doc) = self.doc.as_ref() {
            let mut e = doc.engine.borrow_mut();
            if e.forms.focused == Some(el) {
                e.forms.focus_value = v;
            }
        }
    }

    fn invalidate_forms_style(&mut self) {
        if let Some(doc) = self.doc.as_mut() {
            doc.engine.borrow_mut().invalidate_style();
            doc.dirty = true;
            doc.next_render_at = Instant::now();
            doc.with_page(|p| p.invalidate_layout());
        }
    }

    /// Restyles for a focus change from `old` to `new`: the elements whose
    /// focus changed, with their ancestors (`:focus-within`) and subtrees
    /// (`.menu:focus .item`) when the selectors read those; everything when
    /// a selector reads the focus of an earlier sibling or inside `:has()`.
    /// Elements of frame documents are only noted as
    /// changed: frame engines do not match focus pseudo-classes (their
    /// form UI state has no focus), so nothing else of theirs changes.
    fn restyle_focus_change(&mut self, old: Option<NodeId>, new: Option<NodeId>) {
        /// Most elements noted for a scoped restyle (beyond, restyle all).
        const MAX_NOTED: usize = 2000;
        let Some(doc) = self.doc.as_mut() else { return };
        let reach = doc.engine.borrow().focus_reach();
        let scoped = doc
            .with_dom_mut(|dom, document| {
                let (changed, framed): (Vec<NodeId>, Vec<NodeId>) = [old, new]
                    .into_iter()
                    .flatten()
                    .filter(|&n| dom.contains(n))
                    .partition(|&n| dom.node_document(n) == document);
                if !changed.is_empty() && reach.everything {
                    return false;
                }
                let mut noted = framed;
                for &n in &changed {
                    noted.push(n);
                    if reach.ancestors {
                        // (Across shadow boundaries: hosts too.)
                        let mut at = dom.parent(n).or_else(|| dom.shadow_host(n));
                        while let Some(a) = at {
                            if dom.element(a).is_some() {
                                noted.push(a);
                            }
                            at = dom.parent(a).or_else(|| dom.shadow_host(a));
                        }
                    }
                    if reach.subtrees {
                        // (Shadow trees included: `:host(:focus) .x`.)
                        if dom.has_shadow_roots() {
                            noted.extend(
                                dom.shadow_including_descendants(n)
                                    .into_iter()
                                    .skip(1)
                                    .filter(|&d| dom.element(d).is_some())
                                    .take(MAX_NOTED + 1),
                            );
                        } else {
                            noted.extend(
                                dom.descendants(n)
                                    .skip(1)
                                    .filter(|&d| dom.element(d).is_some())
                                    .take(MAX_NOTED + 1),
                            );
                        }
                    }
                    if noted.len() > MAX_NOTED {
                        return false;
                    }
                }
                for n in noted {
                    dom.note_state_change(n);
                }
                true
            })
            .unwrap_or(false);
        if !scoped {
            self.invalidate_forms_style();
            return;
        }
        let Some(doc) = self.doc.as_mut() else { return };
        doc.dirty = true;
        doc.next_render_at = Instant::now();
        doc.with_page(|p| p.invalidate_layout());
    }

    // ------------------------------------------------------------ focus

    /// Moves the focus (`None`: blur). `keyboard` makes the focus ring
    /// visible.
    pub(super) fn forms_set_focus(&mut self, el: Option<NodeId>, keyboard: bool) {
        let Some(doc) = self.doc.as_mut() else { return };
        if doc.has_page() {
            doc.with_page(|p| p.focus_at(el));
            doc.after_script();
        } else {
            doc.engine.borrow_mut().forms.static_focus = el;
        }
        self.forms_sync_focus(keyboard);
    }

    /// Notices focus changes (by input or by scripts): fires `change` for
    /// a text control whose value changed while focused, closes pop-ups,
    /// restarts the caret and updates `:focus` / `:focus-visible`.
    pub(super) fn forms_sync_focus(&mut self, keyboard: bool) {
        let now = self.forms_focused();
        let Some(doc) = self.doc.as_ref() else { return };
        let (old, old_value) = {
            let e = doc.engine.borrow();
            (e.forms.focused, e.forms.focus_value.clone())
        };
        if doc.has_page() || old != now {
            // Scripted pages: mirror the page's focus.
            let changed = old != now;
            if !changed {
                return;
            }
            if let Some(o) = old {
                let cur = self
                    .forms_dom(|d, _| d.contains(o).then(|| value::value(d, o)))
                    .flatten();
                let is_text = self
                    .forms_dom(|d, _| d.contains(o) && types::is_text_control(d, o))
                    .unwrap_or(false);
                if is_text && cur.is_some() && cur != old_value {
                    self.fire(o, "change", true, false, Vec::new());
                }
            }
            let (value, text, select) = self
                .forms_dom(|d, _| match now {
                    Some(n) if d.contains(n) => (
                        Some(value::value(d, n)),
                        types::is_text_control(d, n),
                        types::is_html(d, n, "select"),
                    ),
                    _ => (None, false, false),
                })
                .unwrap_or((None, false, false));
            let takes_keys = self
                .forms_dom(|d, _| {
                    now.is_some_and(|n| {
                        d.contains(n)
                            && (widget::widget_for(d, n).is_some()
                                || types::is_html(d, n, "button"))
                    })
                })
                .unwrap_or(false);
            let Some(doc) = self.doc.as_ref() else { return };
            let report = {
                let mut e = doc.engine.borrow_mut();
                e.forms.focused = now;
                e.forms.focus_value = value;
                e.forms.focus_visible = now.is_some() && (keyboard || text || select);
                e.forms.reset_caret();
                if e.forms
                    .popup
                    .as_ref()
                    .is_some_and(|p| Some(p.select) != now)
                {
                    e.forms.popup = None;
                }
                let report = e.forms.reported_takes_keys != takes_keys;
                e.forms.reported_takes_keys = takes_keys;
                report
            };
            if report {
                self.send(FromRenderer::TakesKeys(takes_keys));
            }
            // The browser scrolls the focused element's scroller on keys.
            if let Some(n) = now {
                let scroller = self
                    .forms_dom(|d, _| {
                        let doc = self.doc.as_ref()?;
                        doc.engine.borrow().user_scroller_of(d, n)
                    })
                    .flatten();
                self.send(FromRenderer::FocusScroller(scroller.map(NodeId::to_bits)));
            }
            self.restyle_focus_change(old, now);
            self.login_focus_changed(now);
        }
    }

    /// Focuses the first rendered `autofocus` control once parsing is done.
    pub(super) fn forms_autofocus(&mut self) {
        let Some(doc) = self.doc.as_ref() else { return };
        if !doc.parse_done() || doc.engine.borrow().forms.autofocus_done {
            return;
        }
        doc.engine.borrow_mut().forms.autofocus_done = true;
        let target = self
            .forms_dom(|d, document| {
                d.descendants(document)
                    .find(|&n| d.has_attribute(n, "autofocus") && owner::is_focusable(d, n))
            })
            .flatten();
        if let Some(t) = target
            && self.forms_focused().is_none()
        {
            self.forms_set_focus(Some(t), false);
        }
    }

    /// Tab / Shift+Tab: sequential focus navigation.
    fn forms_tab(&mut self, back: bool) {
        let focused = self.forms_focused();
        let order = {
            let Some(doc) = self.doc.as_ref() else { return };
            let Some((dom, document)) = doc.dom() else {
                return;
            };
            let mut engine = doc.engine.borrow_mut();
            let tree = engine.ensure_layout(&dom, document);
            owner::sequential_order(&dom, document, |n| {
                crate::forms::find_box(tree, n).is_some()
            })
        };
        if order.is_empty() {
            return;
        }
        let next = match focused.and_then(|f| order.iter().position(|&n| n == f)) {
            Some(i) if back => order.get(i.wrapping_sub(1)).or(order.last()).copied(),
            Some(i) => order.get(i + 1).or(order.first()).copied(),
            None if back => order.last().copied(),
            None => order.first().copied(),
        };
        self.forms_set_focus(next, true);
        // Select the text of a newly focused text field, as browsers do.
        if let Some(n) = next {
            self.forms_dom_mut(|d, _| {
                if matches!(widget::widget_for(d, n), Some(Widget::TextField(_))) {
                    let len = value::raw_value(d, n).len();
                    value::set_selection(
                        d,
                        n,
                        TextSelection {
                            start: 0,
                            end: len,
                            direction: rustomium_dom::forms::SelectionDirection::Forward,
                        },
                    );
                }
            });
        }
    }

    // ------------------------------------------------------------ text editing

    fn editor_for(&self, el: NodeId) -> Option<Editor> {
        self.forms_dom(|d, _| {
            let multiline = types::is_html(d, el, "textarea");
            let mut ed = Editor::new(value::raw_value(d, el), value::selection(d, el), multiline);
            ed.max_length = d
                .get_attribute(el, "maxlength")
                .and_then(|v| v.trim().parse::<usize>().ok());
            ed
        })
    }

    /// Applies an edit: `beforeinput` (cancelable), the change, `input`.
    fn forms_edit(
        &mut self,
        el: NodeId,
        op: impl FnOnce(&mut Editor) -> Option<rustomium_forms::Edit>,
    ) {
        let mutable = self
            .forms_dom(|d, _| owner::is_mutable(d, el))
            .unwrap_or(false);
        if !mutable {
            return;
        }
        let Some(mut ed) = self.editor_for(el) else {
            return;
        };
        let Some(edit) = op(&mut ed) else { return };
        let data = edit
            .data
            .clone()
            .map_or(InitValue::Node(None), InitValue::Str);
        let go = self.fire(
            el,
            "beforeinput",
            true,
            true,
            vec![
                ("inputType", InitValue::Str(edit.input_type.into())),
                ("data", data.clone()),
            ],
        );
        if !go {
            return;
        }
        self.forms_dom_mut(|d, _| value::set_user_value(d, el, ed.text.clone(), ed.sel));
        self.forms_after_caret_move(el);
        self.fire(
            el,
            "input",
            true,
            false,
            vec![
                ("inputType", InitValue::Str(edit.input_type.into())),
                ("data", data),
            ],
        );
    }

    /// Pastes `text` into the focused text control; `false` if the focus
    /// is not in one.
    pub(super) fn forms_paste(&mut self, text: &str) -> bool {
        let Some(el) = self.forms_focused() else {
            return false;
        };
        if !self
            .forms_dom(|d, _| types::is_text_control(d, el))
            .unwrap_or(false)
        {
            return false;
        }
        CLIPBOARD.with(|c| *c.borrow_mut() = text.to_owned());
        if !text.is_empty() {
            self.forms_edit(el, |ed| ed.insert(text, "insertFromPaste"));
        }
        true
    }

    /// Selects all of the focused text control's value; `false` if the
    /// focus is not in one.
    pub(super) fn forms_select_all(&mut self) -> bool {
        let Some(el) = self.forms_focused() else {
            return false;
        };
        if !self
            .forms_dom(|d, _| types::is_text_control(d, el))
            .unwrap_or(false)
        {
            return false;
        }
        self.forms_move(el, Editor::select_all);
        true
    }

    /// The selected text of the focused text control (not passwords), and
    /// whether the focus is in one.
    pub(super) fn forms_selected_text(&mut self, cut: bool) -> Option<String> {
        let el = self.forms_focused()?;
        let w = self.forms_dom(|d, _| widget::widget_for(d, el)).flatten()?;
        if !matches!(w, Widget::TextField(_) | Widget::TextArea) {
            return None;
        }
        if w == Widget::TextField(InputType::Password) {
            return Some(String::new());
        }
        let ed = self.editor_for(el)?;
        let t = ed.selected_text().to_owned();
        if cut && !t.is_empty() {
            self.forms_edit(el, |ed| ed.cut().map(|(_, e)| e));
        }
        Some(t)
    }

    /// Moves the caret / selection without changing the value.
    fn forms_move(&mut self, el: NodeId, op: impl FnOnce(&mut Editor)) {
        let Some(mut ed) = self.editor_for(el) else {
            return;
        };
        op(&mut ed);
        let sel = ed.sel;
        self.forms_dom_mut(|d, _| value::set_selection(d, el, sel));
        self.forms_after_caret_move(el);
    }

    /// Keeps the caret visible and restarts its blink.
    fn forms_after_caret_move(&mut self, el: NodeId) {
        let Some(doc) = self.doc.as_mut() else { return };
        let engine = doc.engine.clone();
        doc.with_dom_mut(|d, _| {
            let e = engine.borrow();
            let Some(tree) = e.last_layout() else { return };
            let mut fonts = e.fonts.borrow_mut();
            if let Some((layout, _)) = crate::forms::text_layout(d, tree, el, &mut fonts) {
                let s = widget::scroll_for_caret(&layout, value::selection(d, el));
                if d.control_state(el).map(|s| s.scroll) != Some(s) {
                    d.control_state_mut(el).scroll = s;
                }
            }
        });
        doc.engine.borrow_mut().forms.reset_caret();
        doc.dirty = true;
    }

    /// The vertical caret move in a text area (`None`: at the edge).
    fn forms_vertical(&self, el: NodeId, down: bool) -> Option<usize> {
        let doc = self.doc.as_ref()?;
        let (dom, _) = doc.dom()?;
        let e = doc.engine.borrow();
        let tree = e.last_layout()?;
        let mut fonts = e.fonts.borrow_mut();
        let (layout, _) = crate::forms::text_layout(&dom, tree, el, &mut fonts)?;
        layout.vertical_move(value::selection(&dom, el).focus(), down)
    }

    /// The text offset at a document point in a text control.
    fn forms_offset_at(&self, el: NodeId, x: f32, y: f32) -> Option<usize> {
        let doc = self.doc.as_ref()?;
        let (dom, _) = doc.dom()?;
        let e = doc.engine.borrow();
        let tree = e.last_layout()?;
        let mut fonts = e.fonts.borrow_mut();
        let (layout, c) = crate::forms::text_layout(&dom, tree, el, &mut fonts)?;
        Some(layout.offset_at(x - c.x, y - c.y))
    }

    fn forms_content_box(&self, el: NodeId) -> Option<rustomium_layout::Rect> {
        let doc = self.doc.as_ref()?;
        let e = doc.engine.borrow();
        let tree = e.last_layout()?;
        let (b, abs) = crate::forms::find_box(tree, el)?;
        Some(crate::forms::content_box(b, abs))
    }

    // ------------------------------------------------------------ selects

    /// Selects `option` in its select (from the user); fires `input` and
    /// `change` when the selection changed.
    fn forms_choose_option(&mut self, select: NodeId, option: NodeId, toggle: bool) {
        let changed = self
            .forms_dom_mut(|d, _| {
                if value::option_disabled(d, option) {
                    return false;
                }
                let before = value::selected_options(d, select);
                if toggle && value::is_multiple(d, select) {
                    let on = value::option_selected(d, option);
                    value::set_option_selected(d, option, !on);
                } else if value::is_multiple(d, select) {
                    for o in value::options(d, select) {
                        d.control_state_mut(o).selected = Some(o == option);
                    }
                } else {
                    value::set_option_selected(d, option, true);
                }
                d.control_state_mut(select).user_interacted = true;
                value::selected_options(d, select) != before
            })
            .unwrap_or(false);
        if changed {
            self.fire_input(select);
            self.fire_change(select);
        }
    }

    fn forms_open_popup(&mut self, select: NodeId) {
        let row = self
            .forms_dom(|d, _| {
                let sel = value::selected_options(d, select);
                widget::select_rows(d, select)
                    .iter()
                    .position(|r| sel.first() == Some(&r.node))
            })
            .flatten();
        if let Some(doc) = self.doc.as_mut() {
            doc.engine.borrow_mut().forms.popup = Some(OpenPopup {
                select,
                highlighted: row,
                scroll: 0.0,
                geometry: None,
            });
            doc.dirty = true;
            doc.next_render_at = Instant::now();
        }
    }

    fn forms_close_popup(&mut self) {
        if let Some(doc) = self.doc.as_mut() {
            doc.engine.borrow_mut().forms.popup = None;
            doc.dirty = true;
            doc.next_render_at = Instant::now();
        }
    }

    fn forms_popup(&self) -> Option<OpenPopup> {
        self.doc.as_ref()?.engine.borrow().forms.popup.clone()
    }

    /// The next selectable row index from `from` in direction `step`.
    fn next_option_row(&self, select: NodeId, from: Option<usize>, step: isize) -> Option<usize> {
        self.forms_dom(|d, _| {
            let rows = widget::select_rows(d, select);
            let n = rows.len() as isize;
            let mut i = from.map_or(if step > 0 { -1 } else { n }, |f| f as isize);
            loop {
                i += step;
                if i < 0 || i >= n {
                    return None;
                }
                let r = &rows[i as usize];
                if !r.group && !value::option_disabled(d, r.node) {
                    return Some(i as usize);
                }
            }
        })
        .flatten()
    }

    fn row_node(&self, select: NodeId, row: usize) -> Option<NodeId> {
        self.forms_dom(|d, _| widget::select_rows(d, select).get(row).map(|r| r.node))
            .flatten()
    }

    fn selected_row(&self, select: NodeId) -> Option<usize> {
        self.forms_dom(|d, _| {
            let sel = value::selected_options(d, select);
            widget::select_rows(d, select)
                .iter()
                .position(|r| sel.last() == Some(&r.node))
        })
        .flatten()
    }

    // ------------------------------------------------------------ range / number

    fn forms_set_number(&mut self, el: NodeId, v: f64) -> bool {
        self.forms_dom_mut(|d, _| {
            let old = value::value(d, el);
            let info = value::step_info(d, el);
            let v = if types::input_type(d, el) == InputType::Range {
                info.clamp_to_step(v)
            } else {
                v
            };
            let s = serialize_float(v);
            if s == old {
                return false;
            }
            value::set_user_value(d, el, s.clone(), TextSelection::caret(s.len()));
            true
        })
        .unwrap_or(false)
    }

    fn forms_step(&mut self, el: NodeId, n: f64) -> bool {
        let next = self
            .forms_dom(|d, _| {
                let info = value::step_info(d, el);
                info.step_by(parse_valid_float(&value::value(d, el)), n)
            })
            .flatten();
        match next {
            Some(v) => {
                let changed = self.forms_set_number(el, v);
                if changed {
                    self.forms_after_caret_move(el);
                }
                changed
            }
            None => false,
        }
    }

    // ------------------------------------------------------------ pointer

    /// A press or release while a drop-down is open: picks a row or closes
    /// it. Returns `true` if the event was consumed.
    pub(super) fn forms_popup_mouse(&mut self, down: bool, x: f32, y: f32) -> bool {
        let Some(p) = self.forms_popup() else {
            return false;
        };
        let row = p.geometry.as_ref().and_then(|g| g.row_at(x, y));
        let inside = p
            .geometry
            .as_ref()
            .is_some_and(|g| g.rect.contains(rustomium_gfx::Point::new(x, y)));
        if !down {
            // Release over a row (press-drag-release) chooses it.
            if let Some(r) = row
                && let Some(o) = self.row_node(p.select, r)
                && self
                    .forms_dom(|d, _| types::is_html(d, o, "option"))
                    .unwrap_or(false)
                && self
                    .forms_dom(|d, _| !value::option_disabled(d, o))
                    .unwrap_or(false)
            {
                self.forms_close_popup();
                self.forms_choose_option(p.select, o, false);
            }
            return inside;
        }
        if inside {
            return true;
        }
        // A press outside closes the pop-up; a press on the select itself
        // must not reopen it.
        self.forms_close_popup();
        self.element_at(x, y).is_some_and(|t| t == p.select)
    }

    /// Pointer press / release on controls (after the page saw the
    /// event; `default` is `false` when it was canceled).
    pub(super) fn forms_mouse(
        &mut self,
        down: bool,
        x: f32,
        y: f32,
        button: MouseButton,
        modifiers: ClickModifiers,
        default: bool,
    ) {
        if button != MouseButton::Primary {
            return;
        }
        if !down {
            let drag = self
                .doc
                .as_ref()
                .and_then(|d| d.engine.borrow_mut().forms.drag.take());
            if let Some(Drag::Range(el, start)) = drag {
                let now = self
                    .forms_dom(|d, _| parse_valid_float(&value::value(d, el)))
                    .flatten();
                if now != Some(start) {
                    self.fire_change(el);
                }
            }
            return;
        }
        if let Some(doc) = self.doc.as_ref() {
            doc.engine.borrow_mut().forms.bubble = None;
        }
        if !default {
            return;
        }
        let Some(target) = self.element_at(x, y) else {
            return;
        };
        let Some(w) = self
            .forms_dom(|d, _| widget::widget_for(d, target))
            .flatten()
        else {
            return;
        };
        let disabled = self
            .forms_dom(|d, _| owner::is_disabled(d, target))
            .unwrap_or(true);
        if disabled {
            return;
        }
        let focused = self.forms_focused() == Some(target);
        match w {
            Widget::TextField(_) | Widget::TextArea if focused => {
                let content = self.forms_content_box(target);
                if t_is_number(w)
                    && let Some(c) = content
                    && x >= c.x + c.width - widget::SPIN_WIDTH
                {
                    let up = y < c.y + c.height / 2.0;
                    if self.forms_step(target, if up { 1.0 } else { -1.0 }) {
                        self.fire_input(target);
                    }
                    return;
                }
                let Some(off) = self.forms_offset_at(target, x, y) else {
                    return;
                };
                let double = self.forms_double_press(x, y);
                self.forms_move(target, |ed| {
                    if double {
                        ed.select_word_at(off);
                    } else {
                        ed.move_to(off, modifiers.shift);
                    }
                });
                if let Some(doc) = self.doc.as_ref() {
                    doc.engine.borrow_mut().forms.drag = Some(Drag::Text(target));
                }
            }
            Widget::Range => {
                let Some(c) = self.forms_content_box(target) else {
                    return;
                };
                let start = self
                    .forms_dom(|d, _| parse_valid_float(&value::value(d, target)))
                    .flatten()
                    .unwrap_or(0.0);
                let v = self
                    .forms_dom(|d, _| widget::range_value_at(d, target, x - c.x, c.width))
                    .unwrap_or(start);
                if self.forms_set_number(target, v) {
                    self.fire_input(target);
                }
                if let Some(doc) = self.doc.as_ref() {
                    doc.engine.borrow_mut().forms.drag = Some(Drag::Range(target, start));
                }
            }
            Widget::MediaControls => {
                let Some(c) = self.forms_content_box(target) else {
                    return;
                };
                let video = self
                    .forms_dom(|d, _| widget::is_video_controls(d, target))
                    .unwrap_or(false);
                let part = if video {
                    widget::video_part_at(c.width, c.height, x - c.x, y - c.y)
                } else {
                    widget::media_part_at(c.width, c.height, x - c.x, y - c.y)
                };
                let action = match part {
                    // A click on the video itself plays or pauses it.
                    Some(widget::MediaPart::PlayPause | widget::MediaPart::Video) => {
                        MediaControl::Toggle
                    }
                    Some(widget::MediaPart::Seek(f)) => MediaControl::SeekFraction(f),
                    Some(widget::MediaPart::Mute) => MediaControl::Mute,
                    Some(widget::MediaPart::Fullscreen) => MediaControl::Fullscreen,
                    None => return,
                };
                self.media_control(target, action);
            }
            Widget::Select => self.forms_open_popup(target),
            Widget::ListBox => {
                let Some(c) = self.forms_content_box(target) else {
                    return;
                };
                let row = {
                    let Some(doc) = self.doc.as_ref() else { return };
                    let Some((dom, _)) = doc.dom() else { return };
                    let e = doc.engine.borrow();
                    let Some(tree) = e.last_layout() else { return };
                    let Some((b, _)) = crate::forms::find_box(tree, target) else {
                        return;
                    };
                    let style = b.style.clone();
                    let mut fonts = e.fonts.borrow_mut();
                    widget::listbox_row_at(&dom, target, &style, y - c.y, &mut fonts)
                };
                if let Some(r) = row
                    && !r.group
                {
                    self.forms_choose_option(target, r.node, modifiers.ctrl || modifiers.meta);
                }
            }
            _ => {}
        }
    }

    fn forms_double_press(&mut self, x: f32, y: f32) -> bool {
        thread_local! {
            static LAST: RefCell<Option<(Instant, f32, f32)>> = const { RefCell::new(None) };
        }
        let now = Instant::now();
        LAST.with(|l| {
            let mut l = l.borrow_mut();
            let double = l.is_some_and(|(t, lx, ly)| {
                now.duration_since(t) < super::DOUBLE_CLICK
                    && (lx - x).abs() <= 4.0
                    && (ly - y).abs() <= 4.0
            });
            *l = if double { None } else { Some((now, x, y)) };
            double
        })
    }

    /// Pointer moves: drag selection / slider, pop-up highlight.
    pub(super) fn forms_pointer_move(&mut self) {
        let Some((x, y)) = self.input.pointer else {
            return;
        };
        if let Some(p) = self.forms_popup() {
            let row = p.geometry.as_ref().and_then(|g| g.row_at(x, y));
            let selectable = row.filter(|&r| {
                self.forms_dom(|d, _| {
                    widget::select_rows(d, p.select)
                        .get(r)
                        .is_some_and(|r| !r.group && !value::option_disabled(d, r.node))
                })
                .unwrap_or(false)
            });
            if selectable.is_some()
                && selectable != p.highlighted
                && let Some(doc) = self.doc.as_mut()
            {
                if let Some(pp) = doc.engine.borrow_mut().forms.popup.as_mut() {
                    pp.highlighted = selectable;
                }
                doc.dirty = true;
                doc.next_render_at = Instant::now();
            }
            return;
        }
        if self.input.buttons & 1 == 0 {
            return;
        }
        let drag = self.doc.as_ref().and_then(|d| d.engine.borrow().forms.drag);
        match drag {
            Some(Drag::Text(el)) => {
                if let Some(off) = self.forms_offset_at(el, x, y) {
                    self.forms_move(el, |ed| ed.move_to(off, true));
                }
            }
            Some(Drag::Range(el, _)) => {
                let Some(c) = self.forms_content_box(el) else {
                    return;
                };
                let v = self.forms_dom(|d, _| widget::range_value_at(d, el, x - c.x, c.width));
                if let Some(v) = v
                    && self.forms_set_number(el, v)
                {
                    self.fire_input(el);
                }
            }
            None => {}
        }
    }

    /// Pages without scripts: focus follows the press.
    pub(super) fn forms_static_focus(&mut self, x: f32, y: f32) {
        let target = self.element_at(x, y);
        let focus = self
            .forms_dom(|d, _| {
                let t = target?;
                std::iter::once(t)
                    .chain(d.ancestors(t))
                    .find(|&n| owner::is_focusable(d, n))
            })
            .flatten();
        self.forms_set_focus(focus, false);
    }

    /// Pages without scripts: the activation behaviour of a click on
    /// `target` (labels, check boxes, radio buttons, submit and reset
    /// buttons). Returns `true` if a control handled the click.
    pub(super) fn forms_static_activate(&mut self, target: NodeId) -> bool {
        let el = self
            .forms_dom(|d, _| {
                std::iter::once(target)
                    .chain(d.ancestors(target))
                    .find(|&n| {
                        types::is_html(d, n, "label")
                            || types::is_html(d, n, "button")
                            || types::is_html(d, n, "input")
                    })
            })
            .flatten();
        let Some(el) = el else { return false };
        if self
            .forms_dom(|d, _| types::is_html(d, el, "label"))
            .unwrap_or(false)
        {
            let control = self
                .forms_dom(|d, _| owner::labeled_control(d, el))
                .flatten();
            if let Some(c) = control
                && c != target
            {
                if self
                    .forms_dom(|d, _| owner::is_focusable(d, c))
                    .unwrap_or(false)
                {
                    self.forms_set_focus(Some(c), false);
                }
                self.forms_activate_control(c);
            }
            return true;
        }
        self.forms_activate_control(el)
    }

    fn forms_activate_control(&mut self, el: NodeId) -> bool {
        let kind = self.forms_dom(|d, _| types::control_kind(d, el)).flatten();
        if self
            .forms_dom(|d, _| owner::is_disabled(d, el))
            .unwrap_or(true)
        {
            return true;
        }
        match kind {
            Some(ControlKind::Input(InputType::Checkbox | InputType::Radio)) => {
                self.forms_dom_mut(|d, _| activation::pre_activate(d, el));
                self.invalidate_forms_style();
                true
            }
            Some(
                ControlKind::Input(InputType::Submit | InputType::Image)
                | ControlKind::Button(types::ButtonType::Submit),
            ) => {
                if let Some(form) = self.forms_dom(|d, _| owner::form_owner(d, el)).flatten() {
                    self.forms_static_submit(form, Some(el));
                }
                true
            }
            Some(
                ControlKind::Input(InputType::Reset)
                | ControlKind::Button(types::ButtonType::Reset),
            ) => {
                if let Some(form) = self.forms_dom(|d, _| owner::form_owner(d, el)).flatten() {
                    self.forms_dom_mut(|d, _| value::reset_form(d, form));
                }
                true
            }
            Some(ControlKind::Input(_) | ControlKind::Button(_)) => true,
            _ => false,
        }
    }

    /// Shows the validation bubble for `el` and focuses it.
    pub(super) fn forms_show_bubble(&mut self, el: NodeId, message: String) {
        if let Some(doc) = self.doc.as_mut() {
            doc.engine.borrow_mut().forms.bubble = Some(Bubble {
                element: el,
                message,
                until: Instant::now() + crate::forms::BUBBLE_TIME,
            });
            doc.dirty = true;
            doc.next_render_at = Instant::now();
        }
    }

    /// Pages without scripts: validation, then the submission navigation.
    fn forms_static_submit(&mut self, form: NodeId, submitter: Option<NodeId>) {
        let novalidate = self
            .forms_dom(|d, _| submit::no_validate(d, form, submitter))
            .unwrap_or(true);
        if !novalidate {
            let first = self
                .forms_dom(|d, _| {
                    validity::invalid_controls(d, form)
                        .first()
                        .map(|&e| (e, validity::validation_message(d, e)))
                })
                .flatten();
            if let Some((el, msg)) = first {
                if self
                    .forms_dom(|d, _| owner::is_focusable(d, el))
                    .unwrap_or(false)
                {
                    self.forms_set_focus(Some(el), false);
                }
                self.forms_show_bubble(el, msg);
                return;
            }
        }
        let plan = {
            let Some(doc) = self.doc.as_ref() else { return };
            let base = doc.base_url().clone();
            let url = doc.url.clone();
            self.forms_dom(|d, _| submit::plan(d, form, submitter, &base, &url))
                .flatten()
        };
        if let Some(mut plan) = plan {
            let Some(doc) = self.doc.as_mut() else { return };
            match doc.static_submission(&plan.url) {
                Some((url, csp)) => {
                    plan.url = url;
                    if let Some(csp) = csp {
                        let url = plan.url.clone();
                        self.send(FromRenderer::NavigationGuard { url, csp });
                    }
                }
                None => return,
            }
            self.forms_navigate(plan);
        }
    }

    /// Hands a planned submission to the browser.
    pub(super) fn forms_navigate(&mut self, plan: submit::Submission) {
        match (plan.method, plan.body) {
            (submit::Method::Post, Some(body)) => self.send(FromRenderer::NavigatePost {
                url: plan.url,
                body,
                content_type: plan.content_type.unwrap_or_default(),
            }),
            _ if plan.target.eq_ignore_ascii_case("_blank") => self.send(FromRenderer::OpenUrl {
                url: plan.url,
                disposition: Disposition::NewForegroundTab,
            }),
            _ => self.send(FromRenderer::Navigate {
                url: plan.url,
                replace: false,
            }),
        }
    }

    /// Clicks `el` (a synthetic click through the page, or the static
    /// activation behaviour).
    fn forms_click(&mut self, el: NodeId) {
        let Some(doc) = self.doc.as_mut() else { return };
        if doc.has_page() {
            doc.with_page(|p| p.click_element(el));
            doc.after_script();
            self.process_outbox();
        } else {
            self.forms_activate_control(el);
        }
    }

    /// Implicit submission from a text field of `form`.
    fn forms_implicit_submit(&mut self, form: NodeId) {
        let Some(doc) = self.doc.as_mut() else { return };
        if doc.has_page() {
            doc.with_page(|p| p.implicit_submission(form));
            doc.after_script();
            self.process_outbox();
            return;
        }
        let (default, blocking) = self
            .forms_dom(|d, _| {
                let blocking = owner::listed_elements(d, form)
                    .into_iter()
                    .filter(|&e| {
                        matches!(types::control_kind(d, e), Some(ControlKind::Input(t)) if t.blocks_implicit_submission())
                    })
                    .count();
                (owner::default_button(d, form), blocking)
            })
            .unwrap_or((None, 0));
        match default {
            Some(b) => {
                self.forms_activate_control(b);
            }
            None if blocking <= 1 => self.forms_static_submit(form, None),
            None => {}
        }
    }

    // ------------------------------------------------------------ keyboard

    /// Key presses for form controls (after `keydown` / `keypress` were not
    /// canceled). Returns `true` if the key was handled.
    pub(super) fn forms_key(&mut self, key: &str, text: Option<&str>, m: ClickModifiers) -> bool {
        if let Some(doc) = self.doc.as_ref() {
            doc.engine.borrow_mut().forms.bubble = None;
        }
        // An open drop-down takes the keyboard.
        if let Some(p) = self.forms_popup() {
            match key {
                "ArrowDown" | "ArrowUp" => {
                    let step = if key == "ArrowDown" { 1 } else { -1 };
                    if let Some(r) = self.next_option_row(p.select, p.highlighted, step)
                        && let Some(doc) = self.doc.as_mut()
                    {
                        if let Some(pp) = doc.engine.borrow_mut().forms.popup.as_mut() {
                            pp.highlighted = Some(r);
                            // Keep the row visible.
                            if let Some(g) = &pp.geometry {
                                let top = r as f32 * g.row_height;
                                let h = g.rect.height() - 2.0;
                                if top < pp.scroll {
                                    pp.scroll = top;
                                } else if top + g.row_height > pp.scroll + h {
                                    pp.scroll = top + g.row_height - h;
                                }
                            }
                        }
                        doc.dirty = true;
                        doc.next_render_at = Instant::now();
                    }
                }
                "Enter" | " " => {
                    self.forms_close_popup();
                    if let Some(r) = p.highlighted
                        && let Some(o) = self.row_node(p.select, r)
                    {
                        self.forms_choose_option(p.select, o, false);
                    }
                }
                "Escape" | "Tab" => self.forms_close_popup(),
                _ => {}
            }
            return true;
        }
        if key == "Tab" && !m.ctrl && !m.alt && !m.meta {
            self.forms_tab(m.shift);
            return true;
        }
        let Some(el) = self.forms_focused() else {
            return false;
        };
        let Some(w) = self.forms_dom(|d, _| widget::widget_for(d, el)).flatten() else {
            // Buttons: Enter / Space activate.
            let is_button = self
                .forms_dom(|d, _| types::is_html(d, el, "button"))
                .unwrap_or(false);
            if is_button && (key == "Enter" || key == " ") {
                self.forms_click(el);
                return true;
            }
            return false;
        };
        let word = m.ctrl || m.alt;
        match w {
            Widget::TextField(_) | Widget::TextArea => {
                let multiline = w == Widget::TextArea;
                match key {
                    "Backspace" => self.forms_edit(el, |ed| ed.delete(false, word)),
                    "Delete" => self.forms_edit(el, |ed| ed.delete(true, word)),
                    "ArrowLeft" => {
                        self.forms_move(el, |ed| ed.move_horizontal(false, word, m.shift))
                    }
                    "ArrowRight" => {
                        self.forms_move(el, |ed| ed.move_horizontal(true, word, m.shift))
                    }
                    "Home" => self.forms_move(el, |ed| {
                        if m.ctrl {
                            ed.move_document_edge(false, m.shift)
                        } else {
                            ed.move_line_edge(false, m.shift)
                        }
                    }),
                    "End" => self.forms_move(el, |ed| {
                        if m.ctrl {
                            ed.move_document_edge(true, m.shift)
                        } else {
                            ed.move_line_edge(true, m.shift)
                        }
                    }),
                    "ArrowUp" | "ArrowDown" => {
                        let down = key == "ArrowDown";
                        if w == Widget::TextField(InputType::Number) {
                            if self.forms_step(el, if down { -1.0 } else { 1.0 }) {
                                self.fire_input(el);
                            }
                        } else if multiline {
                            match self.forms_vertical(el, down) {
                                Some(to) => self.forms_move(el, |ed| ed.move_to(to, m.shift)),
                                None => {
                                    self.forms_move(el, |ed| ed.move_document_edge(down, m.shift))
                                }
                            }
                        } else {
                            self.forms_move(el, |ed| ed.move_document_edge(down, m.shift));
                        }
                    }
                    "Enter" if multiline => self.forms_edit(el, Editor::insert_line_break),
                    "Enter" => {
                        let changed = {
                            let v = self.forms_dom(|d, _| value::value(d, el));
                            let fv = self
                                .doc
                                .as_ref()
                                .and_then(|d| d.engine.borrow().forms.focus_value.clone());
                            v != fv
                        };
                        if changed {
                            self.fire_change(el);
                        }
                        if let Some(form) =
                            self.forms_dom(|d, _| owner::form_owner(d, el)).flatten()
                        {
                            self.forms_implicit_submit(form);
                        }
                    }
                    "a" | "A" if m.ctrl || m.meta => self.forms_move(el, Editor::select_all),
                    "c" | "C" | "x" | "X" if m.ctrl || m.meta => {
                        let password = w == Widget::TextField(InputType::Password);
                        if let Some(ed) = self.editor_for(el)
                            && !ed.selected_text().is_empty()
                            && !password
                        {
                            let t = ed.selected_text().to_owned();
                            CLIPBOARD.with(|c| c.borrow_mut().clone_from(&t));
                            self.send(FromRenderer::SetClipboard {
                                text: t,
                                html: None,
                            });
                            if key.eq_ignore_ascii_case("x") {
                                self.forms_edit(el, |ed| ed.cut().map(|(_, e)| e));
                            }
                        }
                    }
                    // The browser follows Ctrl+V with `EditCommand::Paste`
                    // carrying the system clipboard (`forms_paste`).
                    "v" | "V" if m.ctrl || m.meta => {}
                    _ => {
                        let printable = text
                            .filter(|t| !t.is_empty() && !t.chars().any(char::is_control))
                            .filter(|_| !m.ctrl && !m.meta || key == "Process");
                        let Some(t) = printable else { return false };
                        let ty = if key == "Process" {
                            "insertCompositionText"
                        } else {
                            "insertText"
                        };
                        let t = t.to_owned();
                        self.forms_edit(el, |ed| ed.insert(&t, ty));
                    }
                }
                true
            }
            Widget::Checkbox
            | Widget::Radio
            | Widget::InputButton
            | Widget::Color
            | Widget::File => match key {
                " " => {
                    self.forms_click(el);
                    true
                }
                "Enter" if w == Widget::InputButton => {
                    self.forms_click(el);
                    true
                }
                "Enter" if matches!(w, Widget::Checkbox | Widget::Radio) => {
                    if let Some(form) = self.forms_dom(|d, _| owner::form_owner(d, el)).flatten() {
                        self.forms_implicit_submit(form);
                    }
                    true
                }
                "ArrowDown" | "ArrowRight" | "ArrowUp" | "ArrowLeft" if w == Widget::Radio => {
                    let fwd = key == "ArrowDown" || key == "ArrowRight";
                    let next = self
                        .forms_dom(|d, _| {
                            let g: Vec<NodeId> = value::radio_group(d, el)
                                .into_iter()
                                .filter(|&r| !owner::is_disabled(d, r))
                                .collect();
                            let i = g.iter().position(|&r| r == el)?;
                            let n = g.len();
                            Some(if fwd {
                                g[(i + 1) % n]
                            } else {
                                g[(i + n - 1) % n]
                            })
                        })
                        .flatten();
                    if let Some(n) = next
                        && n != el
                    {
                        self.forms_set_focus(Some(n), true);
                        self.forms_click(n);
                    }
                    true
                }
                _ => false,
            },
            Widget::Select => {
                match key {
                    "ArrowDown" | "ArrowUp" if m.alt => self.forms_open_popup(el),
                    "ArrowDown" | "ArrowUp" | "ArrowRight" | "ArrowLeft" | "Home" | "End" => {
                        let cur = self.selected_row(el);
                        let r = match key {
                            "Home" => self.next_option_row(el, None, 1),
                            "End" => self.next_option_row(el, None, -1),
                            "ArrowDown" | "ArrowRight" => self.next_option_row(el, cur, 1),
                            _ => self.next_option_row(el, cur, -1),
                        };
                        if let Some(r) = r
                            && let Some(o) = self.row_node(el, r)
                        {
                            self.forms_choose_option(el, o, false);
                        }
                    }
                    " " | "F4" | "Enter" if key != "Enter" => self.forms_open_popup(el),
                    "Enter" => {
                        if let Some(form) =
                            self.forms_dom(|d, _| owner::form_owner(d, el)).flatten()
                        {
                            self.forms_implicit_submit(form);
                        }
                    }
                    _ => return false,
                }
                true
            }
            Widget::ListBox => {
                if !matches!(key, "ArrowDown" | "ArrowUp" | "Home" | "End") {
                    return false;
                }
                let cur = self.selected_row(el);
                let r = match key {
                    "Home" => self.next_option_row(el, None, 1),
                    "End" => self.next_option_row(el, None, -1),
                    "ArrowDown" => self.next_option_row(el, cur, 1),
                    _ => self.next_option_row(el, cur, -1),
                };
                if let Some(r) = r
                    && let Some(o) = self.row_node(el, r)
                {
                    self.forms_choose_option(el, o, false);
                }
                true
            }
            Widget::Range => {
                let info = self.forms_dom(|d, _| value::step_info(d, el));
                let Some(info) = info else { return false };
                let (lo, hi) = (info.min.unwrap_or(0.0), info.max.unwrap_or(100.0));
                let changed = match key {
                    "ArrowRight" | "ArrowUp" => self.forms_step(el, 1.0),
                    "ArrowLeft" | "ArrowDown" => self.forms_step(el, -1.0),
                    "PageUp" | "PageDown" => {
                        let cur = self
                            .forms_dom(|d, _| parse_valid_float(&value::value(d, el)))
                            .flatten()
                            .unwrap_or(lo);
                        let delta = (hi - lo) / 10.0 * if key == "PageUp" { 1.0 } else { -1.0 };
                        self.forms_set_number(el, cur + delta)
                    }
                    "Home" => self.forms_set_number(el, lo),
                    "End" => self.forms_set_number(el, hi),
                    _ => return false,
                };
                if changed {
                    self.fire_input(el);
                    self.fire_change(el);
                }
                true
            }
            Widget::MediaControls => {
                let action = match key {
                    " " | "Enter" | "k" => MediaControl::Toggle,
                    "ArrowLeft" => MediaControl::SeekBy(-5.0),
                    "ArrowRight" => MediaControl::SeekBy(5.0),
                    "ArrowUp" => MediaControl::VolumeBy(0.1),
                    "ArrowDown" => MediaControl::VolumeBy(-0.1),
                    "Home" => MediaControl::SeekFraction(0.0),
                    "End" => MediaControl::SeekFraction(1.0),
                    "m" => MediaControl::Mute,
                    "f" if self
                        .forms_dom(|d, _| widget::is_video_controls(d, el))
                        .unwrap_or(false) =>
                    {
                        MediaControl::Fullscreen
                    }
                    _ => return false,
                };
                self.media_control(el, action);
                true
            }
            Widget::Progress | Widget::Meter => false,
        }
    }

    /// Runs an action of `<audio controls>` or `<video controls>` (a user
    /// gesture).
    fn media_control(&mut self, el: NodeId, action: MediaControl) {
        if let Some(doc) = self.doc.as_mut() {
            doc.with_page(|p| p.media_control(el, action));
            doc.dirty = true;
            doc.next_render_at = Instant::now();
            doc.after_script();
        }
        self.process_outbox();
    }

    /// Caret blink and bubble expiry deadlines.
    pub(super) fn forms_deadline(&self) -> Option<Instant> {
        let doc = self.doc.as_ref()?;
        let (dom, _) = doc.dom()?;
        let e = doc.engine.borrow();
        let now = Instant::now();
        // The caret of editable content blinks too (selection.rs).
        let blink = e.forms.next_blink(&dom, now).or_else(|| {
            e.selection
                .painted_caret
                .is_some()
                .then(|| e.selection.next_blink(now))
        });
        let bubble = e.forms.bubble.as_ref().map(|b| b.until);
        let linger = e.forms.media_linger.map(|(_, until)| until);
        [blink, bubble, linger].into_iter().flatten().min()
    }

    /// Repaints for the caret blink / an expired bubble when due.
    pub(super) fn forms_tick(&mut self) {
        let now = Instant::now();
        let Some(doc) = self.doc.as_mut() else { return };
        let due = {
            let Some((dom, _)) = doc.dom() else { return };
            let e = doc.engine.borrow();
            let blinking = (e.forms.next_blink(&dom, now).is_some()
                && e.forms.painted_caret != Some(e.forms.caret_on(now)))
                || e.selection
                    .painted_caret
                    .is_some_and(|c| c != e.selection.caret_on(now));
            let expired = e.forms.bubble.as_ref().is_some_and(|b| now >= b.until);
            let lingered = e.forms.media_linger.is_some_and(|(_, until)| now >= until);
            blinking || expired || lingered
        };
        if due {
            let mut e = doc.engine.borrow_mut();
            if e.forms.media_linger.is_some_and(|(_, until)| now >= until) {
                // A playing video's control bar hides now.
                e.forms.media_linger = None;
            }
            drop(e);
            doc.dirty = true;
        }
    }
}

fn t_is_number(w: Widget) -> bool {
    w == Widget::TextField(InputType::Number)
}
