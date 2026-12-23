//! Editing: `contentEditable` / `designMode` editability, the editing
//! operations behind user typing and `document.execCommand()`, a basic
//! undo stack, and the natives of the editing prelude (`editing.js`:
//! `execCommand`, `beforeinput`/`input`, clipboard events and
//! `navigator.clipboard`, the popover API, `<dialog>`, CSSOM View caret
//! and range geometry).
//!
//! <https://html.spec.whatwg.org/multipage/interaction.html#editing-2>,
//! <https://w3c.github.io/editing/docs/execCommand/>,
//! <https://w3c.github.io/input-events/>
//!
//! Editing operates on the document's selection
//! ([`rustomium_dom::SelectionData`]) and mutates the tree through
//! [`crate::dom::mutation`], so mutation observers and live ranges see
//! every change. The behaviour follows what browsers do for the common
//! cases (Enter splits the block, or wraps inline content of the editing
//! host in a `div`; Shift+Enter inserts a `br`; Backspace at the start of
//! a block joins it with the previous one) rather than the full
//! execCommand draft.

use oxide_js::vm::{CallCtx, JsResult, PropertyKey, Value, Vm};
use rustomium_dom::{BoundaryPoint, Dom, NodeData, NodeId, RangeBounds, SelectionDirection};

use crate::dom::node::{with_dom, with_dom_mut};
use crate::dom::range as ranges;
use crate::dom::selection;
use crate::state::env;

/// The `contenteditable` state of an element's own attribute.
fn own_state(d: &Dom, el: NodeId) -> Option<EditState> {
    let e = d.element(el)?;
    if e.namespace != Some(rustomium_dom::Namespace::Html) {
        return None;
    }
    let v = e.attribute_ns(None, "contenteditable")?;
    let v = v.to_ascii_lowercase();
    match v.as_str() {
        "" | "true" => Some(EditState::True),
        "plaintext-only" => Some(EditState::PlainText),
        "false" => Some(EditState::False),
        _ => None,
    }
}

/// A `contenteditable` state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EditState {
    /// `true` / empty.
    True,
    /// `plaintext-only`.
    PlainText,
    /// `false`.
    False,
}

/// Whether `doc` is in design mode.
pub fn design_mode(d: &Dom, doc: NodeId) -> bool {
    d.document_data(doc).is_some_and(|x| x.design_mode)
}

/// The editability of `node`: `None` if not editable, else whether it is
/// plain-text only.
pub fn editability(d: &Dom, node: NodeId) -> Option<EditState> {
    if !d.contains(node) {
        return None;
    }
    let doc = d.node_document(node);
    if design_mode(d, doc) && d.shadow_including_root(node) == doc {
        return Some(EditState::True);
    }
    let mut cur = Some(node);
    while let Some(n) = cur {
        if let Some(s) = own_state(d, n) {
            return (s != EditState::False).then_some(s);
        }
        cur = d.parent(n);
    }
    None
}

/// Whether `node` is editable (or an editing host).
pub fn is_editable(d: &Dom, node: NodeId) -> bool {
    editability(d, node).is_some()
}

/// The editing host of `node`: the outermost editable ancestor (the body
/// in design mode).
pub fn editing_host(d: &Dom, node: NodeId) -> Option<NodeId> {
    editability(d, node)?;
    let doc = d.node_document(node);
    if design_mode(d, doc) {
        let root = d.document_element(doc)?;
        return d
            .children(root)
            .find(|&c| d.is_html_element(c, "body"))
            .or(Some(root));
    }
    let mut host = None;
    let mut cur = Some(node);
    while let Some(n) = cur {
        match own_state(d, n) {
            Some(EditState::False) => break,
            Some(_) => host = Some(n),
            None => {}
        }
        cur = d.parent(n);
    }
    host
}

fn is_block(d: &Dom, n: NodeId) -> bool {
    d.element(n).is_some_and(|e| {
        e.namespace == Some(rustomium_dom::Namespace::Html)
            && matches!(
                &*e.local_name,
                "address"
                    | "article"
                    | "aside"
                    | "blockquote"
                    | "body"
                    | "dd"
                    | "details"
                    | "dialog"
                    | "div"
                    | "dl"
                    | "dt"
                    | "fieldset"
                    | "figcaption"
                    | "figure"
                    | "footer"
                    | "form"
                    | "h1"
                    | "h2"
                    | "h3"
                    | "h4"
                    | "h5"
                    | "h6"
                    | "header"
                    | "hr"
                    | "html"
                    | "li"
                    | "main"
                    | "nav"
                    | "ol"
                    | "p"
                    | "pre"
                    | "section"
                    | "summary"
                    | "table"
                    | "td"
                    | "th"
                    | "tr"
                    | "ul"
            )
    })
}

/// The nearest block ancestor of `node` inside `host` (or `host`).
fn block_of(d: &Dom, node: NodeId, host: NodeId) -> NodeId {
    let mut cur = node;
    loop {
        if cur == host || (d.element(cur).is_some() && is_block(d, cur)) {
            return cur;
        }
        match d.parent(cur) {
            Some(p) => cur = p,
            None => return host,
        }
    }
}

// ------------------------------------------------------------ undo

/// One undo step: the editing host's markup and selection before an edit.
#[derive(Debug, Clone)]
struct Snapshot {
    host: NodeId,
    html: String,
    selection: Option<(Vec<u32>, u32, Vec<u32>, u32)>,
}

/// Undo / redo stacks of a runtime.
#[derive(Debug, Default)]
pub struct UndoState {
    undo: Vec<Snapshot>,
    redo: Vec<Snapshot>,
}

const UNDO_LIMIT: usize = 100;

fn path_to(d: &Dom, host: NodeId, node: NodeId) -> Option<Vec<u32>> {
    let mut path = Vec::new();
    let mut cur = node;
    while cur != host {
        let p = d.parent(cur)?;
        path.push(d.index(cur) as u32);
        cur = p;
    }
    path.reverse();
    Some(path)
}

fn node_at(d: &Dom, host: NodeId, path: &[u32]) -> Option<NodeId> {
    let mut cur = host;
    for &i in path {
        cur = d.children(cur).nth(i as usize)?;
    }
    Some(cur)
}

fn snapshot(vm: &Vm, doc: NodeId, host: NodeId) -> Snapshot {
    with_dom(vm, |d| {
        let selection = d
            .selection(doc)
            .and_then(|s| s.range.as_ref())
            .and_then(|r| {
                let b = r.get();
                Some((
                    path_to(d, host, b.start.node)?,
                    b.start.offset,
                    path_to(d, host, b.end.node)?,
                    b.end.offset,
                ))
            });
        Snapshot {
            host,
            html: rustomium_dom::serialize_children(d, host),
            selection,
        }
    })
}

fn record_undo(vm: &mut Vm, doc: NodeId, host: NodeId) {
    let s = snapshot(vm, doc, host);
    let env = env(vm);
    let mut u = env.undo.borrow_mut();
    u.undo.push(s);
    if u.undo.len() > UNDO_LIMIT {
        u.undo.remove(0);
    }
    u.redo.clear();
}

fn restore(vm: &mut Vm, doc: NodeId, s: &Snapshot) -> JsResult<()> {
    if !with_dom(vm, |d| d.contains(s.host)) {
        return Ok(());
    }
    crate::dom::element::set_inner_html(vm, s.host, &s.html)?;
    if let Some((sp, so, ep, eo)) = &s.selection {
        let b = with_dom(vm, |d| {
            let sn = node_at(d, s.host, sp)?;
            let en = node_at(d, s.host, ep)?;
            Some(RangeBounds {
                start: BoundaryPoint::new(sn, (*so).min(d.node_length(sn))),
                end: BoundaryPoint::new(en, (*eo).min(d.node_length(en))),
            })
        });
        if let Some(b) = b {
            set_selection(vm, doc, b);
        }
    }
    Ok(())
}

fn undo(vm: &mut Vm, doc: NodeId, redo: bool) -> JsResult<bool> {
    let env = env(vm);
    let step = {
        let mut u = env.undo.borrow_mut();
        if redo { u.redo.pop() } else { u.undo.pop() }
    };
    let Some(step) = step else {
        return Ok(false);
    };
    let current = snapshot(vm, doc, step.host);
    {
        let mut u = env.undo.borrow_mut();
        if redo {
            u.undo.push(current);
        } else {
            u.redo.push(current);
        }
    }
    restore(vm, doc, &step)?;
    Ok(true)
}

