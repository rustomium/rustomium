//! `HTMLElement.innerText` / `outerText`: the HTML "rendered text collection
//! steps" over the computed styles.
//!
//! <https://html.spec.whatwg.org/multipage/dom.html#the-innertext-idl-attribute>
//!
//! Only computed values are needed (soft wraps are ignored by the spec), so
//! a query restyles at most and never lays out. White space is processed as
//! CSS Text does within each inline formatting context: collapsible spaces
//! collapse across element boundaries and are removed at the starts and
//! ends of lines (next to block boundaries, forced breaks and preserved
//! newlines), but not next to atomic inlines (replaced elements,
//! `inline-block`s), whose contents are lines of their own.

use rustomium_dom::{Dom, Namespace, NodeData, NodeId};
use rustomium_style::ComputedStyles;
use rustomium_style::computed::{
    ComputedValues, Display, DisplayInside, DisplayInternal, DisplayOutside, StyleLookup,
    TextTransform, Visibility, WhiteSpaceCollapse,
};

/// Elements nested deeper than this below the queried one are skipped
/// (the recursion stays well within the stack).
const MAX_DEPTH: usize = 512;

/// The rendered text of `node` (`innerText`), or `None` if `node` is not
/// being rendered (the caller then returns its text content).
pub(crate) fn inner_text(dom: &Dom, styles: &ComputedStyles, node: NodeId) -> Option<String> {
    if !is_rendered(dom, styles, node) {
        return None;
    }
    // The text before an inline element counts for `capitalize`.
    let capitalize = styles
        .element_styles(node)
        .is_some_and(|s| s.primary.text_transform == TextTransform::Capitalize);
    let mut c = Collector {
        dom,
        styles,
        toks: Vec::new(),
        last_char: None,
        first_prev: if capitalize {
            char_before(dom, styles, node)
        } else {
            None
        },
    };
    c.element(node, Mode::Normal, Follow::default(), 0, true);
    Some(finish(&c.toks))
}

/// One piece of the collected text.
#[derive(Debug, PartialEq)]
enum Tok {
    /// Text that is not collapsible white space.
    Text(String),
    /// A collapsible space (a run of collapsible white space).
    Space,
    /// A line edge: collapsible spaces next to it are removed.
    Boundary,
    /// An atomic inline's edge: content for white space processing.
    Atomic,
    /// A required line break count.
    Req(u8),
}

/// Which children of an element generate boxes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Mode {
    /// All of them.
    Normal,
    /// None (replaced elements and form controls).
    Nothing,
    /// `<select>` (and `<optgroup>` in it): only `<option>`s and
    /// `<optgroup>`s, no text.
    Select,
    /// An SVG container: SVG elements only.
    SvgContainer,
    /// An SVG text content element: SVG elements and text.
    SvgText,
}

/// Whether table cells / rows follow an element among its siblings (for
/// the tabs and newlines between them).
#[derive(Debug, Clone, Copy, Default)]
struct Follow {
    cell: bool,
    row: bool,
    /// Rows follow the element's parent (a row group) in the table: rows
    /// among its children are never the last.
    rows_after_parent: bool,
}

/// How an element's box takes part in the text.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    /// No box of its own (`display: contents`, wrappers in a `<select>`).
    Contents,
    /// An inline box: transparent.
    Inline,
    /// An atomic inline (`inline-block`, inline replaced elements).
    Atomic,
    /// Block-level (one required line break around it).
    Block,
    /// A table cell (a tab after it unless it is the last of its row).
    Cell,
    /// A table row (a newline after it unless it is the last of its table).
    Row,
    /// Another internal table box (row groups, columns).
    TableInternal,
}

fn html_local<'a>(dom: &'a Dom, node: NodeId) -> Option<&'a str> {
    let e = dom.element(node)?;
    (e.namespace == Some(Namespace::Html)).then_some(&*e.local_name)
}

