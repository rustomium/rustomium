//! Accessible names and descriptions: Accessible Name and Description
//! Computation 1.2 (<https://w3c.github.io/accname/>) with the HTML-AAM
//! native label sources (§4.1).

use std::collections::HashSet;

use rustomium_dom::{NodeData, NodeId};
use rustomium_forms::InputType;

use crate::protocol::AxRole;
use crate::role::{html_tag, is_svg, local_name, role_of};
use crate::{AxDisplay, Cx};

/// Longest name or description produced.
pub const MAX_NAME: usize = 8 * 1024;
/// Deepest recursion of the computation.
const MAX_DEPTH: u32 = 64;

/// Where a name came from (the description skips `title` when it was
/// already used for the name).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NameSource {
    /// No name.
    None,
    /// `aria-labelledby`.
    LabelledBy,
    /// `aria-label`.
    AriaLabel,
    /// A native source (`<label>`, `alt`, `<caption>`, `value`, ...).
    Native,
    /// The content.
    Content,
    /// `title`.
    Title,
    /// `placeholder`.
    Placeholder,
}

struct State {
    visited: HashSet<NodeId>,
    /// The node whose name is computed.
    root: NodeId,
    depth: u32,
}

#[derive(Clone, Copy)]
struct Walk {
    /// Inside an `aria-labelledby` / `aria-describedby` traversal.
    labelledby: bool,
    /// Recursion from name-from-content (or from a referenced node).
    recursion: bool,
    /// The traversal started at a hidden referenced node: hidden content
    /// counts.
    hidden_ok: bool,
}

/// Collapses runs of ASCII white space to one space and trims.
pub(crate) fn collapse(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut space = false;
    for c in s.chars() {
        if c.is_whitespace() && c != '\u{a0}' {
            space = true;
        } else {
            if space && !out.is_empty() {
                out.push(' ');
            }
            space = false;
            out.push(c);
        }
    }
    truncate(out, MAX_NAME)
}

pub(crate) fn truncate(mut s: String, max: usize) -> String {
    if s.len() > max {
        let mut end = max;
        while !s.is_char_boundary(end) {
            end -= 1;
        }
        s.truncate(end);
    }
    s
}

/// The accessible name of `node` and where it came from.
pub fn name(cx: &Cx<'_>, node: NodeId) -> (String, NameSource) {
    if cx.src.dom().element(node).is_some()
        && role_of(cx.src, node).name_prohibited()
        && !rustomium_forms::types::is_labelable(cx.src.dom(), node)
    {
        return (String::new(), NameSource::None);
    }
    let mut st = State {
        visited: HashSet::new(),
        root: node,
        depth: 0,
    };
    let mut source = NameSource::None;
    let text = alternative(
        cx,
        node,
        &mut st,
        Walk {
            labelledby: false,
            recursion: false,
            hidden_ok: false,
        },
        Some(&mut source),
    );
    let text = collapse(&text);
    if text.is_empty() {
        (text, NameSource::None)
    } else {
        (text, source)
    }
}

/// The accessible description of `node` (`name_source`: where its name
/// came from).
pub fn description(cx: &Cx<'_>, node: NodeId, name_source: NameSource) -> String {
    let dom = cx.src.dom();
    if let Some(ids) = dom.get_attribute(node, "aria-describedby") {
        let text = referenced(cx, node, ids);
        if !text.is_empty() {
            return collapse(&text);
        }
    }
    if let Some(d) = dom.get_attribute(node, "aria-description") {
        let d = collapse(d);
        if !d.is_empty() {
            return d;
        }
    }
    if name_source != NameSource::Title
        && let Some(t) = dom.get_attribute(node, "title")
    {
        return collapse(t);
    }
    String::new()
}