// ------------------------------------------------------------ selection helpers

fn current(vm: &Vm, doc: NodeId) -> Option<RangeBounds> {
    with_dom(vm, |d| {
        d.selection(doc)
            .and_then(|s| s.range.as_ref())
            .map(|r| r.get())
            .filter(|b| d.contains(b.start.node) && d.contains(b.end.node))
    })
}

fn set_selection(vm: &mut Vm, doc: NodeId, b: RangeBounds) {
    let live = with_dom_mut(vm, |d| d.create_live_range(b));
    selection::set_range(vm, doc, Some(live), SelectionDirection::Directionless);
}

fn caret(vm: &mut Vm, doc: NodeId, p: BoundaryPoint) {
    selection::collapse_at(vm, doc, p);
}

/// Deletes the selected contents (if any); returns the collapsed point.
fn delete_selection(vm: &mut Vm, b: RangeBounds) -> JsResult<BoundaryPoint> {
    if b.is_collapsed() {
        return Ok(b.start);
    }
    let live = with_dom_mut(vm, |d| d.create_live_range(b));
    ranges::delete_contents(vm, &live)?;
    let p = live.get().start;
    // Join the blocks the selection spanned.
    let host = with_dom(vm, |d| editing_host(d, p.node));
    if let Some(host) = host {
        let (sb, eb) = with_dom(vm, |d| {
            let sb = block_of(d, b.start.node, host);
            let eb = if d.contains(b.end.node) && d.is_inclusive_ancestor(host, b.end.node) {
                block_of(d, b.end.node, host)
            } else {
                sb
            };
            (sb, eb)
        });
        if sb != eb && with_dom(vm, |d| d.contains(eb) && d.parent(eb).is_some()) {
            join_blocks(vm, sb, eb)?;
        }
    }
    Ok(live.get().start)
}

/// Moves the children of `second` to the end of `first` and removes
/// `second` (a trailing placeholder `br` of `first` goes away).
fn join_blocks(vm: &mut Vm, first: NodeId, second: NodeId) -> JsResult<()> {
    let last_br = with_dom(vm, |d| {
        d.last_child(first).filter(|&c| d.is_html_element(c, "br"))
    });
    if let Some(br) = last_br {
        crate::dom::mutation::remove(vm, br);
    }
    let kids: Vec<NodeId> = with_dom(vm, |d| d.children(second).collect());
    for k in kids {
        crate::dom::mutation::append(vm, k, first)?;
    }
    crate::dom::mutation::remove(vm, second);
    Ok(())
}

fn new_text(vm: &mut Vm, of: NodeId, text: &str) -> NodeId {
    with_dom_mut(vm, |d| {
        let doc = d.node_document(of);
        d.create_text(doc, text)
    })
}

fn new_element(vm: &mut Vm, of: NodeId, name: &str) -> NodeId {
    with_dom_mut(vm, |d| {
        let doc = d.node_document(of);
        d.create_html_element(doc, name)
    })
}

/// Whether the element's only content is a placeholder `br`.
fn only_br(d: &Dom, el: NodeId) -> Option<NodeId> {
    let mut kids = d.children(el);
    let first = kids.next()?;
    (kids.next().is_none() && d.is_html_element(first, "br")).then_some(first)
}

// ------------------------------------------------------------ operations

/// Inserts `text` at the selection (replacing it). Newlines become
/// paragraphs (or `br`s in plain-text-only hosts).
fn insert_text(vm: &mut Vm, doc: NodeId, text: &str) -> JsResult<bool> {
    let Some(b) = current(vm, doc) else {
        return Ok(false);
    };
    if !with_dom(vm, |d| is_editable(d, b.start.node)) {
        return Ok(false);
    }
    let mut p = delete_selection(vm, b)?;
    let lines: Vec<&str> = text.split('\n').collect();
    for (i, line) in lines.iter().enumerate() {
        if i > 0 {
            caret(vm, doc, p);
            let plain = with_dom(vm, |d| editability(d, p.node) == Some(EditState::PlainText));
            if plain {
                insert_line_break(vm, doc)?;
            } else {
                insert_paragraph(vm, doc)?;
            }
            match current(vm, doc) {
                Some(b) => p = b.start,
                None => return Ok(true),
            }
        }
        let line = line.trim_end_matches('\r');
        if !line.is_empty() {
            p = insert_text_at(vm, p, line)?;
        }
    }
    caret(vm, doc, p);
    Ok(true)
}

/// Inserts plain `text` (no newlines) at `p`; returns the point after it.
fn insert_text_at(vm: &mut Vm, p: BoundaryPoint, text: &str) -> JsResult<BoundaryPoint> {
    // A space at an edge, or after a space, would collapse: use NBSP.
    let fix_spaces = |prev: Option<char>, at_end: bool, text: &str| -> String {
        let mut out = String::new();
        let mut prev = prev;
        let n = text.chars().count();
        for (i, c) in text.chars().enumerate() {
            let last = i + 1 == n;
            if c == ' '
                && (prev.is_none_or(|p| p == ' ' || p == '\u{a0}' || p == '\n') || (last && at_end))
            {
                out.push('\u{a0}');
                prev = Some('\u{a0}');
            } else {
                out.push(c);
                prev = Some(c);
            }
        }
        out
    };
    let is_text = with_dom(vm, |d| matches!(d.data(p.node), NodeData::Text(_)));
    if is_text {
        let (prev, at_end, prev_nbsp) = with_dom(vm, |d| {
            let s = d.character_data(p.node).unwrap_or("");
            let byte = rustomium_dom::utf16_to_byte(s, p.offset);
            let before = &s[..byte];
            let prev = before.chars().next_back();
            let before2 = before.chars().rev().nth(1);
            (
                prev,
                byte == s.len(),
                prev == Some('\u{a0}') && before2.is_some_and(|c| c != ' ' && c != '\u{a0}'),
            )
        });
        let mut offset = p.offset;
        // Typing after a lone NBSP turns it back into a space.
        if prev_nbsp && !text.starts_with(' ') {
            crate::dom::chardata::replace_data(vm, p.node, offset - 1, 1, " ")?;
        }
        let t = fix_spaces(prev, at_end, text);
        crate::dom::chardata::replace_data(vm, p.node, offset, 0, &t)?;
        offset += rustomium_dom::utf16_len(&t);
        return Ok(BoundaryPoint::new(p.node, offset));
    }
    // An element: merge with an adjacent text node, or make one.
    let (before, after, placeholder) = with_dom(vm, |d| {
        let before = p
            .offset
            .checked_sub(1)
            .and_then(|i| d.children(p.node).nth(i as usize))
            .filter(|&c| matches!(d.data(c), NodeData::Text(_)));
        let after = d
            .children(p.node)
            .nth(p.offset as usize)
            .filter(|&c| matches!(d.data(c), NodeData::Text(_)));
        (before, after, only_br(d, p.node))
    });
    if let Some(t) = before {
        let len = with_dom(vm, |d| d.node_length(t));
        return insert_text_at(vm, BoundaryPoint::new(t, len), text);
    }
    if let Some(t) = after {
        return insert_text_at(vm, BoundaryPoint::new(t, 0), text);
    }
    if let Some(br) = placeholder {
        crate::dom::mutation::remove(vm, br);
    }
    let t = fix_spaces(None, true, text);
    let node = new_text(vm, p.node, &t);
    let reference = with_dom(vm, |d| d.children(p.node).nth(p.offset as usize));
    let reference = if placeholder.is_some() {
        None
    } else {
        reference
    };
    crate::dom::mutation::pre_insert(vm, node, p.node, reference)?;
    let len = with_dom(vm, |d| d.node_length(node));
    Ok(BoundaryPoint::new(node, len))
}

