//! User interaction with page text and the top layer: mouse selection
//! (drag, double-click word, triple-click paragraph, Shift+click extend,
//! `user-select`), Ctrl+A, copy / cut / paste (`copy`/`cut`/`paste` events,
//! the system clipboard through the browser), editing of `contentEditable`
//! content and `designMode` documents (typing, Backspace/Delete,
//! Enter/Shift+Enter, caret movement, undo/redo, formatting shortcuts),
//! light dismiss of popovers and Escape for popovers and modal dialogs,
//! and find in page.
//!
//! The selection lives in the DOM (`rustomium_dom::SelectionData`); edits
//! on scripted pages go through the editing prelude (`beforeinput`,
//! `input`, undo stack), see `rustomium_bindings::editing`.

use rustomium_dom::{BoundaryPoint, Dom, NodeId, RangeBounds, SelectionDirection};
use rustomium_script::InitValue;
use rustomium_style::computed::StyleLookup;
use rustomium_style::ui::UserSelect;

use super::Renderer;
use crate::protocol::{ClickModifiers, EditCommand, FromRenderer};

/// A mouse selection in progress.
#[derive(Debug, Clone, Copy)]
pub(super) struct SelectDrag {
    /// The range selected by the press (a caret, word or paragraph).
    anchor: RangeBounds,
    /// 1: characters, 2: words, 3: paragraphs.
    granularity: u32,
}

fn order(dom: &Dom, a: BoundaryPoint, b: BoundaryPoint) -> std::cmp::Ordering {
    if !dom.contains(a.node) || !dom.contains(b.node) || dom.root(a.node) != dom.root(b.node) {
        return std::cmp::Ordering::Equal;
    }
    dom.compare_points(a, b)
}

fn is_block_element(
    dom: &Dom,
    styles: Option<&rustomium_style::ComputedStyles>,
    n: NodeId,
) -> bool {
    use rustomium_style::computed::{Display, DisplayOutside};
    if dom.element(n).is_none() {
        return false;
    }
    match styles.and_then(|s| s.element_styles(n)) {
        Some(s) => match s.primary.display {
            Display::Normal { outside, .. } => outside == DisplayOutside::Block,
            _ => false,
        },
        None => true,
    }
}

impl Renderer {
    // ------------------------------------------------------------ helpers

    fn sel_dom<R>(&self, f: impl FnOnce(&Dom, NodeId) -> R) -> Option<R> {
        let doc = self.doc.as_ref()?;
        let (dom, document) = doc.dom()?;
        Some(f(&dom, document))
    }

    /// The DOM point under a document position.
    fn caret_at(&self, x: f32, y: f32) -> Option<BoundaryPoint> {
        let doc = self.doc.as_ref()?;
        let (dom, document) = doc.dom()?;
        let mut engine = doc.engine.borrow_mut();
        let hit = engine.hit_test(&dom, document, x, y);
        // Points inside frames select nothing in this document.
        if hit.is_some_and(|h| dom.contains(h) && dom.node_document(h) != document) {
            return None;
        }
        let tree = engine.ensure_layout(&dom, document);
        crate::selection::caret_position(tree, &dom, hit, x, y)
    }

    /// The used `user-select` of the element containing `node`, and the
    /// element with `user-select: all` if any.
    fn user_select(&self, node: NodeId) -> (UserSelect, Option<NodeId>) {
        let Some(doc) = self.doc.as_ref() else {
            return (UserSelect::Text, None);
        };
        let Some((dom, document)) = doc.dom() else {
            return (UserSelect::Text, None);
        };
        let mut engine = doc.engine.borrow_mut();
        engine.ensure_layout(&dom, document);
        let styles = engine.styles();
        if !dom.contains(node) {
            return (UserSelect::Text, None);
        }
        let mut cur = if dom.element(node).is_some() {
            Some(node)
        } else {
            dom.parent_element(node)
        };
        let mut used = UserSelect::Auto;
        let mut all = None;
        while let Some(n) = cur {
            if let Some(s) = styles.and_then(|s| s.element_styles(n)) {
                match s.primary.user_select {
                    UserSelect::Auto => {}
                    UserSelect::All => {
                        all = Some(n);
                        used = UserSelect::All;
                    }
                    u if used == UserSelect::Auto => used = u,
                    _ => {}
                }
            }
            cur = dom.parent_element(n);
        }
        if used == UserSelect::Auto {
            used = UserSelect::Text;
        }
        (used, all)
    }