/// Concatenated text alternatives of the elements named by an id list
/// (`aria-labelledby`, `aria-describedby`).
fn referenced(cx: &Cx<'_>, node: NodeId, ids: &str) -> String {
    let mut st = State {
        visited: HashSet::new(),
        root: node,
        depth: 0,
    };
    let mut parts = Vec::new();
    for id in ids.split_ascii_whitespace() {
        let Some(target) = cx.element_by_id(node, id) else {
            continue;
        };
        let hidden = cx.is_hidden(target) || !cx.is_visible(target);
        let t = alternative(
            cx,
            target,
            &mut st,
            Walk {
                labelledby: true,
                recursion: true,
                hidden_ok: hidden,
            },
            None,
        );
        let t = t.trim();
        if !t.is_empty() {
            parts.push(t.to_owned());
        }
    }
    parts.join(" ")
}

fn attr<'a>(cx: &'a Cx<'_>, el: NodeId, name: &str) -> Option<&'a str> {
    cx.src.dom().get_attribute(el, name)
}

fn nonempty(s: Option<&str>) -> Option<&str> {
    s.filter(|v| !v.trim().is_empty())
}

/// The computation for one node (accname 1.2 §4.3.2, steps 2A–2I).
fn alternative(
    cx: &Cx<'_>,
    node: NodeId,
    st: &mut State,
    walk: Walk,
    mut source: Option<&mut NameSource>,
) -> String {
    let dom = cx.src.dom();
    if st.depth > MAX_DEPTH || !st.visited.insert(node) {
        return String::new();
    }
    st.depth += 1;
    let out = (|| {
        // 2G: text nodes.
        match dom.try_data(node) {
            Some(NodeData::Text(t)) => {
                if !walk.hidden_ok
                    && dom
                        .parent_element(node)
                        .is_some_and(|p| cx.is_hidden(p) || !cx.is_visible(p))
                {
                    return String::new();
                }
                return t.clone();
            }
            Some(NodeData::Element(_)) => {}
            _ => return String::new(),
        }
        let el = node;
        // 2A: hidden nodes not directly referenced.
        if !walk.hidden_ok && cx.is_hidden(el) {
            return String::new();
        }
        // `visibility: hidden` content is skipped, but its visible
        // descendants count.
        if !walk.hidden_ok && walk.recursion && !cx.is_visible(el) {
            return from_content(cx, el, st, walk);
        }
        let role = role_of(cx.src, el);
        // 2B: aria-labelledby (not while following another reference).
        if !walk.labelledby
            && let Some(ids) = nonempty(attr(cx, el, "aria-labelledby"))
        {
            let text = referenced(cx, el, ids);
            if !text.trim().is_empty() {
                set(&mut source, NameSource::LabelledBy);
                return text;
            }
        }
        // 2C: a control embedded in the label of another widget.
        if walk.recursion
            && el != st.root
            && let Some(v) = embedded_control_value(cx, el, role)
        {
            return v;
        }
        // 2D: aria-label.
        if let Some(l) = nonempty(attr(cx, el, "aria-label")) {
            set(&mut source, NameSource::AriaLabel);
            return l.to_owned();
        }
        // 2E: native label sources (presentational elements have none).
        if role != AxRole::None
            && let Some(n) = native_name(cx, el, st, walk)
        {
            set(&mut source, NameSource::Native);
            return n;
        }
        // 2F: name from content.
        if role.name_from_content() || walk.recursion || is_content_named_native(cx, el) {
            let text = from_content(cx, el, st, walk);
            if !text.trim().is_empty() {
                set(&mut source, NameSource::Content);
                return text;
            }
        }
        // 2I: tooltip, then the placeholder of text fields.
        if let Some(t) = nonempty(attr(cx, el, "title")) {
            set(&mut source, NameSource::Title);
            return t.to_owned();
        }
        if is_text_field(cx, el)
            && let Some(p) = nonempty(attr(cx, el, "placeholder"))
                .or_else(|| nonempty(attr(cx, el, "aria-placeholder")))
        {
            set(&mut source, NameSource::Placeholder);
            return p.to_owned();
        }
        String::new()
    })();
    st.depth -= 1;
    out
}

fn set(source: &mut Option<&mut NameSource>, s: NameSource) {
    if let Some(src) = source.as_deref_mut() {
        *src = s;
    }
}