/// The previous / next grapheme-ish boundary in a text node.
fn step_in_text(d: &Dom, node: NodeId, offset: u32, forward: bool, word: bool) -> u32 {
    let s = d.character_data(node).unwrap_or("");
    let byte = rustomium_dom::utf16_to_byte(s, offset);
    let is_word = |c: char| c.is_alphanumeric() || c == '_';
    let nb = if forward {
        let rest = &s[byte..];
        let mut it = rest.char_indices().peekable();
        let mut end = rest.len();
        if word {
            while let Some(&(_, c)) = it.peek() {
                if is_word(c) {
                    break;
                }
                it.next();
            }
            while let Some(&(i, c)) = it.peek() {
                if !is_word(c) {
                    end = i;
                    break;
                }
                it.next();
            }
        } else if let Some((_, c)) = it.next() {
            end = c.len_utf8();
            // Keep combining marks with their base.
            for (i, c) in rest.char_indices().skip(1) {
                if is_combining(c) {
                    end = i + c.len_utf8();
                } else {
                    break;
                }
            }
        }
        byte + end
    } else {
        let before = &s[..byte];
        let mut chars: Vec<(usize, char)> = before.char_indices().collect();
        let mut start = 0;
        if word {
            while chars.last().is_some_and(|&(_, c)| !is_word(c)) {
                chars.pop();
            }
            while let Some(&(i, c)) = chars.last() {
                if !is_word(c) {
                    start = i + c.len_utf8();
                    break;
                }
                chars.pop();
                start = i;
            }
        } else {
            while let Some((i, c)) = chars.pop() {
                start = i;
                if !is_combining(c) {
                    break;
                }
            }
        }
        start
    };
    rustomium_dom::byte_to_utf16(s, nb)
}

fn is_combining(c: char) -> bool {
    matches!(c as u32, 0x300..=0x36F | 0x1AB0..=0x1AFF | 0x20D0..=0x20FF | 0xFE20..=0xFE2F | 0xFE0F | 0x200D)
}

/// The text node / `br` adjacent to `p` inside `block` in the given
/// direction (skipping empty text).
fn adjacent_leaf(d: &Dom, p: BoundaryPoint, block: NodeId, forward: bool) -> Option<NodeId> {
    let all: Vec<NodeId> = d
        .descendants(block)
        .filter(|&n| {
            (matches!(d.data(n), NodeData::Text(t) if !t.is_empty()))
                || d.is_html_element(n, "br")
                || d.is_html_element(n, "img")
        })
        .collect();
    if forward {
        all.into_iter().find(|&n| {
            d.compare_points(BoundaryPoint::new(n, 0), p) != std::cmp::Ordering::Less
                || (n == p.node)
        })
    } else {
        all.into_iter().rev().find(|&n| {
            let end = BoundaryPoint::new(n, d.node_length(n));
            let after = match d.parent(n) {
                Some(par) => BoundaryPoint::new(par, d.index(n) as u32 + 1),
                None => end,
            };
            d.compare_points(after, p) != std::cmp::Ordering::Greater || n == p.node
        })
    }
}

/// Backspace (`forward == false`) / Delete.
fn delete(vm: &mut Vm, doc: NodeId, forward: bool, word: bool) -> JsResult<bool> {
    let Some(b) = current(vm, doc) else {
        return Ok(false);
    };
    let Some(host) = with_dom(vm, |d| editing_host(d, b.start.node)) else {
        return Ok(false);
    };
    if !b.is_collapsed() {
        let p = delete_selection(vm, b)?;
        caret(vm, doc, p);
        return Ok(true);
    }
    let p = b.start;
    // Inside a text node, not at the edge.
    let in_text = with_dom(vm, |d| {
        matches!(d.data(p.node), NodeData::Text(_))
            && if forward {
                p.offset < d.node_length(p.node)
            } else {
                p.offset > 0
            }
    });
    if in_text {
        let other = with_dom(vm, |d| step_in_text(d, p.node, p.offset, forward, word));
        let (s, e) = if forward {
            (p.offset, other)
        } else {
            (other, p.offset)
        };
        crate::dom::chardata::replace_data(vm, p.node, s, e - s, "")?;
        let now_empty = with_dom(vm, |d| d.node_length(p.node) == 0);
        let block = with_dom(vm, |d| block_of(d, p.node, host));
        if now_empty {
            // Keep an empty line visible.
            let parent = with_dom(vm, |d| d.parent(p.node));
            crate::dom::mutation::remove(vm, p.node);
            let empty = with_dom(vm, |d| d.contains(block) && !d.has_children(block));
            if empty && block != host {
                let br = new_element(vm, block, "br");
                crate::dom::mutation::append(vm, br, block)?;
                caret(vm, doc, BoundaryPoint::new(block, 0));
            } else if let Some(par) = parent {
                let at = with_dom(vm, |d| {
                    let live = d.selection(doc).and_then(|s| s.range.clone());
                    live.map(|r| r.get().start)
                        .filter(|s| d.contains(s.node))
                        .unwrap_or(BoundaryPoint::new(par, 0))
                });
                caret(vm, doc, at);
            }
        } else {
            caret(vm, doc, BoundaryPoint::new(p.node, s));
        }
        return Ok(true);
    }
    let block = with_dom(vm, |d| block_of(d, p.node, host));
    let leaf = with_dom(vm, |d| {
        adjacent_leaf(d, p, block, forward).filter(|&n| {
            // Ignore the leaf containing p at the wrong edge.
            n != p.node
                || if forward {
                    p.offset < d.node_length(n)
                } else {
                    p.offset > 0
                }
        })
    });
    match leaf {
        Some(n) if with_dom(vm, |d| matches!(d.data(n), NodeData::Text(_))) => {
            let len = with_dom(vm, |d| d.node_length(n));
            let at = if forward { 0 } else { len };
            caret(vm, doc, BoundaryPoint::new(n, at));
            delete(vm, doc, forward, word)
        }
        Some(n) => {
            // A `br` or image: remove it.
            let (par, i) = with_dom(vm, |d| (d.parent(n).unwrap_or(block), d.index(n) as u32));
            crate::dom::mutation::remove(vm, n);
            let empty = with_dom(vm, |d| !d.has_children(block));
            if empty && block != host {
                let br = new_element(vm, block, "br");
                crate::dom::mutation::append(vm, br, block)?;
                caret(vm, doc, BoundaryPoint::new(block, 0));
            } else {
                caret(vm, doc, BoundaryPoint::new(par, i));
            }
            Ok(true)
        }
        None => {
            // At the edge of the block: join with the sibling block.
            if block == host {
                return Ok(false);
            }
            let sibling = with_dom(vm, |d| {
                let mut s = if forward {
                    d.next_sibling(block)
                } else {
                    d.previous_sibling(block)
                };
                while let Some(x) = s {
                    if matches!(d.data(x), NodeData::Text(t) if t.trim().is_empty()) {
                        s = if forward {
                            d.next_sibling(x)
                        } else {
                            d.previous_sibling(x)
                        };
                    } else {
                        break;
                    }
                }
                s
            });
            let Some(sib) = sibling else {
                return Ok(false);
            };
            let (first, second) = if forward { (block, sib) } else { (sib, block) };
            if !forward && with_dom(vm, |d| !is_block(d, first) && is_editable(d, first)) {
                // Inline content before the block: unwrap the block after it.
                let parent = with_dom(vm, |d| d.parent(block));
                let Some(parent) = parent else {
                    return Ok(false);
                };
                let at = with_dom(vm, |d| match d.data(first) {
                    NodeData::Text(_) => BoundaryPoint::new(first, d.node_length(first)),
                    _ => BoundaryPoint::new(parent, d.index(first) as u32 + 1),
                });
                let kids: Vec<NodeId> = with_dom(vm, |d| {
                    let mut k: Vec<NodeId> = d.children(block).collect();
                    if k.last().is_some_and(|&l| d.is_html_element(l, "br")) {
                        k.pop();
                    }
                    k
                });
                for k in kids {
                    crate::dom::mutation::pre_insert(vm, k, parent, Some(block))?;
                }
                crate::dom::mutation::remove(vm, block);
                caret(vm, doc, at);
                return Ok(true);
            }
            if with_dom(vm, |d| d.element(first).is_none() || !is_editable(d, first)) {
                return Ok(false);
            }
            if with_dom(vm, |d| d.element(second).is_none()) {
                // Inline content after the block: pull it in.
                crate::dom::mutation::append(vm, second, first)?;
                return Ok(true);
            }
            // The join point: the end of `first`'s content.
            let join = with_dom(vm, |d| {
                let mut n = d.last_child(first);
                while let Some(x) = n {
                    if d.is_html_element(x, "br") {
                        n = d.previous_sibling(x);
                        continue;
                    }
                    break;
                }
                match n {
                    Some(x) if matches!(d.data(x), NodeData::Text(_)) => {
                        BoundaryPoint::new(x, d.node_length(x))
                    }
                    Some(x) => BoundaryPoint::new(first, d.index(x) as u32 + 1),
                    None => BoundaryPoint::new(first, 0),
                }
            });
            join_blocks(vm, first, second)?;
            caret(vm, doc, join);
            Ok(true)
        }
    }
}