    /// Sets the selection (and tells the page).
    pub(super) fn set_page_selection(&mut self, b: Option<RangeBounds>, dir: SelectionDirection) {
        let Some(doc) = self.doc.as_mut() else { return };
        let changed = doc
            .with_dom_mut(|d, document| {
                let old = crate::selection::current_selection(d, document);
                if old == b {
                    return false;
                }
                d.set_selection(document, b, dir);
                true
            })
            .unwrap_or(false);
        doc.engine.borrow_mut().selection.reset_caret();
        if changed && doc.has_page() {
            doc.with_page(|p| p.call_hook("selectionChanged", &[]));
            doc.after_script();
        }
    }

    fn extend_to(&mut self, anchor: RangeBounds, focus: RangeBounds) {
        let r = self.sel_dom(|d, _| {
            if order(d, focus.start, anchor.start) == std::cmp::Ordering::Less {
                (
                    RangeBounds {
                        start: focus.start,
                        end: anchor.end,
                    },
                    SelectionDirection::Backwards,
                )
            } else {
                (
                    RangeBounds {
                        start: anchor.start,
                        end: focus.end,
                    },
                    SelectionDirection::Forwards,
                )
            }
        });
        if let Some((b, dir)) = r {
            self.set_page_selection(Some(b), dir);
        }
    }

    /// The unit (caret, word, paragraph) at a point.
    fn unit_at(&self, p: BoundaryPoint, granularity: u32) -> RangeBounds {
        let doc = match self.doc.as_ref() {
            Some(d) => d,
            None => return RangeBounds::collapsed_at(p),
        };
        let Some((dom, _)) = doc.dom() else {
            return RangeBounds::collapsed_at(p);
        };
        match granularity {
            2 => crate::selection::word_at(&dom, p).unwrap_or(RangeBounds::collapsed_at(p)),
            g if g >= 3 => {
                let engine = doc.engine.borrow();
                let styles = engine.styles();
                crate::selection::paragraph_at(&dom, p, |n| is_block_element(&dom, styles, n))
                    .unwrap_or(RangeBounds::collapsed_at(p))
            }
            _ => RangeBounds::collapsed_at(p),
        }
    }

    // ------------------------------------------------------------ mouse

    /// A primary-button press not canceled by the page (and not taken by a
    /// form control): starts a selection.
    pub(super) fn selection_press(
        &mut self,
        x: f32,
        y: f32,
        modifiers: ClickModifiers,
        count: u32,
    ) {
        let Some(p) = self.caret_at(x, y) else {
            self.set_page_selection(None, SelectionDirection::Directionless);
            return;
        };
        let (us, all) = self.user_select(p.node);
        if us == UserSelect::None {
            return;
        }
        let mut unit = self.unit_at(p, count);
        if let Some(a) = all
            && let Some(len) = self.sel_dom(|d, _| d.node_length(a))
        {
            unit = RangeBounds {
                start: BoundaryPoint::new(a, 0),
                end: BoundaryPoint::new(a, len),
            };
        }
        let current = self.sel_dom(crate::selection::current_selection).flatten();
        if modifiers.shift
            && let Some(cur) = current
        {
            // Extend from the existing anchor.
            let anchor = self
                .sel_dom(|d, doc| d.selection(doc).and_then(|s| s.anchor()))
                .flatten()
                .unwrap_or(cur.start);
            let a = RangeBounds::collapsed_at(anchor);
            self.extend_to(a, unit);
            self.input.select_drag = Some(SelectDrag {
                anchor: a,
                granularity: count.min(3),
            });
            return;
        }
        self.set_page_selection(Some(unit), SelectionDirection::Forwards);
        self.input.select_drag = Some(SelectDrag {
            anchor: unit,
            granularity: count.min(3),
        });
    }

    /// The pointer moved with the button down: extends the selection.
    pub(super) fn selection_drag(&mut self, x: f32, y: f32) {
        let Some(drag) = self.input.select_drag else {
            return;
        };
        if self.input.buttons & 1 == 0 {
            self.input.select_drag = None;
            return;
        }
        let Some(p) = self.caret_at(x, y) else { return };
        if self.user_select(p.node).0 == UserSelect::None {
            return;
        }
        let unit = self.unit_at(p, drag.granularity);
        self.extend_to(drag.anchor, unit);
    }