fn svg_local<'a>(dom: &'a Dom, node: NodeId) -> Option<&'a str> {
    let e = dom.element(node)?;
    (e.namespace == Some(Namespace::Svg)).then_some(&*e.local_name)
}

/// HTML elements whose children are never rendered.
fn is_opaque_html(local: &str) -> bool {
    matches!(
        local,
        "img"
            | "canvas"
            | "video"
            | "audio"
            | "iframe"
            | "embed"
            | "object"
            | "input"
            | "textarea"
            | "meter"
            | "progress"
            | "frame"
            | "frameset"
            | "br"
            | "wbr"
            | "area"
            | "applet"
            | "image"
    )
}

/// HTML elements laid out as replaced boxes (atomic when inline-level).
fn is_replaced_html(local: &str) -> bool {
    matches!(
        local,
        "img"
            | "canvas"
            | "video"
            | "audio"
            | "iframe"
            | "embed"
            | "object"
            | "input"
            | "textarea"
            | "meter"
            | "progress"
    )
}

/// SVG elements whose contents are never rendered directly.
fn is_unrendered_svg(local: &str) -> bool {
    matches!(
        local,
        "defs"
            | "symbol"
            | "clipPath"
            | "mask"
            | "pattern"
            | "marker"
            | "linearGradient"
            | "radialGradient"
            | "stop"
            | "filter"
            | "style"
            | "script"
            | "title"
            | "desc"
            | "metadata"
    )
}

/// How the children of `el` are rendered, `el` being in a parent whose
/// children are rendered as `parent`.
fn children_mode(dom: &Dom, el: NodeId, parent: Mode) -> Mode {
    if let Some(local) = html_local(dom, el) {
        return match local {
            "select" => Mode::Select,
            "optgroup" if parent == Mode::Select => Mode::Select,
            l if is_opaque_html(l) => Mode::Nothing,
            _ => Mode::Normal,
        };
    }
    if let Some(local) = svg_local(dom, el) {
        return match local {
            "foreignObject" => Mode::Normal,
            "text" | "tspan" | "textPath" => Mode::SvgText,
            "a" if parent == Mode::SvgText => Mode::SvgText,
            l if is_unrendered_svg(l) => Mode::Nothing,
            _ => Mode::SvgContainer,
        };
    }
    Mode::Normal
}

/// Whether `child` of `parent` (whose children are rendered as `mode`)
/// can generate boxes, as far as the element types (not the styles) go.
fn child_allowed(dom: &Dom, parent: NodeId, mode: Mode, child: NodeId) -> bool {
    let is_text = matches!(dom.data(child), NodeData::Text(_));
    let is_element = dom.element(child).is_some();
    if !is_text && !is_element {
        return false;
    }
    let ok = match mode {
        Mode::Nothing => false,
        Mode::Normal => true,
        Mode::Select => is_element,
        Mode::SvgContainer => svg_local(dom, child).is_some(),
        Mode::SvgText => is_text || svg_local(dom, child).is_some(),
    };
    if !ok {
        return false;
    }
    // A shadow host renders its shadow tree; light children only through
    // slots.
    if dom.shadow_root(parent).is_some() {
        return dom.find_slot(child, false).is_some();
    }
    // A closed `<details>` renders only its summary.
    if html_local(dom, parent) == Some("details") && dom.get_attribute(parent, "open").is_none() {
        let summary = dom
            .children(parent)
            .find(|&c| html_local(dom, c) == Some("summary"));
        return summary == Some(child);
    }
    true
}