/// Enter: splits the block at the caret.
fn insert_paragraph(vm: &mut Vm, doc: NodeId) -> JsResult<bool> {
    let Some(b) = current(vm, doc) else {
        return Ok(false);
    };
    let Some(host) = with_dom(vm, |d| editing_host(d, b.start.node)) else {
        return Ok(false);
    };
    if with_dom(vm, |d| editability(d, host) == Some(EditState::PlainText)) {
        return insert_line_break(vm, doc);
    }
    let p = delete_selection(vm, b)?;
    let block = with_dom(vm, |d| block_of(d, p.node, host));
    let end = with_dom(vm, |d| BoundaryPoint::new(block, d.node_length(block)));
    let live = with_dom_mut(vm, |d| d.create_live_range(RangeBounds { start: p, end }));
    let fragment = ranges::extract(vm, &live)?;
    let new_block = if block == host {
        let div = new_element(vm, host, "div");
        crate::dom::mutation::append(vm, div, host)?;
        div
    } else {
        let tag = with_dom(vm, |d| {
            let name = d
                .element(block)
                .map(|e| e.local_name.to_string())
                .unwrap_or_default();
            // Enter at the end of a heading starts a normal paragraph.
            if name.len() == 2 && name.starts_with('h') && !d.has_children(fragment) {
                "div".to_owned()
            } else {
                name
            }
        });
        let nb = if tag
            == with_dom(vm, |d| {
                d.element(block)
                    .map(|e| e.local_name.to_string())
                    .unwrap_or_default()
            }) {
            <crate::Imp as crate::generated::NodeMethods>::clone_node(vm, block, false)?
        } else {
            new_element(vm, block, &tag)
        };
        let (parent, next) = with_dom(vm, |d| (d.parent(block), d.next_sibling(block)));
        let Some(parent) = parent else {
            return Ok(false);
        };
        crate::dom::mutation::pre_insert(vm, nb, parent, next)?;
        nb
    };
    // Drop empty inline wrappers left by the split.
    crate::dom::mutation::append(vm, fragment, new_block)?;
    let text_empty = |d: &Dom, n: NodeId| {
        !d.descendants(n).any(|x| {
            matches!(d.data(x), NodeData::Text(t) if !t.is_empty())
                || d.is_html_element(x, "br")
                || d.is_html_element(x, "img")
        })
    };
    for blk in [block, new_block] {
        if with_dom(vm, |d| d.contains(blk) && text_empty(d, blk)) && blk != host {
            let kids: Vec<NodeId> = with_dom(vm, |d| d.children(blk).collect());
            for k in kids {
                crate::dom::mutation::remove(vm, k);
            }
            let br = new_element(vm, blk, "br");
            crate::dom::mutation::append(vm, br, blk)?;
        }
    }
    if block == host
        && with_dom(vm, |d| {
            text_empty(d, host) || d.first_child(host) == Some(new_block)
        })
    {
        // `<div contenteditable>|abc</div>` + Enter: an empty first line.
        let has_before = with_dom(vm, |d| d.first_child(host) != Some(new_block));
        if !has_before {
            let br = new_element(vm, host, "br");
            crate::dom::mutation::pre_insert(vm, br, host, Some(new_block))?;
        }
    }
    // Caret at the start of the new block's first leaf.
    let at = with_dom(vm, |d| {
        let mut n = new_block;
        while let Some(c) = d.first_child(n) {
            if matches!(d.data(c), NodeData::Text(_)) {
                return BoundaryPoint::new(c, 0);
            }
            if d.is_html_element(c, "br") {
                return BoundaryPoint::new(n, 0);
            }
            n = c;
        }
        BoundaryPoint::new(n, 0)
    });
    caret(vm, doc, at);
    Ok(true)
}

/// Shift+Enter: inserts a `br`.
fn insert_line_break(vm: &mut Vm, doc: NodeId) -> JsResult<bool> {
    let Some(b) = current(vm, doc) else {
        return Ok(false);
    };
    let Some(host) = with_dom(vm, |d| editing_host(d, b.start.node)) else {
        return Ok(false);
    };
    let mut p = delete_selection(vm, b)?;
    // Split a text node.
    if with_dom(vm, |d| matches!(d.data(p.node), NodeData::Text(_))) {
        let len = with_dom(vm, |d| d.node_length(p.node));
        let (parent, idx) = with_dom(vm, |d| (d.parent(p.node), d.index(p.node) as u32));
        let Some(parent) = parent else {
            return Ok(false);
        };
        if p.offset == 0 {
            p = BoundaryPoint::new(parent, idx);
        } else if p.offset >= len {
            p = BoundaryPoint::new(parent, idx + 1);
        } else {
            <crate::Imp as crate::generated::TextMethods>::split_text(vm, p.node, p.offset)?;
            p = BoundaryPoint::new(parent, idx + 1);
        }
    }
    let br = new_element(vm, host, "br");
    let reference = with_dom(vm, |d| d.children(p.node).nth(p.offset as usize));
    crate::dom::mutation::pre_insert(vm, br, p.node, reference)?;
    // A `br` ending a block needs a second one to show the new line.
    let block = with_dom(vm, |d| block_of(d, br, host));
    let last = with_dom(vm, |d| {
        let mut n = br;
        loop {
            if d.next_sibling(n).is_some() {
                return false;
            }
            match d.parent(n) {
                Some(par) if par != block => n = par,
                _ => return true,
            }
        }
    });
    if last {
        let extra = new_element(vm, host, "br");
        let next = with_dom(vm, |d| d.next_sibling(br));
        crate::dom::mutation::pre_insert(vm, extra, p.node, next)?;
    }
    let after = with_dom(vm, |d| {
        BoundaryPoint::new(d.parent(br).unwrap_or(p.node), d.index(br) as u32 + 1)
    });
    caret(vm, doc, after);
    Ok(true)
}

const STYLE_TAGS: &[(&str, &[&str])] = &[
    ("bold", &["b", "strong"]),
    ("italic", &["i", "em"]),
    ("underline", &["u"]),
    ("strikethrough", &["s", "strike", "del"]),
    ("subscript", &["sub"]),
    ("superscript", &["sup"]),
];

fn style_tags(cmd: &str) -> Option<&'static [&'static str]> {
    STYLE_TAGS.iter().find(|(c, _)| *c == cmd).map(|(_, t)| *t)
}

/// The ancestor (within the host) of `node` with one of `tags`.
fn styled_ancestor(d: &Dom, node: NodeId, tags: &[&str]) -> Option<NodeId> {
    let host = editing_host(d, node);
    let mut cur = Some(node);
    while let Some(n) = cur {
        if tags.iter().any(|t| d.is_html_element(n, t)) {
            return Some(n);
        }
        if Some(n) == host {
            return None;
        }
        cur = d.parent(n);
    }
    None
}

fn unwrap_element(vm: &mut Vm, el: NodeId) -> JsResult<()> {
    let Some(parent) = with_dom(vm, |d| d.parent(el)) else {
        return Ok(());
    };
    let kids: Vec<NodeId> = with_dom(vm, |d| d.children(el).collect());
    for k in kids {
        crate::dom::mutation::pre_insert(vm, k, parent, Some(el))?;
    }
    crate::dom::mutation::remove(vm, el);
    Ok(())
}

/// Bold / italic / underline / … toggling.
fn toggle_style(vm: &mut Vm, doc: NodeId, cmd: &str) -> JsResult<bool> {
    let Some(tags) = style_tags(cmd) else {
        return Ok(false);
    };
    let Some(b) = current(vm, doc) else {
        return Ok(false);
    };
    if with_dom(vm, |d| {
        editability(d, b.start.node) != Some(EditState::True)
    }) {
        return Ok(false);
    }
    if b.is_collapsed() {
        return Ok(true);
    }
    let applied = query_state(vm, doc, cmd);
    if applied {
        // Remove: unwrap styled elements in and around the selection.
        let targets: Vec<NodeId> = with_dom(vm, |d| {
            let mut v = Vec::new();
            for n in [b.start.node, b.end.node] {
                if let Some(a) = styled_ancestor(d, n, tags)
                    && !v.contains(&a)
                {
                    v.push(a);
                }
            }
            let root = d.root(b.start.node);
            for n in d.descendants(root) {
                if tags.iter().any(|t| d.is_html_element(n, t))
                    && ranges::contains_node(d, &b, n)
                    && !v.contains(&n)
                {
                    v.push(n);
                }
            }
            v
        });
        let live = with_dom_mut(vm, |d| d.create_live_range(b));
        for t in targets {
            unwrap_element(vm, t)?;
        }
        let nb = live.get();
        set_selection(vm, doc, nb);
        return Ok(true);
    }
    let live = with_dom_mut(vm, |d| d.create_live_range(b));
    let fragment = ranges::extract(vm, &live)?;
    let wrapper = new_element(vm, b.start.node, tags[0]);
    crate::dom::mutation::append(vm, fragment, wrapper)?;
    ranges::insert_node(vm, &live, wrapper)?;
    let len = with_dom(vm, |d| d.node_length(wrapper));
    set_selection(
        vm,
        doc,
        RangeBounds {
            start: BoundaryPoint::new(wrapper, 0),
            end: BoundaryPoint::new(wrapper, len),
        },
    );
    Ok(true)
}