    /// The primary button was released.
    pub(super) fn selection_release(&mut self) {
        self.input.select_drag = None;
    }

    /// Light dismiss of popovers for a press on `target`.
    pub(super) fn light_dismiss(&mut self, target: Option<NodeId>) {
        let Some(doc) = self.doc.as_mut() else { return };
        if !doc.has_page() {
            return;
        }
        doc.with_page(|p| p.call_hook("lightDismiss", &[InitValue::Node(target)]));
        doc.after_script();
    }

    // ------------------------------------------------------------ keys

    /// Whether the selection is in editable content (scripted pages).
    fn selection_editable(&self) -> bool {
        self.sel_dom(|d, doc| {
            crate::selection::current_selection(d, doc)
                .is_some_and(|b| crate::selection::is_editable(d, b.start.node))
        })
        .unwrap_or(false)
    }

    fn edit_input(&mut self, input_type: &str, data: Option<&str>) -> bool {
        let Some(doc) = self.doc.as_mut() else {
            return false;
        };
        let args = [
            InitValue::Str(input_type.to_owned()),
            match data {
                Some(t) => InitValue::Str(t.to_owned()),
                None => InitValue::Node(None),
            },
        ];
        let r = doc.with_page(|p| p.call_hook("editInput", &args)).flatten();
        doc.after_script();
        doc.engine.borrow_mut().selection.reset_caret();
        self.scroll_caret_into_view();
        r.unwrap_or(false)
    }

    fn modify_selection(&mut self, extend: bool, forward: bool, word: bool) {
        let Some(doc) = self.doc.as_mut() else { return };
        let args = [
            InitValue::Str(if extend { "extend" } else { "move" }.into()),
            InitValue::Str(if forward { "forward" } else { "backward" }.into()),
            InitValue::Str(if word { "word" } else { "character" }.into()),
        ];
        doc.with_page(|p| p.call_hook("modifySelection", &args));
        doc.after_script();
        doc.engine.borrow_mut().selection.reset_caret();
    }

    /// Moves the caret a line up / down, or to the line start / end.
    fn move_line(&mut self, extend: bool, how: LineMove) {
        let target = (|| {
            let doc = self.doc.as_ref()?;
            let (dom, document) = doc.dom()?;
            let sel = dom.selection(document)?;
            let focus = sel.focus()?;
            let mut engine = doc.engine.borrow_mut();
            let tree = engine.ensure_layout(&dom, document);
            let r = crate::selection::caret_rect(tree, &dom, focus)?;
            let host = editing_root(&dom, focus.node);
            let (x, y) = match how {
                LineMove::Up => (r.x, r.y - r.height * 0.5),
                LineMove::Down => (r.x, r.y + r.height * 1.5),
                LineMove::Start => (-1.0e6, r.y + r.height * 0.5),
                LineMove::End => (1.0e6, r.y + r.height * 0.5),
            };
            let p = crate::selection::caret_position(tree, &dom, host, x, y)?;
            let anchor = sel.anchor()?;
            Some((anchor, p))
        })();
        let Some((anchor, p)) = target else { return };
        if extend {
            self.extend_to(
                RangeBounds::collapsed_at(anchor),
                RangeBounds::collapsed_at(p),
            );
        } else {
            self.set_page_selection(
                Some(RangeBounds::collapsed_at(p)),
                SelectionDirection::Directionless,
            );
        }
        self.scroll_caret_into_view();
    }

    /// Scrolls so the caret of an editable selection is visible.
    fn scroll_caret_into_view(&mut self) {
        let target = (|| {
            let doc = self.doc.as_ref()?;
            let (dom, document) = doc.dom()?;
            let p = crate::selection::editable_caret(&dom, document)?;
            let mut engine = doc.engine.borrow_mut();
            let tree = engine.ensure_layout(&dom, document);
            let r = crate::selection::caret_rect(tree, &dom, p)?;
            let (sx, sy) = engine.scroll;
            let vh = engine.viewport.height;
            let ny = if r.y < sy {
                r.y - 8.0
            } else if r.y + r.height > sy + vh {
                r.y + r.height - vh + 8.0
            } else {
                return None;
            };
            let pos = engine.clamp_scroll(&dom, document, sx, ny);
            Some(pos)
        })();
        if let Some((x, y)) = target {
            if let Some(doc) = self.doc.as_mut() {
                doc.engine.borrow_mut().scroll = (x, y);
            }
            self.send(FromRenderer::ScrollTo { x, y });
        }
    }