/// "Being rendered": `node` has computed styles that generate boxes (or
/// `display: contents`) and every ancestor renders the child on the path.
fn is_rendered(dom: &Dom, styles: &ComputedStyles, node: NodeId) -> bool {
    let Some(s) = styles.element_styles(node) else {
        return false;
    };
    if s.primary.display == Display::None {
        return false;
    }
    let mut child = node;
    let mut depth = 0;
    while let Some(parent) = dom.parent(child) {
        if dom.element(parent).is_none() {
            break;
        }
        depth += 1;
        if depth > 4096 {
            break;
        }
        // The mode of `parent`'s children, without the `<select>` context
        // (any element in a select is accepted here).
        let mode = match children_mode(dom, parent, Mode::Normal) {
            Mode::Select => Mode::Normal,
            m => m,
        };
        if !child_allowed(dom, parent, mode, child) {
            return false;
        }
        child = parent;
    }
    true
}

fn kind_of(dom: &Dom, el: NodeId, cv: &ComputedValues, mode: Mode) -> Kind {
    if let Some(local) = html_local(dom, el) {
        // `<option>` and `<optgroup>` are block-level; other elements in a
        // `<select>` only wrap them.
        if matches!(local, "option" | "optgroup") {
            return Kind::Block;
        }
        if mode == Mode::Select {
            return Kind::Contents;
        }
    }
    let replaced = html_local(dom, el).is_some_and(is_replaced_html)
        || (svg_local(dom, el) == Some("svg")
            && dom.parent(el).is_none_or(|p| svg_local(dom, p).is_none()));
    match cv.display {
        Display::None | Display::Contents => Kind::Contents,
        Display::Normal {
            outside: DisplayOutside::Block,
            ..
        } => Kind::Block,
        Display::Normal {
            outside: DisplayOutside::Inline,
            inside: DisplayInside::Flow | DisplayInside::Ruby,
            ..
        } if !replaced => Kind::Inline,
        Display::Normal { .. } => Kind::Atomic,
        Display::Internal(DisplayInternal::TableCell) => Kind::Cell,
        Display::Internal(DisplayInternal::TableRow) => Kind::Row,
        Display::Internal(DisplayInternal::TableCaption) => Kind::Block,
        Display::Internal(_) => Kind::TableInternal,
    }
}

/// Whether white-space-only text children of a box with this display are
/// dropped (table internals, flex and grid containers).
fn drops_white_space_text(d: Display) -> bool {
    match d {
        Display::Normal { inside, .. } => {
            matches!(
                inside,
                DisplayInside::Table | DisplayInside::Flex | DisplayInside::Grid
            )
        }
        Display::Internal(i) => !matches!(
            i,
            DisplayInternal::TableCell | DisplayInternal::TableCaption
        ),
        _ => false,
    }
}

fn is_white_space(c: char) -> bool {
    matches!(c, ' ' | '\t' | '\n' | '\r' | '\u{c}')
}

struct Collector<'a> {
    dom: &'a Dom,
    styles: &'a ComputedStyles,
    toks: Vec<Tok>,
    /// The last char of the collected text (`text-transform: capitalize`).
    last_char: Option<char>,
    /// The char before the queried element on its line.
    first_prev: Option<char>,
}