fn query_state(vm: &Vm, doc: NodeId, cmd: &str) -> bool {
    let Some(tags) = style_tags(cmd) else {
        return false;
    };
    let Some(b) = current(vm, doc) else {
        return false;
    };
    with_dom(vm, |d| {
        let texts: Vec<NodeId> = if b.is_collapsed() {
            vec![b.start.node]
        } else {
            let root = d.root(b.start.node);
            let mut v: Vec<NodeId> = d
                .descendants(root)
                .filter(|&n| {
                    matches!(d.data(n), NodeData::Text(t) if !t.trim().is_empty())
                        && (ranges::contains_node(d, &b, n)
                            || n == b.start.node && b.start.offset < d.node_length(n)
                            || n == b.end.node && b.end.offset > 0)
                })
                .collect();
            if v.is_empty() {
                v.push(b.start.node);
            }
            v
        };
        texts.iter().all(|&t| styled_ancestor(d, t, tags).is_some())
    })
}

fn create_link(vm: &mut Vm, doc: NodeId, url: &str) -> JsResult<bool> {
    if url.is_empty() {
        return Ok(false);
    }
    let Some(b) = current(vm, doc) else {
        return Ok(false);
    };
    if with_dom(vm, |d| {
        editability(d, b.start.node) != Some(EditState::True)
    }) {
        return Ok(false);
    }
    let live = with_dom_mut(vm, |d| d.create_live_range(b));
    let a = new_element(vm, b.start.node, "a");
    with_dom_mut(vm, |d| d.set_attribute(a, "href", url));
    if b.is_collapsed() {
        let t = new_text(vm, a, url);
        crate::dom::mutation::append(vm, t, a)?;
    } else {
        let fragment = ranges::extract(vm, &live)?;
        crate::dom::mutation::append(vm, fragment, a)?;
    }
    ranges::insert_node(vm, &live, a)?;
    let len = with_dom(vm, |d| d.node_length(a));
    set_selection(
        vm,
        doc,
        RangeBounds {
            start: BoundaryPoint::new(a, 0),
            end: BoundaryPoint::new(a, len),
        },
    );
    Ok(true)
}

fn unlink(vm: &mut Vm, doc: NodeId) -> JsResult<bool> {
    let Some(b) = current(vm, doc) else {
        return Ok(false);
    };
    let links: Vec<NodeId> = with_dom(vm, |d| {
        let mut v = Vec::new();
        for n in [b.start.node, b.end.node] {
            if let Some(a) = styled_ancestor(d, n, &["a"])
                && !v.contains(&a)
            {
                v.push(a);
            }
        }
        v
    });
    let live = with_dom_mut(vm, |d| d.create_live_range(b));
    for a in &links {
        unwrap_element(vm, *a)?;
    }
    set_selection(vm, doc, live.get());
    Ok(!links.is_empty())
}

/// Removes scripts, styles, frames, event handler attributes and
/// `javascript:` URLs from pasted / inserted markup.
fn sanitize(vm: &mut Vm, fragment: NodeId) {
    let (remove, strip): (Vec<NodeId>, Vec<(NodeId, Vec<String>)>) = with_dom(vm, |d| {
        let mut remove = Vec::new();
        let mut strip = Vec::new();
        for n in d.descendants(fragment) {
            let Some(e) = d.element(n) else {
                if matches!(
                    d.data(n),
                    NodeData::Comment(_) | NodeData::ProcessingInstruction { .. }
                ) {
                    remove.push(n);
                }
                continue;
            };
            if matches!(
                &*e.local_name,
                "script"
                    | "style"
                    | "iframe"
                    | "frame"
                    | "frameset"
                    | "object"
                    | "embed"
                    | "link"
                    | "meta"
                    | "base"
                    | "title"
                    | "head"
                    | "template"
                    | "noscript"
                    | "form"
                    | "input"
                    | "button"
                    | "select"
                    | "textarea"
            ) {
                remove.push(n);
                continue;
            }
            let bad: Vec<String> = e
                .attributes
                .iter()
                .filter(|a| {
                    let name = a.local_name.to_ascii_lowercase();
                    name.starts_with("on")
                        || name == "style"
                        || name == "class"
                        || name == "id"
                        || name == "contenteditable"
                        || ((name == "href" || name == "src" || name == "action")
                            && a.value
                                .trim_start()
                                .to_ascii_lowercase()
                                .starts_with("javascript:"))
                })
                .map(|a| a.qualified_name())
                .collect();
            if !bad.is_empty() {
                strip.push((n, bad));
            }
        }
        (remove, strip)
    });
    with_dom_mut(vm, |d| {
        for (n, names) in strip {
            for name in names {
                d.remove_attribute(n, &name);
            }
        }
    });
    for n in remove {
        if with_dom(vm, |d| d.contains(n) && d.parent(n).is_some()) {
            crate::dom::mutation::remove(vm, n);
        }
    }
}

/// Inserts sanitized `html` at the selection.
fn insert_html(vm: &mut Vm, doc: NodeId, html: &str) -> JsResult<bool> {
    let Some(b) = current(vm, doc) else {
        return Ok(false);
    };
    match with_dom(vm, |d| editability(d, b.start.node)) {
        None => return Ok(false),
        Some(EditState::PlainText) => {
            let text = html_to_text(vm, b.start.node, html);
            return insert_text(vm, doc, &text);
        }
        Some(_) => {}
    }
    let p = delete_selection(vm, b)?;
    let ctx = with_dom(vm, |d| {
        if d.element(p.node).is_some() {
            p.node
        } else {
            d.parent_element(p.node).unwrap_or(p.node)
        }
    });
    let fragment = crate::dom::element::parse_fragment(vm, ctx, html);
    sanitize(vm, fragment);
    let last = with_dom(vm, |d| d.last_child(fragment));
    let live = with_dom_mut(vm, |d| d.create_live_range(RangeBounds::collapsed_at(p)));
    ranges::insert_node(vm, &live, fragment)?;
    let end = match last {
        Some(l) => with_dom(vm, |d| match d.parent(l) {
            Some(par) => BoundaryPoint::new(par, d.index(l) as u32 + 1),
            None => live.get().end,
        }),
        None => live.get().end,
    };
    caret(vm, doc, end);
    Ok(true)
}

fn html_to_text(vm: &mut Vm, ctx: NodeId, html: &str) -> String {
    let ctx = with_dom(vm, |d| {
        if d.element(ctx).is_some() {
            ctx
        } else {
            d.parent_element(ctx).unwrap_or(ctx)
        }
    });
    let f = crate::dom::element::parse_fragment(vm, ctx, html);
    with_dom(vm, |d| d.text_content(f).unwrap_or_default())
}

fn select_all(vm: &mut Vm, doc: NodeId) -> bool {
    let target = with_dom(vm, |d| {
        let sel = d
            .selection(doc)
            .and_then(|s| s.range.as_ref())
            .map(|r| r.get().start.node)
            .filter(|&n| d.contains(n));
        let host = sel.and_then(|n| editing_host(d, n));
        host.or_else(|| {
            let root = d.document_element(doc)?;
            d.children(root)
                .find(|&c| d.is_html_element(c, "body"))
                .or(Some(root))
        })
    });
    let Some(t) = target else {
        return false;
    };
    let len = with_dom(vm, |d| d.node_length(t));
    set_selection(
        vm,
        doc,
        RangeBounds {
            start: BoundaryPoint::new(t, 0),
            end: BoundaryPoint::new(t, len),
        },
    );
    true
}