    /// Keys for page selection, editing, clipboard and the top layer, after
    /// `keydown` was not canceled and form controls did not take the key.
    /// Returns whether the key was handled.
    pub(super) fn selection_key(
        &mut self,
        key: &str,
        text: Option<&str>,
        m: ClickModifiers,
    ) -> bool {
        let cmd = m.ctrl || m.meta;
        if key == "Escape" {
            let Some(doc) = self.doc.as_mut() else {
                return false;
            };
            let r = doc.with_page(|p| p.call_hook("escape", &[])).flatten();
            doc.after_script();
            return r.unwrap_or(false);
        }
        if cmd && !m.alt {
            match key.to_ascii_lowercase().as_str() {
                "a" => {
                    self.select_all();
                    return true;
                }
                "c" => {
                    self.clipboard_copy(false);
                    return true;
                }
                "x" => {
                    self.clipboard_copy(true);
                    return true;
                }
                _ => {}
            }
        }
        if !self.has_page() || !self.selection_editable() {
            return false;
        }
        match key {
            "Backspace" => {
                let t = if cmd || m.alt {
                    "deleteWordBackward"
                } else {
                    "deleteContentBackward"
                };
                self.edit_input(t, None)
            }
            "Delete" => {
                let t = if cmd || m.alt {
                    "deleteWordForward"
                } else {
                    "deleteContentForward"
                };
                self.edit_input(t, None)
            }
            "Enter" => {
                let t = if m.shift {
                    "insertLineBreak"
                } else {
                    "insertParagraph"
                };
                self.edit_input(t, None)
            }
            "ArrowLeft" | "ArrowRight" => {
                let forward = key == "ArrowRight";
                let collapsed = self
                    .sel_dom(crate::selection::current_selection)
                    .flatten()
                    .is_some_and(|b| b.is_collapsed());
                if !m.shift && !collapsed {
                    // Collapse to the edge first.
                    if let Some(b) = self.sel_dom(crate::selection::current_selection).flatten() {
                        let p = if forward { b.end } else { b.start };
                        self.set_page_selection(
                            Some(RangeBounds::collapsed_at(p)),
                            SelectionDirection::Directionless,
                        );
                    }
                } else {
                    self.modify_selection(m.shift, forward, cmd || m.alt);
                }
                self.scroll_caret_into_view();
                true
            }
            "ArrowUp" => {
                self.move_line(m.shift, LineMove::Up);
                true
            }
            "ArrowDown" => {
                self.move_line(m.shift, LineMove::Down);
                true
            }
            "Home" => {
                self.move_line(m.shift, LineMove::Start);
                true
            }
            "End" => {
                self.move_line(m.shift, LineMove::End);
                true
            }
            _ if cmd && !m.alt => match key.to_ascii_lowercase().as_str() {
                "z" if m.shift => self.edit_input("historyRedo", None),
                "z" => self.edit_input("historyUndo", None),
                "y" => self.edit_input("historyRedo", None),
                "b" => self.edit_input("formatBold", None),
                "i" => self.edit_input("formatItalic", None),
                "u" => self.edit_input("formatUnderline", None),
                // The browser follows Ctrl+V with `EditCommand::Paste`.
                "v" => true,
                _ => false,
            },
            _ => {
                let printable = text
                    .filter(|t| !t.is_empty() && !t.chars().any(char::is_control))
                    .filter(|_| !cmd || key == "Process");
                match printable {
                    Some(t) => self.edit_input("insertText", Some(t)),
                    None => false,
                }
            }
        }
    }

    // ------------------------------------------------------------ commands