impl Collector<'_> {
    fn style(&self, el: NodeId) -> Option<&ComputedValues> {
        self.styles.element_styles(el).map(|s| &*s.primary)
    }

    fn text(&mut self, s: String) {
        if let Some(c) = s.chars().next_back() {
            self.last_char = Some(c);
            self.toks.push(Tok::Text(s));
        }
    }

    /// The rendered text collection steps for element `el` (rendered as
    /// a child of a parent rendering its children as `mode`).
    fn element(&mut self, el: NodeId, mode: Mode, follow: Follow, depth: usize, root: bool) {
        let dom = self.dom;
        let styles = self.styles;
        let Some(cv) = styles.element_styles(el).map(|s| &*s.primary) else {
            return;
        };
        if cv.display == Display::None {
            return;
        }
        let visible = cv.visibility == Visibility::Visible;
        let local = html_local(dom, el);
        if local == Some("br") {
            if !root {
                self.toks.push(Tok::Boundary);
                if visible {
                    self.text("\n".to_owned());
                }
                self.toks.push(Tok::Boundary);
            }
            return;
        }
        let kind = kind_of(dom, el, cv, mode);
        let req = if local == Some("p") && kind != Kind::Contents {
            2
        } else if kind == Kind::Block {
            1
        } else {
            0
        };
        if visible && req > 0 {
            self.toks.push(Tok::Req(req));
        }
        match kind {
            Kind::Block | Kind::Cell | Kind::Row | Kind::TableInternal => {
                self.toks.push(Tok::Boundary)
            }
            Kind::Atomic => {
                self.toks.push(Tok::Atomic);
                self.toks.push(Tok::Boundary);
            }
            Kind::Inline | Kind::Contents => {}
        }
        if depth < MAX_DEPTH {
            let child_mode = children_mode(dom, el, mode);
            self.children(el, cv, child_mode, follow, kind, depth + 1);
        }
        match kind {
            Kind::Block | Kind::Cell | Kind::Row | Kind::TableInternal => {
                self.toks.push(Tok::Boundary)
            }
            Kind::Atomic => {
                self.toks.push(Tok::Boundary);
                self.toks.push(Tok::Atomic);
            }
            Kind::Inline | Kind::Contents => {}
        }
        if visible && !root {
            if kind == Kind::Cell && follow.cell {
                self.text("\t".to_owned());
            }
            if kind == Kind::Row && (follow.row || follow.rows_after_parent) {
                self.text("\n".to_owned());
            }
        }
        if visible && req > 0 {
            self.toks.push(Tok::Req(req));
        }
    }

    fn children(
        &mut self,
        el: NodeId,
        cv: &ComputedValues,
        mode: Mode,
        follow: Follow,
        kind: Kind,
        depth: usize,
    ) {
        let dom = self.dom;
        if mode == Mode::Nothing || dom.first_child(el).is_none() {
            return;
        }
        let kids: Vec<NodeId> = dom
            .children(el)
            .filter(|&c| child_allowed(dom, el, mode, c))
            .collect();
        // Whether a cell / a row follows each child (one pass from the end).
        let table_part = matches!(cv.display, Display::Internal(_))
            || matches!(
                cv.display,
                Display::Normal {
                    inside: DisplayInside::Table,
                    ..
                }
            );
        // Rows of a row group are followed by the rows after the group.
        let rows_after_parent = kind == Kind::TableInternal && follow.row;
        let mut follows = vec![Follow::default(); if table_part { kids.len() } else { 0 }];
        if table_part {
            let mut cell = false;
            let mut row = false;
            for (i, &c) in kids.iter().enumerate().rev() {
                follows[i] = Follow {
                    cell,
                    row,
                    rows_after_parent,
                };
                let Some(d) = self.style(c).map(|s| s.display) else {
                    continue;
                };
                match d {
                    Display::Internal(DisplayInternal::TableCell) => cell = true,
                    Display::Internal(DisplayInternal::TableRow) => row = true,
                    Display::Internal(
                        DisplayInternal::TableRowGroup
                        | DisplayInternal::TableHeaderGroup
                        | DisplayInternal::TableFooterGroup,
                    ) => {
                        if dom.children(c).any(|r| {
                            self.style(r).is_some_and(|s| {
                                s.display == Display::Internal(DisplayInternal::TableRow)
                            })
                        }) {
                            row = true;
                        }
                    }
                    _ => {}
                }
            }
        }
        let drop_ws = drops_white_space_text(cv.display);
        for (i, c) in kids.into_iter().enumerate() {
            match dom.data(c) {
                NodeData::Text(t) => {
                    let data = t.as_str();
                    if drop_ws && data.chars().all(is_white_space) {
                        continue;
                    }
                    if cv.visibility == Visibility::Visible {
                        self.text_node(el, cv, data);
                    }
                }
                NodeData::Element(_) => self.element(
                    c,
                    mode,
                    follows.get(i).copied().unwrap_or_default(),
                    depth,
                    false,
                ),
                _ => {}
            }
        }
    }

    /// A text node's boxes after white space processing and
    /// `text-transform` (`parent` is its parent element, `cv` its style).
    fn text_node(&mut self, parent: NodeId, cv: &ComputedValues, data: &str) {
        let mode = cv.white_space_collapse;
        let transform = cv.text_transform;
        let mut run = String::new();
        let flush = |c: &mut Collector<'_>, run: &mut String| {
            if !run.is_empty() {
                let s = std::mem::take(run);
                let s = if transform == TextTransform::None {
                    s
                } else {
                    // The char before, on the same line.
                    let prev = match c.toks.last() {
                        Some(Tok::Text(_) | Tok::Space) => c.last_char,
                        None => c.first_prev,
                        _ => None,
                    };
                    apply_transform(c.dom, parent, &s, transform, prev)
                };
                c.text(s);
            }
        };
        let mut chars = data.chars().peekable();
        while let Some(ch) = chars.next() {
            match mode {
                WhiteSpaceCollapse::Collapse | WhiteSpaceCollapse::PreserveBreaks => {
                    if ch == '\n' && mode == WhiteSpaceCollapse::PreserveBreaks {
                        flush(self, &mut run);
                        self.forced_newline();
                    } else if is_white_space(ch) {
                        flush(self, &mut run);
                        // One collapsible space per run (a preserved newline
                        // in the run ends it).
                        while chars.peek().is_some_and(|&n| {
                            is_white_space(n)
                                && !(n == '\n' && mode == WhiteSpaceCollapse::PreserveBreaks)
                        }) {
                            chars.next();
                        }
                        if self.toks.last() != Some(&Tok::Space) {
                            self.toks.push(Tok::Space);
                            self.last_char = Some(' ');
                        }
                    } else {
                        run.push(ch);
                    }
                }
                WhiteSpaceCollapse::Preserve | WhiteSpaceCollapse::BreakSpaces => {
                    if ch == '\n' {
                        flush(self, &mut run);
                        self.forced_newline();
                    } else {
                        run.push(ch);
                    }
                }
                WhiteSpaceCollapse::PreserveSpaces => {
                    run.push(if ch == '\n' { ' ' } else { ch });
                }
            }
        }
        flush(self, &mut run);
    }

    fn forced_newline(&mut self) {
        self.toks.push(Tok::Boundary);
        self.text("\n".to_owned());
        self.toks.push(Tok::Boundary);
    }
}