/// Runs an editing command on `doc` (`execCommand` names, lower-cased,
/// plus `insertfrompaste`). Returns whether it did something.
pub fn exec(vm: &mut Vm, doc: NodeId, cmd: &str, value: &str) -> JsResult<bool> {
    let cmd = cmd.to_ascii_lowercase();
    match cmd.as_str() {
        "selectall" => return Ok(select_all(vm, doc)),
        "undo" => return undo(vm, doc, false),
        "redo" => return undo(vm, doc, true),
        _ => {}
    }
    let host = current(vm, doc).and_then(|b| with_dom(vm, |d| editing_host(d, b.start.node)));
    let Some(host) = host else {
        return Ok(false);
    };
    record_undo(vm, doc, host);
    let r = match cmd.as_str() {
        "inserttext" | "insertfrompaste" | "insertreplacementtext" => insert_text(vm, doc, value),
        "delete" => delete(vm, doc, false, false),
        "forwarddelete" => delete(vm, doc, true, false),
        "deletewordbackward" => delete(vm, doc, false, true),
        "deletewordforward" => delete(vm, doc, true, true),
        "insertparagraph" => insert_paragraph(vm, doc),
        "insertlinebreak" => insert_line_break(vm, doc),
        "inserthtml" | "insertfrompastehtml" => insert_html(vm, doc, value),
        "createlink" => create_link(vm, doc, value),
        "unlink" => unlink(vm, doc),
        "removeformat" => {
            let mut any = false;
            for (c, _) in STYLE_TAGS {
                if query_state(vm, doc, c) {
                    toggle_style(vm, doc, c)?;
                    any = true;
                }
            }
            Ok(any)
        }
        "deletebycut" => {
            let b = current(vm, doc);
            match b {
                Some(b) if !b.is_collapsed() => {
                    let p = delete_selection(vm, b)?;
                    caret(vm, doc, p);
                    Ok(true)
                }
                _ => Ok(false),
            }
        }
        c if style_tags(c).is_some() => toggle_style(vm, doc, c),
        _ => Ok(false),
    };
    if !matches!(r, Ok(true)) {
        // Nothing changed: drop the undo step.
        env(vm).undo.borrow_mut().undo.pop();
    }
    r
}

/// Whether `cmd` is supported by [`exec`].
pub fn supported(cmd: &str) -> bool {
    matches!(
        cmd.to_ascii_lowercase().as_str(),
        "inserttext"
            | "delete"
            | "forwarddelete"
            | "insertparagraph"
            | "insertlinebreak"
            | "inserthtml"
            | "createlink"
            | "unlink"
            | "removeformat"
            | "selectall"
            | "undo"
            | "redo"
            | "copy"
            | "cut"
            | "paste"
    ) || style_tags(&cmd.to_ascii_lowercase()).is_some()
}

// ------------------------------------------------------------ natives

fn node_arg(vm: &Vm, v: &Value) -> Option<NodeId> {
    crate::rt::wrap::node_of_value(vm, v)
}

fn string(vm: &mut Vm, v: &Value) -> JsResult<String> {
    match v {
        Value::Undefined | Value::Null => Ok(String::new()),
        v => Ok(vm.to_string(v)?.to_rust_string()),
    }
}

fn js_str(s: &str) -> Value {
    Value::String(oxide_js::vm::JsStr::from(s))
}

fn document(vm: &mut Vm) -> Option<NodeId> {
    crate::frames::current_window(vm).and_then(|w| w.document.get())
}

/// The document passed as argument `i` (scripts may call another realm's
/// `execCommand`, which runs with the caller's realm current), else the
/// current window's.
fn doc_arg(vm: &mut Vm, c: &CallCtx<'_>, i: usize) -> Option<NodeId> {
    node_arg(vm, &c.arg(i))
        .filter(|&n| with_dom(vm, |d| d.node_type(n) == rustomium_dom::NodeType::Document))
        .or_else(|| document(vm))
}

/// `N.editable(node)`: 0 not editable, 1 editable, 2 plain-text only.
fn n_editable(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let n = node_arg(vm, &c.arg(0));
    Ok(Value::Number(match n {
        Some(n) => match with_dom(vm, |d| editability(d, n)) {
            None => 0.0,
            Some(EditState::PlainText) => 2.0,
            Some(_) => 1.0,
        },
        None => 0.0,
    }))
}

/// `N.host(node)`: the editing host or null.
fn n_host(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let n = node_arg(vm, &c.arg(0));
    Ok(match n.and_then(|n| with_dom(vm, |d| editing_host(d, n))) {
        Some(h) => crate::wrap(vm, h),
        None => Value::Null,
    })
}

/// `N.designMode(doc[, on])`.
fn n_design_mode(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let Some(doc) = node_arg(vm, &c.arg(0)) else {
        return Ok(Value::Bool(false));
    };
    if c.args.len() > 1 {
        let on = c.arg(1).to_boolean();
        let changed = with_dom_mut(vm, |d| match d.document_data_mut(doc) {
            Some(data) if data.design_mode != on => {
                data.design_mode = on;
                true
            }
            _ => false,
        });
        if changed {
            with_dom_mut(vm, Dom::bump_version);
            if on {
                // Reset the selection to the start of the document.
                let body = with_dom(vm, |d| {
                    let root = d.document_element(doc)?;
                    d.children(root)
                        .find(|&c| d.is_html_element(c, "body"))
                        .or(Some(root))
                });
                if let Some(b) = body {
                    caret(vm, doc, BoundaryPoint::new(b, 0));
                }
            }
        }
    }
    Ok(Value::Bool(with_dom(vm, |d| design_mode(d, doc))))
}

/// `N.exec(command, value)`.
fn n_exec(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let cmd = string(vm, &c.arg(0))?;
    let value = string(vm, &c.arg(1))?;
    let Some(doc) = doc_arg(vm, c, 2) else {
        return Ok(Value::Bool(false));
    };
    // Guard against re-entrant execCommand from mutation listeners.
    let env = env(vm);
    if env.state.borrow().editing_depth > 4 {
        return Ok(Value::Bool(false));
    }
    env.state.borrow_mut().editing_depth += 1;
    let r = exec(vm, doc, &cmd, &value);
    env.state.borrow_mut().editing_depth -= 1;
    Ok(Value::Bool(r?))
}

/// `N.state(command)`.
fn n_state(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let cmd = string(vm, &c.arg(0))?.to_ascii_lowercase();
    let Some(doc) = document(vm) else {
        return Ok(Value::Bool(false));
    };
    Ok(Value::Bool(query_state(vm, doc, &cmd)))
}

/// `N.normalizeColor(text)`: a CSS colour as `getComputedStyle()`
/// serializes it (`rgb(r, g, b)`, or `rgba(r, g, b, a)` when not opaque),
/// or null if `text` is not a colour.
fn n_normalize_color(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let text = string(vm, &c.arg(0))?;
    Ok(
        match rustomium_canvas::color::parse_color(text.trim(), [0, 0, 0, 255]) {
            Some([r, g, b, 255]) => js_str(&format!("rgb({r}, {g}, {b})")),
            Some(col) => {
                // `rgba(r, g, b, a)` with the shortest alpha that round-trips.
                js_str(&rustomium_canvas::color::serialize_color(col))
            }
            None => Value::Null,
        },
    )
}

/// `N.editingSpec()`: the factory of the execCommand engine
/// (`editing_spec.js`, evaluated on first use, whatever the page's Content
/// Security Policy says of `eval`).
fn n_editing_spec(vm: &mut Vm, _c: &CallCtx<'_>) -> JsResult<Value> {
    vm.indirect_eval_unchecked(&EDITING_SPEC.into())
}

/// `N.undoMark()`: records an undo step (the selection's editing host
/// before an edit); returns whether there is a host.
fn n_undo_mark(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let Some(doc) = doc_arg(vm, c, 0) else {
        return Ok(Value::Bool(false));
    };
    let host = current(vm, doc).and_then(|b| with_dom(vm, |d| editing_host(d, b.start.node)));
    let Some(host) = host else {
        return Ok(Value::Bool(false));
    };
    record_undo(vm, doc, host);
    Ok(Value::Bool(true))
}

/// `N.undoEnd(done)`: drops the step recorded by `N.undoMark()` if the
/// edit did nothing (`done` false, or the host's markup is unchanged).
fn n_undo_end(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let done = c.arg(0).to_boolean();
    let env = env(vm);
    let top = env
        .undo
        .borrow()
        .undo
        .last()
        .map(|s| (s.host, s.html.clone()));
    if let Some((host, html)) = top {
        let unchanged = !done
            || with_dom(vm, |d| {
                !d.contains(host) || rustomium_dom::serialize_children(d, host) == html
            });
        if unchanged {
            env.undo.borrow_mut().undo.pop();
        }
    }
    Ok(Value::Undefined)
}