fn is_text_field(cx: &Cx<'_>, el: NodeId) -> bool {
    match html_tag(cx.src, el) {
        Some("textarea") => true,
        Some("input") => matches!(
            rustomium_forms::types::input_type(cx.src.dom(), el),
            InputType::Text
                | InputType::Search
                | InputType::Tel
                | InputType::Url
                | InputType::Email
                | InputType::Password
                | InputType::Number
        ),
        _ => false,
    }
}

/// Elements named from their content by HTML-AAM even when their role
/// is not (`<label>`, `<legend>`, `<summary>`, `<caption>`, `<option>`).
fn is_content_named_native(cx: &Cx<'_>, el: NodeId) -> bool {
    matches!(
        html_tag(cx.src, el),
        Some("label" | "legend" | "summary" | "caption" | "option" | "figcaption" | "title")
    )
}

/// 2C: the value of an embedded control.
fn embedded_control_value(cx: &Cx<'_>, el: NodeId, role: AxRole) -> Option<String> {
    let dom = cx.src.dom();
    match role {
        AxRole::TextBox | AxRole::SearchBox => {
            if matches!(html_tag(cx.src, el), Some("input" | "textarea")) {
                Some(rustomium_forms::value::value(dom, el))
            } else {
                Some(collapse(&text_content(cx, el)))
            }
        }
        AxRole::Combobox | AxRole::ListBox => {
            if html_tag(cx.src, el) == Some("select") {
                let opts = rustomium_forms::value::selected_options(dom, el);
                Some(
                    opts.iter()
                        .map(|&o| rustomium_forms::value::option_label(dom, o))
                        .collect::<Vec<_>>()
                        .join(" "),
                )
            } else if html_tag(cx.src, el) == Some("input") {
                Some(rustomium_forms::value::value(dom, el))
            } else {
                // ARIA listbox/combobox: the selected options.
                let mut out = Vec::new();
                for d in dom.descendants(el) {
                    if dom.element(d).is_some()
                        && role_of(cx.src, d) == AxRole::Option
                        && dom.get_attribute(d, "aria-selected") == Some("true")
                    {
                        out.push(collapse(&text_content(cx, d)));
                    }
                }
                if out.is_empty() && role == AxRole::Combobox {
                    Some(collapse(&text_content(cx, el)))
                } else {
                    Some(out.join(" "))
                }
            }
        }
        AxRole::Slider
        | AxRole::SpinButton
        | AxRole::ScrollBar
        | AxRole::ProgressBar
        | AxRole::Meter => {
            if let Some(t) = nonempty(dom.get_attribute(el, "aria-valuetext")) {
                return Some(t.to_owned());
            }
            if let Some(n) = nonempty(dom.get_attribute(el, "aria-valuenow")) {
                return Some(n.trim().to_owned());
            }
            if html_tag(cx.src, el) == Some("input") {
                return Some(rustomium_forms::value::value(dom, el));
            }
            None
        }
        _ => None,
    }
}

fn text_content(cx: &Cx<'_>, el: NodeId) -> String {
    cx.src.dom().text_content(el).unwrap_or_default()
}