/// The content language of `node` (its nearest `lang` attribute).
fn language(dom: &Dom, node: NodeId) -> Option<String> {
    let mut cur = Some(node);
    while let Some(n) = cur {
        if let Some(e) = dom.element(n)
            && let Some(l) = e
                .attribute_ns(Some(&Namespace::Xml), "lang")
                .or_else(|| e.attribute("lang"))
        {
            return Some(l.to_ascii_lowercase());
        }
        cur = dom.parent(n);
    }
    None
}

/// `text-transform` of `s` (in element `el`), `prev` being the char
/// before it (for `capitalize`).
fn apply_transform(
    dom: &Dom,
    el: NodeId,
    s: &str,
    transform: TextTransform,
    prev: Option<char>,
) -> String {
    let turkic = || {
        language(dom, el)
            .is_some_and(|l| l == "tr" || l == "az" || l.starts_with("tr-") || l.starts_with("az-"))
    };
    match transform {
        TextTransform::None => s.to_owned(),
        TextTransform::Uppercase => {
            if s.contains('i') && turkic() {
                s.replace('i', "\u{130}").to_uppercase()
            } else {
                s.to_uppercase()
            }
        }
        TextTransform::Lowercase => {
            if (s.contains('I') || s.contains('\u{130}')) && turkic() {
                s.replace('I', "\u{131}")
                    .replace('\u{130}', "i")
                    .to_lowercase()
            } else {
                s.to_lowercase()
            }
        }
        TextTransform::Capitalize => {
            let word_char = |c: char| c.is_alphanumeric() || c == '\'' || c == '\u{2019}';
            let mut out = String::with_capacity(s.len());
            let mut in_word = prev.is_some_and(word_char);
            for c in s.chars() {
                if c.is_alphabetic() && !in_word {
                    push_titlecase(&mut out, c);
                } else {
                    out.push(c);
                }
                in_word = word_char(c);
            }
            out
        }
    }
}