/// `N.undoState()`: `[can undo, can redo]`.
fn n_undo_state(vm: &mut Vm, _c: &CallCtx<'_>) -> JsResult<Value> {
    let env = env(vm);
    let (u, r) = {
        let st = env.undo.borrow();
        (!st.undo.is_empty(), !st.redo.is_empty())
    };
    Ok(Value::Object(
        vm.new_array(vec![Value::Bool(u), Value::Bool(r)]),
    ))
}

/// `N.supported(command)`.
fn n_supported(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let cmd = string(vm, &c.arg(0))?;
    Ok(Value::Bool(supported(&cmd)))
}

/// `N.selectionEditable()`: whether the document's selection is in
/// editable content (0/1/2 as `N.editable`).
fn n_selection_editable(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let Some(doc) = doc_arg(vm, c, 0) else {
        return Ok(Value::Number(0.0));
    };
    let n = current(vm, doc).map(|b| b.start.node);
    Ok(Value::Number(
        match n.and_then(|n| with_dom(vm, |d| editability(d, n))) {
            None => 0.0,
            Some(EditState::PlainText) => 2.0,
            Some(_) => 1.0,
        },
    ))
}

/// `N.selectionHost()`: the editing host of the selection, or null.
fn n_selection_host(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let Some(doc) = doc_arg(vm, c, 0) else {
        return Ok(Value::Null);
    };
    let h = current(vm, doc).and_then(|b| with_dom(vm, |d| editing_host(d, b.start.node)));
    Ok(match h {
        Some(h) => crate::wrap(vm, h),
        None => Value::Null,
    })
}

/// `N.selectionData()`: `[text, html]` of the selection.
fn n_selection_data(vm: &mut Vm, _c: &CallCtx<'_>) -> JsResult<Value> {
    let Some(doc) = document(vm) else {
        return Ok(Value::Null);
    };
    let Some(b) = current(vm, doc) else {
        return Ok(Value::Null);
    };
    let text = match crate::view::host_of(vm) {
        Some(h) => {
            let env = env(vm);
            let d = env.dom.borrow();
            h.selection_text(&d, doc)
                .unwrap_or_else(|| ranges::range_text(&d, &b))
        }
        None => with_dom(vm, |d| ranges::range_text(d, &b)),
    };
    let html = with_dom(vm, |d| d.serialize_range(&b));
    let t = js_str(&text);
    let h = js_str(&html);
    Ok(Value::Object(vm.new_array(vec![t, h])))
}

/// `N.targetRanges()`: the selection as an array of `StaticRange`s.
fn n_target_ranges(vm: &mut Vm, _c: &CallCtx<'_>) -> JsResult<Value> {
    let Some(doc) = document(vm) else {
        return Ok(Value::Object(vm.new_array(Vec::new())));
    };
    let v = match current(vm, doc) {
        Some(b) => vec![Value::Object(ranges::new_static_range(vm, b))],
        None => Vec::new(),
    };
    Ok(Value::Object(vm.new_array(v)))
}

/// `N.topLayer(el, op)`: op `"add"`, `"remove"`, or `"has"`.
fn n_top_layer(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let Some(el) = node_arg(vm, &c.arg(0)) else {
        return Ok(Value::Bool(false));
    };
    let op = string(vm, &c.arg(1))?;
    Ok(Value::Bool(with_dom_mut(vm, |d| match op.as_str() {
        "add" => {
            d.top_layer_add(el);
            true
        }
        "remove" => {
            d.top_layer_remove(el);
            false
        }
        _ => d.in_top_layer(el),
    })))
}

/// `N.popoverState(el[, showing])`.
fn n_popover_state(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let Some(el) = node_arg(vm, &c.arg(0)) else {
        return Ok(Value::Bool(false));
    };
    if c.args.len() > 1 {
        let on = c.arg(1).to_boolean();
        let invoker = if on { node_arg(vm, &c.arg(2)) } else { None };
        with_dom_mut(vm, |d| {
            d.set_popover_showing(el, on);
            if on {
                d.set_popover_invoker(el, invoker);
            }
        });
    }
    Ok(Value::Bool(with_dom(vm, |d| d.is_popover_showing(el))))
}

/// `N.modalState(el[, modal])`.
fn n_modal_state(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let Some(el) = node_arg(vm, &c.arg(0)) else {
        return Ok(Value::Bool(false));
    };
    if c.args.len() > 1 {
        let on = c.arg(1).to_boolean();
        with_dom_mut(vm, |d| d.set_modal(el, on));
    }
    Ok(Value::Bool(with_dom(vm, |d| d.is_modal(el))))
}

/// `N.inert(node)`.
pub(crate) fn n_inert(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let n = node_arg(vm, &c.arg(0));
    Ok(Value::Bool(
        n.is_some_and(|n| with_dom(vm, |d| d.is_inert(n))),
    ))
}

/// `N.caretAt(x, y)`: `[node, offset]` at a viewport point, or null.
fn n_caret_at(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let x = vm.to_number(&c.arg(0))?;
    let y = vm.to_number(&c.arg(1))?;
    let (Some(h), Some(doc)) = (crate::view::host_of(vm), document(vm)) else {
        return Ok(Value::Null);
    };
    let (sx, sy) = h.scroll_offset();
    let env = env(vm);
    let r = {
        let d = env.dom.borrow();
        h.caret_position(&d, doc, x + sx, y + sy)
    };
    Ok(match r {
        Some((n, o)) => {
            let w = crate::wrap(vm, n);
            Value::Object(vm.new_array(vec![w, Value::Number(f64::from(o))]))
        }
        None => Value::Null,
    })
}

/// `N.rangeRects(range)`: client rects (`[x, y, w, h]`, document
/// coordinates) of a Range or StaticRange.
fn n_range_rects(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let Some(o) = c.arg(0).as_object() else {
        return Ok(Value::Object(vm.new_array(Vec::new())));
    };
    let b = ranges::live_range(vm, o).map(|l| l.get());
    let (Some(b), Some(h), Some(doc)) = (b, crate::view::host_of(vm), document(vm)) else {
        return Ok(Value::Object(vm.new_array(Vec::new())));
    };
    let env = env(vm);
    let rects = {
        let d = env.dom.borrow();
        if d.contains(b.start.node) && d.contains(b.end.node) {
            h.range_rects(&d, doc, &b)
        } else {
            Vec::new()
        }
    };
    let mut out = Vec::new();
    for r in rects {
        let a = vec![
            Value::Number(r.x),
            Value::Number(r.y),
            Value::Number(r.width),
            Value::Number(r.height),
        ];
        out.push(Value::Object(vm.new_array(a)));
    }
    Ok(Value::Object(vm.new_array(out)))
}

/// `N.clipboardWrite(text, html)`.
fn n_clipboard_write(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let text = string(vm, &c.arg(0))?;
    let html = match c.arg(1) {
        Value::Undefined | Value::Null => None,
        v => Some(string(vm, &v)?),
    };
    Ok(Value::Bool(match crate::view::host_of(vm) {
        Some(h) => h.write_clipboard(&text, html.as_deref()),
        None => false,
    }))
}

/// What `navigator.clipboard.write()` puts on the system clipboard.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ClipboardWrite {
    /// `text/plain`.
    pub text: Option<String>,
    /// `text/html`.
    pub html: Option<String>,
    /// `image/png`, decoded and checked: (width, height, straight RGBA).
    pub image: Option<(u32, u32, Vec<u8>)>,
    /// Web custom formats: (`web <MIME type>`, bytes).
    pub custom: Vec<(String, Vec<u8>)>,
}

/// The system clipboard's contents (`navigator.clipboard.read()`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ClipboardData {
    /// `text/plain`.
    pub text: Option<String>,
    /// `text/html`, as on the clipboard (`read()` sanitizes it).
    pub html: Option<String>,
    /// `image/png`.
    pub png: Option<Vec<u8>>,
    /// Web custom formats: (`web <MIME type>`, bytes).
    pub custom: Vec<(String, Vec<u8>)>,
}

/// Largest decoded clipboard image (straight RGBA bytes).
pub const MAX_CLIPBOARD_IMAGE: usize = 48 * 1024 * 1024;

fn array_buffer_bytes(vm: &Vm, v: &Value) -> Option<Vec<u8>> {
    let Value::Object(o) = v else { return None };
    match &vm.obj_for_kind(*o).kind {
        oxide_js::vm::object::ObjectKind::ArrayBuffer(b) => {
            Some(b.bytes.get().map(<[u8]>::to_vec).unwrap_or_default())
        }
        _ => None,
    }
}