    fn select_all(&mut self) {
        let target = self.sel_dom(|d, document| {
            let sel = crate::selection::current_selection(d, document);
            let host = sel.and_then(|b| editing_root(d, b.start.node));
            host.or_else(|| {
                let root = d.document_element(document)?;
                d.children(root)
                    .find(|&c| d.is_html_element(c, "body"))
                    .or(Some(root))
            })
            .map(|t| (t, d.node_length(t)))
        });
        if let Some(Some((t, len))) = target {
            self.set_page_selection(
                Some(RangeBounds {
                    start: BoundaryPoint::new(t, 0),
                    end: BoundaryPoint::new(t, len),
                }),
                SelectionDirection::Forwards,
            );
        }
    }

    /// Copies (or cuts) the selection: the focused text control's, else
    /// the page's; `copy`/`cut` events on scripted pages.
    fn clipboard_copy(&mut self, cut: bool) {
        let control_text = self.forms_selected_text(false);
        if self.has_page() {
            let Some(doc) = self.doc.as_mut() else { return };
            let args = [
                InitValue::Str(if cut { "cut" } else { "copy" }.into()),
                match &control_text {
                    Some(t) => InitValue::Str(t.clone()),
                    None => InitValue::Node(None),
                },
            ];
            let done = doc
                .with_page(|p| p.call_hook("clipboardAction", &args))
                .flatten()
                .unwrap_or(false);
            doc.after_script();
            if done && cut && control_text.is_some() {
                self.forms_selected_text(true);
            }
            self.process_outbox();
            return;
        }
        let text = match control_text {
            Some(t) => {
                if cut {
                    self.forms_selected_text(true);
                }
                Some((t, None))
            }
            None => self
                .sel_dom(|d, document| {
                    let b = crate::selection::current_selection(d, document)?;
                    let doc = self.doc.as_ref()?;
                    let mut engine = doc.engine.borrow_mut();
                    let tree = engine.ensure_layout(d, document);
                    let text = crate::selection::rendered_text(tree, d, &b);
                    Some((text, Some(d.serialize_range(&b))))
                })
                .flatten(),
        };
        if let Some((text, html)) = text.filter(|(t, _)| !t.is_empty()) {
            self.send(FromRenderer::SetClipboard { text, html });
        }
    }

    /// An editing command from the browser UI.
    pub(super) fn edit_command(&mut self, cmd: EditCommand) {
        match cmd {
            EditCommand::Copy => self.clipboard_copy(false),
            EditCommand::Cut => self.clipboard_copy(true),
            EditCommand::SelectAll => {
                if !self.forms_select_all() {
                    self.select_all();
                }
            }
            EditCommand::Paste { text, html, png } => {
                let mut go = true;
                if self.has_page()
                    && let Some(doc) = self.doc.as_mut()
                {
                    let args = [
                        InitValue::Str("paste".into()),
                        InitValue::Str(text.clone()),
                        match &html {
                            Some(h) => InitValue::Str(h.clone()),
                            None => InitValue::Node(None),
                        },
                        // Decoded and encoded again before the page sees it.
                        match png
                            .filter(|p| png_size_ok(p))
                            .and_then(|p| rustomium_gfx::RgbaImage::from_png(&p).ok())
                            .and_then(|i| i.to_png().ok())
                        {
                            Some(p) => InitValue::Bytes(p),
                            None => InitValue::Node(None),
                        },
                    ];
                    go = doc
                        .with_page(|p| p.call_hook("clipboardAction", &args))
                        .flatten()
                        .unwrap_or(true);
                    doc.after_script();
                }
                if go {
                    self.forms_paste(&text);
                }
            }
        }
    }

    /// The answer to a `navigator.clipboard.read()` / `readText()`
    /// request.
    pub(super) fn clipboard_data(
        &mut self,
        id: u64,
        data: Option<crate::protocol::ClipboardContents>,
    ) {
        let Some(doc) = self.doc.as_mut() else { return };
        let data = data.map(|d| rustomium_bindings::editing::ClipboardData {
            text: d.text,
            html: d.html,
            png: d.png,
            custom: d.custom,
        });
        doc.with_page(|p| p.deliver_clipboard(id, data));
        doc.after_script();
    }

    // ------------------------------------------------------------ find