/// The titlecase mapping of `c` (`capitalize`): the uppercase one except
/// for the letters whose titlecase form differs (Georgian Mkhedruli has
/// none, the Latin digraphs have their own).
fn push_titlecase(out: &mut String, c: char) {
    match c as u32 {
        0x10D0..=0x10FA | 0x10FD..=0x10FF => out.push(c),
        0x01C4..=0x01C6 => out.push('\u{1C5}'),
        0x01C7..=0x01C9 => out.push('\u{1C8}'),
        0x01CA..=0x01CC => out.push('\u{1CB}'),
        0x01F1..=0x01F3 => out.push('\u{1F2}'),
        _ => out.extend(c.to_uppercase()),
    }
}

/// The last char of the text before element `node` in its line, if `node`
/// is inline (for `text-transform: capitalize` of an inline element's
/// own text): the nearest preceding text, up through inline ancestors.
fn char_before(dom: &Dom, styles: &ComputedStyles, node: NodeId) -> Option<char> {
    let inline = |n: NodeId| {
        styles.element_styles(n).is_some_and(|s| {
            matches!(
                s.primary.display,
                Display::Contents
                    | Display::Normal {
                        outside: DisplayOutside::Inline,
                        inside: DisplayInside::Flow,
                        ..
                    }
            )
        })
    };
    let mut cur = node;
    for _ in 0..64 {
        if !inline(cur) {
            return None;
        }
        let mut sib = dom.previous_sibling(cur);
        while let Some(s) = sib {
            match dom.data(s) {
                NodeData::Text(t) => {
                    if let Some(c) = t.as_str().chars().next_back() {
                        return Some(c);
                    }
                }
                NodeData::Element(_) => {
                    if !inline(s) {
                        return None;
                    }
                    if let Some(c) = dom.text_content(s).and_then(|t| t.chars().next_back()) {
                        return Some(c);
                    }
                }
                _ => {}
            }
            sib = dom.previous_sibling(s);
        }
        cur = dom.parent(cur)?;
        dom.element(cur)?;
    }
    None
}