/// `N.clipboardWriteItems(text, html, png, custom)`: `navigator.clipboard
/// .write()`. `png` is an ArrayBuffer (decoded and checked here), `custom`
/// an array of `[name, ArrayBuffer]`. Returns `true`, `false` (no
/// clipboard) or `"DataError"` (the image is not a PNG).
fn n_clipboard_write_items(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let opt_string = |vm: &mut Vm, v: Value| -> JsResult<Option<String>> {
        match v {
            Value::Undefined | Value::Null => Ok(None),
            v => Ok(Some(string(vm, &v)?)),
        }
    };
    let text = opt_string(vm, c.arg(0))?;
    let html = opt_string(vm, c.arg(1))?;
    let image = match c.arg(2) {
        Value::Undefined | Value::Null => None,
        v => {
            let bytes = array_buffer_bytes(vm, &v).unwrap_or_default();
            match rustomium_canvas::decode_png(&bytes, MAX_CLIPBOARD_IMAGE) {
                Some(i) => Some(i),
                None => return Ok(js_str("DataError")),
            }
        }
    };
    let mut custom = Vec::new();
    if let Value::Object(list) = c.arg(3) {
        let lv = Value::Object(list);
        let len = vm.get(list, &PropertyKey::from_static("length"), &lv)?;
        let len = vm.to_number(&len)?;
        let len = if len.is_finite() { len as u32 } else { 0 };
        for i in 0..len {
            let pair = vm.get(list, &PropertyKey::from(i), &lv)?;
            let Value::Object(p) = pair else { continue };
            let name = vm.get(p, &PropertyKey::from(0u32), &pair)?;
            let name = string(vm, &name)?;
            let data = vm.get(p, &PropertyKey::from(1u32), &pair)?;
            custom.push((name, array_buffer_bytes(vm, &data).unwrap_or_default()));
        }
    }
    let data = ClipboardWrite {
        text,
        html,
        image,
        custom,
    };
    Ok(Value::Bool(match crate::view::host_of(vm) {
        Some(h) => h.write_clipboard_items(data),
        None => false,
    }))
}

/// `N.clipboardRead(callback)`: asks the embedder for the clipboard's
/// contents; `callback(data | null)` runs later with `data` =
/// `{ text, html, png, custom }` (`png` an ArrayBuffer, `custom` an array
/// of `[name, ArrayBuffer]`). Returns false if unsupported.
fn n_clipboard_read(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let cb = c.arg(0);
    let Some(h) = crate::view::host_of(vm) else {
        return Ok(Value::Bool(false));
    };
    let env = env(vm);
    let id = {
        let mut st = env.state.borrow_mut();
        st.next_net_id += 1;
        st.next_net_id
    };
    env.state.borrow_mut().net_callbacks.push((id, cb));
    if !h.read_clipboard(id) {
        env.state
            .borrow_mut()
            .net_callbacks
            .retain(|(i, _)| *i != id);
        return Ok(Value::Bool(false));
    }
    Ok(Value::Bool(true))
}

/// The clipboard's contents as a script object (see `N.clipboardRead`).
pub(crate) fn clipboard_data_value(vm: &mut Vm, data: &ClipboardData) -> Value {
    let o = vm.new_object();
    let ov = Value::Object(o);
    vm.root(&ov);
    let text = data.text.as_deref().map_or(Value::Null, js_str);
    let html = data.html.as_deref().map_or(Value::Null, js_str);
    // Other programs' PNGs reach the page decoded and encoded again.
    let png = data
        .png
        .as_deref()
        .and_then(|p| rustomium_canvas::decode_png(p, MAX_CLIPBOARD_IMAGE))
        .and_then(|(w, h, rgba)| rustomium_canvas::encode_png(w, h, rgba));
    let png = match png {
        Some(p) => crate::workers::clone::new_array_buffer(vm, p),
        None => Value::Null,
    };
    let mut custom = Vec::new();
    for (name, bytes) in &data.custom {
        let b = crate::workers::clone::new_array_buffer(vm, bytes.clone());
        let pair = vm.new_array(vec![js_str(name), b]);
        custom.push(Value::Object(pair));
    }
    let custom = Value::Object(vm.new_array(custom));
    let attrs = oxide_js::vm::shape::attrs::WEC;
    vm.define_value(o, PropertyKey::from_static("text"), text, attrs);
    vm.define_value(o, PropertyKey::from_static("html"), html, attrs);
    vm.define_value(o, PropertyKey::from_static("png"), png, attrs);
    vm.define_value(o, PropertyKey::from_static("custom"), custom, attrs);
    ov
}

/// `N.userActivation()`: consumes transient user activation.
fn n_user_activation(vm: &mut Vm, _c: &CallCtx<'_>) -> JsResult<Value> {
    Ok(Value::Bool(
        crate::view::host_of(vm).is_some_and(|h| h.has_user_activation()),
    ))
}

/// `N.notifySelection()`: the embedder changed the selection; queue
/// `selectionchange`.
fn n_notify_selection(vm: &mut Vm, _c: &CallCtx<'_>) -> JsResult<Value> {
    if let Some(doc) = document(vm) {
        selection::schedule_selectionchange(vm, doc);
    }
    Ok(Value::Undefined)
}

/// Delivers the clipboard's contents requested with `N.clipboardRead`
/// (`None`: denied or unavailable).
pub fn deliver_clipboard(vm: &mut Vm, id: u64, data: Option<&ClipboardData>) {
    let cb = {
        let env = env(vm);
        let mut st = env.state.borrow_mut();
        let i = st.net_callbacks.iter().position(|(i, _)| *i == id);
        i.map(|i| st.net_callbacks.remove(i).1)
    };
    let Some(cb) = cb else { return };
    let arg = match data {
        Some(d) => clipboard_data_value(vm, d),
        None => Value::Null,
    };
    if let Err(t) = vm.call(&cb, Value::Undefined, &[arg]) {
        let _ = crate::dom::events::report_exception(vm, t);
    }
}

const NATIVES: &[(&str, u32, oxide_js::vm::NativeFn)] = &[
    ("editable", 1, n_editable),
    ("host", 1, n_host),
    ("designMode", 2, n_design_mode),
    ("exec", 3, n_exec),
    ("state", 1, n_state),
    ("supported", 1, n_supported),
    ("normalizeColor", 1, n_normalize_color),
    ("editingSpec", 0, n_editing_spec),
    ("undoMark", 1, n_undo_mark),
    ("undoEnd", 1, n_undo_end),
    ("undoState", 0, n_undo_state),
    ("selectionEditable", 1, n_selection_editable),
    ("selectionHost", 1, n_selection_host),
    ("selectionData", 0, n_selection_data),
    ("targetRanges", 0, n_target_ranges),
    ("topLayer", 2, n_top_layer),
    ("popoverState", 2, n_popover_state),
    ("modalState", 2, n_modal_state),
    ("inert", 1, n_inert),
    ("caretAt", 2, n_caret_at),
    ("rangeRects", 1, n_range_rects),
    ("clipboardWrite", 2, n_clipboard_write),
    ("clipboardRead", 1, n_clipboard_read),
    ("clipboardWriteItems", 4, n_clipboard_write_items),
    ("permission", 1, crate::browser::n_permission),
    ("request", 3, crate::browser::n_request),
    ("navState", 0, crate::navigation::n_state),
    ("userActivation", 0, n_user_activation),
    ("trustedString", 3, crate::trusted_types::n_trusted_string),
    ("activations", 0, crate::browser::n_activations),
    ("notifySelection", 0, n_notify_selection),
    ("trusted", 1, crate::view::n_trusted),
    ("dispatch", 2, crate::view::n_dispatch),
    ("setHook", 2, crate::view::n_set_hook),
];

/// The editing prelude (`editing.js`).
pub(crate) const EDITING_PRELUDE: &str = include_str!("editing.js");

/// The execCommand engine (`editing_spec.js`): the Editing APIs draft's
/// reference implementation, adapted. `editing.js` evaluates it in a
/// window realm the first time a command runs there.
const EDITING_SPEC: &str = include_str!("editing_spec.js");

/// Runs the editing prelude in the current realm.
pub(crate) fn install_editing_prelude(vm: &mut Vm) {
    crate::view::run_prelude_module(vm, "rustomium:editing", EDITING_PRELUDE, NATIVES);
}