    /// Find in page: highlights the matches and moves the current one.
    pub(super) fn find(&mut self, query: &str, forward: bool, next: bool) {
        let result = (|| {
            let doc = self.doc.as_mut()?;
            doc.dirty = true;
            let (dom, document) = doc.dom()?;
            let mut engine = doc.engine.borrow_mut();
            engine.ensure_layout(&dom, document);
            let same = engine
                .selection
                .find
                .as_ref()
                .is_some_and(|f| f.query == query && f.dom_version == dom.version());
            let tree_matches = if same {
                None
            } else {
                Some(crate::selection::find_matches(
                    engine.ensure_layout(&dom, document),
                    query,
                    crate::selection::MAX_FIND_MATCHES,
                ))
            };
            let (sx, sy) = engine.scroll;
            let viewport = (engine.viewport.width, engine.viewport.height);
            let state = engine
                .selection
                .find
                .get_or_insert_with(crate::selection::FindState::default);
            if let Some(m) = tree_matches {
                let keep = state.query == query;
                state.query = query.to_owned();
                state.matches = m;
                state.dom_version = dom.version();
                if !keep {
                    state.current = None;
                }
            }
            let n = state.matches.len();
            state.current = if n == 0 {
                None
            } else {
                match (state.current, next) {
                    (Some(c), true) if forward => Some((c + 1) % n),
                    (Some(c), true) => Some((c + n - 1) % n),
                    (Some(c), false) if c < n => Some(c),
                    _ => {
                        // The first match at or after the viewport top.
                        let i = state
                            .matches
                            .iter()
                            .position(|m| m.rect.y >= sy)
                            .unwrap_or(0);
                        Some(if forward { i } else { (i + n - 1) % n })
                    }
                }
            };
            let scroll = state.current.and_then(|c| {
                let r = state.matches[c].rect;
                let visible = r.y >= sy
                    && r.y + r.height <= sy + viewport.1
                    && r.x >= sx
                    && r.x + r.width <= sx + viewport.0;
                (!visible).then_some((
                    (r.x - viewport.0 / 2.0).max(0.0),
                    (r.y - viewport.1 / 2.0).max(0.0),
                ))
            });
            let counts = (n as u32, state.current.map_or(0, |c| c as u32 + 1));
            let scroll = scroll.map(|(x, y)| engine.clamp_scroll(&dom, document, x, y));
            if let Some(pos) = scroll {
                engine.scroll = pos;
            }
            Some((counts, scroll))
        })();
        let Some(((matches, active), scroll)) = result else {
            self.send(FromRenderer::FindResult {
                matches: 0,
                active: 0,
            });
            return;
        };
        if let Some((x, y)) = scroll {
            self.send(FromRenderer::ScrollTo { x, y });
        }
        self.send(FromRenderer::FindResult { matches, active });
    }

    /// The find bar closed.
    pub(super) fn stop_find(&mut self) {
        if let Some(doc) = self.doc.as_mut() {
            doc.engine.borrow_mut().selection.find = None;
            doc.dirty = true;
        }
    }
}

#[derive(Debug, Clone, Copy)]
enum LineMove {
    Up,
    Down,
    Start,
    End,
}

/// The editing host of `node` (contenteditable / designMode body).
fn editing_root(dom: &Dom, node: NodeId) -> Option<NodeId> {
    if !crate::selection::is_editable(dom, node) {
        return None;
    }
    let doc = dom.node_document(node);
    if dom.document_data(doc).is_some_and(|d| d.design_mode) {
        let root = dom.document_element(doc)?;
        return dom
            .children(root)
            .find(|&c| dom.is_html_element(c, "body"))
            .or(Some(root));
    }
    let mut host = None;
    let mut cur = Some(node);
    while let Some(n) = cur {
        if let Some(v) = dom
            .element(n)
            .and_then(|e| e.attribute_ns(None, "contenteditable"))
        {
            if v.eq_ignore_ascii_case("false") {
                break;
            }
            host = Some(n);
        }
        cur = dom.parent(n);
    }
    host
}

/// Whether a PNG's declared size decodes within the clipboard's image
/// limit (checked before decoding).
fn png_size_ok(p: &[u8]) -> bool {
    if p.len() < 24 || &p[12..16] != b"IHDR" {
        return false;
    }
    let dim = |i: usize| u64::from(u32::from_be_bytes([p[i], p[i + 1], p[i + 2], p[i + 3]]));
    dim(16) * dim(20) * 4 <= crate::protocol::MAX_CLIPBOARD_IMAGE_LEN as u64
}