/// White space removal at line edges, then the required line breaks (the
/// last steps of the `innerText` getter).
fn finish(toks: &[Tok]) -> String {
    let mut keep = vec![true; toks.len()];
    // Collapsible spaces at the start of a line or after a collapsible
    // space are removed.
    let mut line_start = true;
    for (i, t) in toks.iter().enumerate() {
        match t {
            Tok::Boundary => line_start = true,
            Tok::Text(_) | Tok::Atomic => line_start = false,
            Tok::Space => {
                if line_start {
                    keep[i] = false;
                } else {
                    line_start = true;
                }
            }
            Tok::Req(_) => {}
        }
    }
    // Collapsible spaces at the end of a line are removed.
    let mut line_end = true;
    for (i, t) in toks.iter().enumerate().rev() {
        match t {
            Tok::Boundary => line_end = true,
            Tok::Text(_) | Tok::Atomic => line_end = false,
            Tok::Space if line_end => keep[i] = false,
            Tok::Space | Tok::Req(_) => {}
        }
    }
    let mut out = String::new();
    let mut started = false;
    let mut pending: u8 = 0;
    for (i, t) in toks.iter().enumerate() {
        let s = match t {
            Tok::Text(s) => s.as_str(),
            Tok::Space if keep[i] => " ",
            Tok::Req(n) => {
                if started {
                    pending = pending.max(*n);
                }
                continue;
            }
            _ => continue,
        };
        if s.is_empty() {
            continue;
        }
        for _ in 0..pending {
            out.push('\n');
        }
        pending = 0;
        out.push_str(s);
        started = true;
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::Engine;
    use crate::protocol::Viewport;
    use rustomium_text::FontContext;
    use std::cell::RefCell;
    use std::rc::Rc;

    /// `innerText` of the element with id `t` (else the first element in
    /// `<body>`) in a document of `body`.
    fn text_of(body: &str) -> Option<String> {
        let mut dom = Dom::new();
        let html = format!(
            "<!doctype html><style>.table{{display:table}} .itable{{display:inline-table}} .row{{display:table-row}} .cell{{display:table-cell}}</style><body>{body}"
        );
        let document =
            rustomium_dom::parse_document(&mut dom, &html, rustomium_dom::ParseOptions::default());
        let fonts = Rc::new(RefCell::new(FontContext::bundled_only()));
        let mut engine = Engine::new(
            fonts,
            Viewport {
                width: 800.0,
                height: 600.0,
                scale: 1.0,
                dark: false,
            },
        );
        let target = dom
            .descendants(document)
            .find(|&n| {
                dom.element(n)
                    .is_some_and(|e| e.attribute("id") == Some("t"))
            })
            .or_else(|| {
                let body = dom
                    .descendants(document)
                    .find(|&n| html_local(&dom, n) == Some("body"))?;
                dom.children(body).find(|&c| dom.element(c).is_some())
            })
            .expect("target");
        engine.inner_text(&dom, document, target)
    }

    fn check(body: &str, expected: &str) {
        assert_eq!(text_of(body).as_deref(), Some(expected), "{body}");
    }

    #[test]
    fn white_space_collapses_and_is_removed_at_line_edges() {
        check("<div> abc", "abc");
        check("<div>abc  def ", "abc def");
        check("<div>abc\ndef", "abc def");
        check("<div>abc <br> def", "abc\ndef");
        check("<div><span>abc </span> def", "abc def");
        check("<div><span>abc </span><span></span> def", "abc def");
        check("<div>abc <b><i></i></b> def", "abc def");
        check("<div>abc <input> def", "abc  def");
        check("<div><img> abc", " abc");
        check("<div>abc <img>", "abc ");
        check(
            "<div>abc <span style='display:inline-block'> def </span> ghi",
            "abc def ghi",
        );
        check(
            "<div>abc <span style='display:inline-block'></span> def",
            "abc  def",
        );
        check("<div><input> <div>abc</div>", "abc");
        check("<div>&nbsp;", "\u{a0}");
        check("<div>abc&shy;def", "abc\u{ad}def");
    }

    #[test]
    fn preserved_white_space() {
        check("<pre> abc\tdef  ", " abc\tdef  ");
        check("<div><pre>abc</pre><pre>def</pre>", "abc\ndef");
        check(
            "<div style='white-space:pre-line'> abc  \n  def ",
            "abc\ndef",
        );
        check("<span style='white-space:pre'>abc\ndef", "abc\ndef");
        check("<div><pre>abc\n\n</pre><p>def", "abc\n\n\n\ndef");
    }

    #[test]
    fn blocks_and_paragraphs() {
        check("<div>123<div>abc</div>def", "123\nabc\ndef");
        check("<div>abc<div></div><div></div>def", "abc\ndef");
        check("<div><p>abc", "abc");
        check("<div><p>abc</p> <p>def", "abc\n\ndef");
        check("<div><p>abc</p><div>123</div><p>def", "abc\n\n123\n\ndef");
        check("<div>123<p style='display:inline-block'>abc", "123\n\nabc");
        check(
            "<div>abc<span>123<div>456</div>789</span>def",
            "abc123\n456\n789def",
        );
        check(
            "<div>abc<span style='float:left'>123</span>def",
            "abc\n123\ndef",
        );
        check("<div>abc<hr><hr>def", "abc\ndef");
        check("<div>abc<br>", "abc\n");
        check(
            "<div style='display:flex'><span>1</span><span>2</span></div>",
            "1\n2",
        );
        check(
            "<div>123<span style='display:inline-block'>abc</span>def",
            "123abcdef",
        );
    }

    #[test]
    fn hidden_and_unrendered_content() {
        check("<div>123<span style='display:none'>abc", "123");
        check(
            "<div style='visibility:hidden'>123<span style='visibility:visible'>abc",
            "abc",
        );
        check(
            "<div style='visibility:hidden'><p><span style='visibility:visible'>abc</span></p>\n<div style='visibility:visible'>def</div>",
            "abc\ndef",
        );
        check("<div style='opacity:0'> abc  def ", "abc def");
        check(
            "<div><textarea>abc</textarea><canvas>x</canvas><iframe>y</iframe>",
            "",
        );
        check("<div><script style='display:block'>abc", "abc");
        check("<div><details><summary>abc</summary>123", "abc");
        check("<div><details open><summary>abc</summary>123", "abc\n123");
        check(
            "<div><svg><text>abc</text><defs><text>x</text></defs></svg></div>",
            "abc",
        );
        check("<div>123<span style='display:contents'>abc", "123abc");
        check("<div style='display:contents'>   ", "");
        // Not being rendered: the text content.
        assert_eq!(text_of("<div style='display:none'> abc  def "), None);
        assert_eq!(text_of("<canvas><div id=t>abc"), None);
    }

    #[test]
    fn tables() {
        check("<div><table><tr><td>abc<td>def</table>", "abc\tdef");
        check("<div><table><tr><td>abc<td><td></table>", "abc\t\t");
        check("<div><table><tr><td>abc<tr><td>def</table>", "abc\ndef");
        check(
            "<div><table><thead><tr><td>a</thead><tbody><tr><td>b</tbody></table>",
            "a\nb",
        );
        check("<div>abc<table><td>def</table>ghi", "abc\ndef\nghi");
        check(
            "<div><table style='white-space:pre'>  <td>abc</td>  </table>",
            "abc",
        );
        check(
            "<div><table><tr><td>abc<caption>def</caption></table>",
            "abc\ndef",
        );
        check(
            "<div><div class='table'><span class='cell'>abc</span>\n<span class='cell'>def</span></div>",
            "abc\tdef",
        );
        check(
            "<div>abc<div class='itable'><span class='row'><span class='cell'>def</span></span>\n<span class='row'><span class='cell'>123</span></span></div>ghi",
            "abcdef\n123ghi",
        );
        check("<table><tr><td id=t>abc</td><td>def</td>", "abc");
    }

    #[test]
    fn select_and_options() {
        check("<select><option>abc</option><option>def", "abc\ndef");
        check("<div>a<select></select>bc", "abc");
        check("<div>a<select><option></select>bc", "a\nbc");
        check("<div>a<option>123</option>bc", "a\n123\nbc");
        check(
            "<select><option>one</option><div><optgroup label=x><div><option><span>two",
            "one\ntwo",
        );
    }

    #[test]
    fn text_transform() {
        check(
            "<div><div style='text-transform:uppercase'>Ma\u{df}",
            "MASS",
        );
        check(
            "<div><div lang='tr' style='text-transform:uppercase'>i \u{131}",
            "\u{130} I",
        );
        check(
            "<div style='text-transform:capitalize'>abc <b>def</b>ghi",
            "Abc Defghi",
        );
        check(
            "<div style='text-transform:capitalize'>abc<div>def</div>",
            "Abc\nDef",
        );
        check(
            "a<span id=t style='text-transform:capitalize'>b</span>c",
            "b",
        );
        check(
            "<div style='text-transform:capitalize'>\u{10d0}\u{10d1} \u{1c6}x",
            "\u{10d0}\u{10d1} \u{1c5}x",
        );
    }
}