/// 2E: HTML-AAM's native label sources.
fn native_name(cx: &Cx<'_>, el: NodeId, st: &mut State, walk: Walk) -> Option<String> {
    let dom = cx.src.dom();
    if is_svg(cx.src, el) {
        // SVG `<title>` child.
        for c in dom.element_children(el) {
            if local_name(cx.src, c) == Some("title") {
                let t = collapse(&text_content(cx, c));
                if !t.is_empty() {
                    return Some(t);
                }
            }
        }
        return None;
    }
    let tag = html_tag(cx.src, el)?;
    match tag {
        "input" => {
            let ty = rustomium_forms::types::input_type(dom, el);
            match ty {
                InputType::Button | InputType::Submit | InputType::Reset => {
                    if let Some(v) = dom.get_attribute(el, "value") {
                        return Some(v.to_owned());
                    }
                    if let Some(l) = label_text(cx, el, st, walk) {
                        return Some(l);
                    }
                    match ty {
                        InputType::Submit => Some("Submit".into()),
                        InputType::Reset => Some("Reset".into()),
                        _ => None,
                    }
                }
                InputType::Image => {
                    if let Some(l) = label_text(cx, el, st, walk) {
                        return Some(l);
                    }
                    if let Some(a) = nonempty(dom.get_attribute(el, "alt")) {
                        return Some(a.to_owned());
                    }
                    if let Some(v) = nonempty(dom.get_attribute(el, "value")) {
                        return Some(v.to_owned());
                    }
                    if let Some(t) = nonempty(dom.get_attribute(el, "title")) {
                        return Some(t.to_owned());
                    }
                    Some("Submit".into())
                }
                _ => label_text(cx, el, st, walk),
            }
        }
        "button" | "select" | "textarea" | "meter" | "output" | "progress" => {
            if let Some(l) = label_text(cx, el, st, walk) {
                return Some(l);
            }
            None
        }
        "img" | "area" => {
            let alt = dom.get_attribute(el, "alt")?;
            Some(alt.to_owned()).filter(|a| !a.trim().is_empty())
        }
        "fieldset" => first_child_text(cx, el, "legend", st, walk),
        "figure" => first_child_text(cx, el, "figcaption", st, walk),
        "table" => first_child_text(cx, el, "caption", st, walk)
            .or_else(|| nonempty(dom.get_attribute(el, "summary")).map(str::to_owned)),
        "optgroup" => nonempty(dom.get_attribute(el, "label")).map(str::to_owned),
        "option" => nonempty(dom.get_attribute(el, "label")).map(str::to_owned),
        "abbr" => None,
        _ => None,
    }
}

fn first_child_text(
    cx: &Cx<'_>,
    el: NodeId,
    tag: &str,
    st: &mut State,
    walk: Walk,
) -> Option<String> {
    let dom = cx.src.dom();
    let child = dom
        .element_children(el)
        .find(|&c| html_tag(cx.src, c) == Some(tag))?;
    let t = from_content(
        cx,
        child,
        st,
        Walk {
            recursion: true,
            ..walk
        },
    );
    let t = collapse(&t);
    (!t.is_empty()).then_some(t)
}

/// The text of the `<label>` elements of a labelable element.
fn label_text(cx: &Cx<'_>, el: NodeId, st: &mut State, walk: Walk) -> Option<String> {
    let labels = cx.labels(el);
    let mut parts = Vec::new();
    for l in labels {
        let t = alternative(
            cx,
            l,
            st,
            Walk {
                labelledby: walk.labelledby,
                recursion: true,
                hidden_ok: walk.hidden_ok || cx.is_hidden(l),
            },
            None,
        );
        let t = collapse(&t);
        if !t.is_empty() {
            parts.push(t);
        }
    }
    (!parts.is_empty()).then(|| parts.join(" "))
}

/// 2F: the text alternatives of the children (flat tree), with
/// `::before`/`::after` generated content and spaces around block-level
/// and table-cell children.
fn from_content(cx: &Cx<'_>, el: NodeId, st: &mut State, walk: Walk) -> String {
    let dom = cx.src.dom();
    let mut out = String::new();
    let style = cx.src.style(el);
    if let Some(b) = style.as_ref().and_then(|s| s.before.as_deref()) {
        out.push_str(b);
    }
    let children: Vec<NodeId> = dom.flat_children(el).collect();
    for c in children {
        if dom.element(c).is_some() {
            // Shadow roots are reached through flat children already.
            let block = cx
                .src
                .style(c)
                .is_some_and(|s| s.display == AxDisplay::Block);
            let t = alternative(
                cx,
                c,
                st,
                Walk {
                    recursion: true,
                    ..walk
                },
                None,
            );
            if block {
                out.push(' ');
                out.push_str(&t);
                out.push(' ');
            } else {
                out.push_str(&t);
            }
        } else if matches!(dom.try_data(c), Some(NodeData::Text(_))) {
            out.push_str(&alternative(
                cx,
                c,
                st,
                Walk {
                    recursion: true,
                    ..walk
                },
                None,
            ));
        }
        if out.len() > MAX_NAME * 2 {
            break;
        }
    }
    if let Some(a) = style.as_ref().and_then(|s| s.after.as_deref()) {
        out.push_str(a);
    }
    out
}
