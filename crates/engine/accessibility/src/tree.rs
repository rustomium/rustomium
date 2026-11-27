//! Building the exposed tree: which nodes are in it, their roles, names,
//! states, values, table positions, live regions and bounds.

use std::collections::HashMap;

use rustomium_dom::{NodeData, NodeId};
use rustomium_forms::InputType;

use crate::name::{self, NameSource, collapse, truncate};
use crate::protocol::{
    AxFlags, AxLive, AxLiveInfo, AxNode, AxNumeric, AxRect, AxRole, AxTableInfo, AxToggle,
};
use crate::role::{html_tag, role_of};
use crate::{AxFrame, AxSource, Cx};

/// Most nodes exposed per document by default.
pub const DEFAULT_MAX_NODES: usize = 100_000;
/// Longest URL exposed.
pub const MAX_URL: usize = 2048;
/// Deepest nesting of in-process frame documents walked into.
const MAX_FRAME_DEPTH: u32 = 8;

/// A live region (its root and properties).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LiveRegion {
    /// The region's root node id.
    pub root: u64,
    /// Politeness.
    pub live: AxLive,
    /// `aria-atomic`.
    pub atomic: bool,
    /// `aria-relevant` includes `additions`.
    pub additions: bool,
    /// `aria-relevant` includes `text`.
    pub text: bool,
    /// `aria-relevant` includes `removals`.
    pub removals: bool,
    /// `aria-busy`.
    pub busy: bool,
}

/// A built tree.
#[derive(Debug, Clone, Default)]
pub struct Built {
    /// The root id (the document).
    pub root: u64,
    /// Every exposed node by id.
    pub nodes: HashMap<u64, AxNode>,
    /// The focused node, if it is exposed.
    pub focus: Option<u64>,
    /// The node limit cut the tree.
    pub truncated: bool,
    /// Live regions in tree order.
    pub live_regions: Vec<LiveRegion>,
    /// The live region each node is in (innermost).
    pub region_of: HashMap<u64, u64>,
}

/// The id of a node in the tree.
pub fn node_key(n: NodeId) -> u64 {
    // Generation and index; never 0 for a live node (index 0 is the first
    // node, generation counts from 0 but `+1` keeps the key non-zero).
    n.to_bits().wrapping_add(1)
}

/// The DOM node of a tree id.
pub fn key_node(key: u64) -> NodeId {
    NodeId::from_bits(key.wrapping_sub(1))
}

/// Context-dependent role adjustments for the computed role (WPT
/// `get_computed_role`).
pub fn effective_role(_cx: &Cx<'_>, _el: NodeId, role: AxRole) -> AxRole {
    role
}

struct Item {
    node: NodeId,
    /// The exposed ancestor the node's exposed nodes attach to.
    parent: u64,
    live: Option<u64>,
    frame_depth: u32,
}

/// Builds the tree of `document` (at most `max_nodes` nodes).
pub fn build(src: &dyn AxSource, document: NodeId, max_nodes: usize) -> Built {
    let cx = Cx::new(src);
    let dom = src.dom();
    let mut out = Built {
        root: node_key(document),
        ..Built::default()
    };
    let mut root = AxNode::new(out.root, AxRole::RootWebArea);
    root.name = src
        .title(document)
        .map(|t| collapse(&t))
        .filter(|t| !t.is_empty());
    root.bounds = src.bounds(document);
    root.flags.set(AxFlags::FOCUSABLE, true);
    out.nodes.insert(out.root, root);
    let mut order: Vec<u64> = vec![out.root];
    let mut stack: Vec<Item> = Vec::new();
    if let Some(html) = dom.document_element(document) {
        stack.push(Item {
            node: html,
            parent: out.root,
            live: None,
            frame_depth: 0,
        });
    }
    let focused = src.focused();
    while let Some(item) = stack.pop() {
        if out.nodes.len() >= max_nodes {
            out.truncated = true;
            break;
        }
        let n = item.node;
        let mut parent = item.parent;
        let mut live = item.live;
        let mut descend = true;
        match dom.try_data(n) {
            Some(NodeData::Text(t)) => {
                let visible = dom.parent_element(n).is_none_or(|p| cx.is_visible(p));
                let text = collapse(t);
                if visible && !text.is_empty() {
                    let key = node_key(n);
                    let mut node = AxNode::new(key, AxRole::StaticText);
                    node.name = Some(text);
                    node.bounds = src.bounds(n);
                    if let Some(r) = live {
                        node.live = live_info(&out, r);
                        out.region_of.insert(key, r);
                    }
                    attach(&mut out, parent, key);
                    out.nodes.insert(key, node);
                    order.push(key);
                }
                continue;
            }
            Some(NodeData::Element(_)) => {}
            _ => continue,
        }
        if cx.is_hidden(n) {
            continue;
        }
        let role = role_of(src, n);
        let tag = html_tag(src, n);
        let visible = cx.is_visible(n);
        let focusable = rustomium_forms::owner::is_focusable(dom, n);
        // Live region roots.
        let region = live_region(&cx, n, role);
        let include = visible
            && match role {
                AxRole::None => false,
                AxRole::Generic | AxRole::Label | AxRole::Abbr | AxRole::Ruby => {
                    focusable || region.is_some() || is_editing_host(&cx, n)
                }
                _ => true,
            };
        if include {
            let key = node_key(n);
            let node = element_node(&cx, n, role, key, focusable);
            attach(&mut out, parent, key);
            if let Some(mut r) = region {
                r.root = key;
                out.live_regions.push(r);
                live = Some(key);
            }
            let mut node = node;
            if let Some(r) = live {
                node.live = live_info(&out, r);
                out.region_of.insert(key, r);
            }
            if focused == Some(n) {
                out.focus = Some(key);
            }
            // Frames.
            if role == AxRole::Iframe {
                descend = false;
                match src.frame(n) {
                    Some(AxFrame::Local {
                        document: doc,
                        offset,
                    }) if item.frame_depth < MAX_FRAME_DEPTH => {
                        node.child_offset = Some(offset);
                        let child_key = node_key(doc);
                        let mut child = AxNode::new(child_key, AxRole::RootWebArea);
                        child.name = src
                            .title(doc)
                            .map(|t| collapse(&t))
                            .filter(|t| !t.is_empty());
                        child.bounds = src.bounds(doc);
                        node.children.push(child_key);
                        out.nodes.insert(child_key, child);
                        order.push(child_key);
                        if let Some(html) = dom.document_element(doc) {
                            stack.push(Item {
                                node: html,
                                parent: child_key,
                                live: None,
                                frame_depth: item.frame_depth + 1,
                            });
                        }
                    }
                    Some(AxFrame::Remote { window, offset }) => {
                        node.remote_frame = Some(window);
                        node.child_offset = Some(offset);
                    }
                    _ => {}
                }
            }
            if role.children_presentational() && !matches!(tag, Some("select")) {
                descend = false;
            }
            if matches!(tag, Some("select")) && role == AxRole::Combobox {
                // The value is the selected option; the options are not
                // exposed while the pop-up is closed.
                descend = false;
            }
            if matches!(tag, Some("textarea" | "input")) {
                descend = false;
            }
            out.nodes.insert(key, node);
            order.push(key);
            parent = key;
        } else if let Some(mut r) = region {
            // An ignored live region root (a generic `div` is included,
            // so this is an invisible one): its visible descendants are
            // still in the region.
            r.root = parent;
            live = Some(parent);
            let _ = &mut r;
        }
        if descend {
            let children: Vec<NodeId> = dom.flat_children(n).collect();
            for &c in children.iter().rev() {
                stack.push(Item {
                    node: c,
                    parent,
                    live,
                    frame_depth: item.frame_depth,
                });
            }
        }
    }
    // Nodes without boxes cover their children.
    for &key in order.iter().rev() {
        let has = out.nodes.get(&key).is_some_and(|n| n.bounds.is_some());
        if has {
            continue;
        }
        let Some(node) = out.nodes.get(&key) else {
            continue;
        };
        if node.child_offset.is_some() {
            continue;
        }
        let mut b: Option<AxRect> = None;
        for c in &node.children {
            if let Some(cb) = out.nodes.get(c).and_then(|n| n.bounds) {
                b = Some(match b {
                    Some(x) => x.union(cb),
                    None => cb,
                });
            }
        }
        if let Some(node) = out.nodes.get_mut(&key) {
            node.bounds = b;
        }
    }
    tables(&cx, &mut out);
    out
}

fn attach(out: &mut Built, parent: u64, key: u64) {
    if let Some(p) = out.nodes.get_mut(&parent) {
        p.children.push(key);
    }
}

fn live_info(out: &Built, region: u64) -> Option<AxLiveInfo> {
    out.live_regions
        .iter()
        .rev()
        .find(|r| r.root == region)
        .map(|r| AxLiveInfo {
            live: r.live,
            atomic: r.atomic,
        })
}

fn is_editing_host(cx: &Cx<'_>, el: NodeId) -> bool {
    cx.src
        .dom()
        .get_attribute(el, "contenteditable")
        .is_some_and(|v| !v.eq_ignore_ascii_case("false"))
}

fn live_region(cx: &Cx<'_>, el: NodeId, role: AxRole) -> Option<LiveRegion> {
    let dom = cx.src.dom();
    let explicit = dom
        .get_attribute(el, "aria-live")
        .map(|v| v.trim().to_ascii_lowercase());
    let live = match explicit.as_deref() {
        Some("off") => return None,
        Some("assertive") => AxLive::Assertive,
        Some("polite") => AxLive::Polite,
        _ => match role {
            AxRole::Alert => AxLive::Assertive,
            AxRole::Status | AxRole::Log => AxLive::Polite,
            _ => return None,
        },
    };
    let atomic_default = matches!(role, AxRole::Alert | AxRole::Status);
    let atomic = dom
        .get_attribute(el, "aria-atomic")
        .map_or(atomic_default, |v| v.trim().eq_ignore_ascii_case("true"));
    let relevant = dom
        .get_attribute(el, "aria-relevant")
        .map(|v| v.to_ascii_lowercase())
        .unwrap_or_else(|| "additions text".to_owned());
    let all = relevant.split_ascii_whitespace().any(|t| t == "all");
    let has = |t: &str| all || relevant.split_ascii_whitespace().any(|x| x == t);
    Some(LiveRegion {
        root: 0,
        live,
        atomic,
        additions: has("additions"),
        text: has("text"),
        removals: has("removals"),
        busy: aria_true(cx, el, "aria-busy"),
    })
}

fn aria_true(cx: &Cx<'_>, el: NodeId, name: &str) -> bool {
    cx.src
        .dom()
        .get_attribute(el, name)
        .is_some_and(|v| v.trim().eq_ignore_ascii_case("true"))
}

fn toggle(cx: &Cx<'_>, el: NodeId, name: &str) -> Option<AxToggle> {
    match cx
        .src
        .dom()
        .get_attribute(el, name)?
        .trim()
        .to_ascii_lowercase()
        .as_str()
    {
        "true" => Some(AxToggle::True),
        "false" => Some(AxToggle::False),
        "mixed" => Some(AxToggle::Mixed),
        _ => None,
    }
}

fn bool_attr(cx: &Cx<'_>, el: NodeId, name: &str) -> Option<bool> {
    match cx
        .src
        .dom()
        .get_attribute(el, name)?
        .trim()
        .to_ascii_lowercase()
        .as_str()
    {
        "true" => Some(true),
        "false" => Some(false),
        _ => None,
    }
}

fn number_attr(cx: &Cx<'_>, el: NodeId, name: &str) -> Option<f64> {
    cx.src
        .dom()
        .get_attribute(el, name)
        .and_then(|v| v.trim().parse::<f64>().ok())
        .filter(|v| v.is_finite())
}

fn is_text_input(cx: &Cx<'_>, el: NodeId) -> bool {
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
                | InputType::Date
                | InputType::Month
                | InputType::Week
                | InputType::Time
                | InputType::DatetimeLocal
        ),
        _ => false,
    }
}

/// The node for an exposed element.
fn element_node(cx: &Cx<'_>, el: NodeId, role: AxRole, key: u64, focusable: bool) -> AxNode {
    let src = cx.src;
    let dom = src.dom();
    let tag = html_tag(src, el);
    let mut node = AxNode::new(key, role);
    node.tag = src.dom().element(el).map(|e| e.local_name.to_string());
    let (name, source) = if role.name_prohibited() && !rustomium_forms::types::is_labelable(dom, el)
    {
        (String::new(), NameSource::None)
    } else {
        name::name(cx, el)
    };
    if !name.is_empty() {
        node.name = Some(name);
    }
    let description = name::description(cx, el, source);
    if !description.is_empty() && Some(&description) != node.name.as_ref() {
        node.description = Some(description);
    }
    node.bounds = src.bounds(el);
    let mut f = AxFlags::default();
    f.set(AxFlags::FOCUSABLE, focusable);
    let control = rustomium_forms::types::control_kind(dom, el).is_some()
        || matches!(
            tag,
            Some("button" | "input" | "select" | "textarea" | "option" | "optgroup" | "fieldset")
        );
    let disabled = (control && rustomium_forms::owner::is_disabled(dom, el))
        || (tag == Some("option") && rustomium_forms::value::option_disabled(dom, el))
        || aria_true(cx, el, "aria-disabled");
    f.set(AxFlags::DISABLED, disabled);
    f.set(
        AxFlags::REQUIRED,
        (control && dom.has_attribute(el, "required")) || aria_true(cx, el, "aria-required"),
    );
    let readonly = (is_text_input(cx, el) && rustomium_forms::owner::is_readonly(dom, el))
        || aria_true(cx, el, "aria-readonly");
    f.set(AxFlags::READONLY, readonly);
    let user_invalid = control
        && dom.control_state(el).is_some_and(|s| s.user_interacted)
        && rustomium_forms::owner::will_validate(dom, el)
        && !rustomium_forms::validity::is_valid(dom, el);
    let aria_invalid = dom
        .get_attribute(el, "aria-invalid")
        .is_some_and(|v| !v.trim().is_empty() && !v.trim().eq_ignore_ascii_case("false"));
    f.set(AxFlags::INVALID, user_invalid || aria_invalid);
    f.set(AxFlags::BUSY, aria_true(cx, el, "aria-busy"));
    f.set(
        AxFlags::MODAL,
        aria_true(cx, el, "aria-modal") || (tag == Some("dialog") && dom.is_modal(el)),
    );
    let multiline = tag == Some("textarea") || aria_true(cx, el, "aria-multiline");
    f.set(AxFlags::MULTILINE, multiline);
    f.set(
        AxFlags::EDITABLE,
        (is_text_input(cx, el) && !readonly && !disabled) || is_editing_host(cx, el),
    );
    let haspopup = dom
        .get_attribute(el, "aria-haspopup")
        .is_some_and(|v| !v.trim().is_empty() && !v.trim().eq_ignore_ascii_case("false"))
        || role == AxRole::Combobox;
    f.set(AxFlags::HASPOPUP, haspopup);
    let password =
        tag == Some("input") && rustomium_forms::types::input_type(dom, el) == InputType::Password;
    f.set(AxFlags::PROTECTED, password);
    f.set(
        AxFlags::CURRENT,
        dom.get_attribute(el, "aria-current")
            .is_some_and(|v| !v.trim().is_empty() && !v.trim().eq_ignore_ascii_case("false")),
    );
    let clickable = matches!(
        role,
        AxRole::Link
            | AxRole::Button
            | AxRole::Checkbox
            | AxRole::Radio
            | AxRole::Switch
            | AxRole::Tab
            | AxRole::MenuItem
            | AxRole::MenuItemCheckbox
            | AxRole::MenuItemRadio
            | AxRole::Option
            | AxRole::Summary
            | AxRole::TreeItem
    ) || dom.has_attribute(el, "onclick");
    f.set(AxFlags::CLICKABLE, clickable && !disabled);
    f.set(
        AxFlags::SCROLLABLE,
        src.style(el).is_some_and(|s| s.scrollable),
    );
    let orientation = dom
        .get_attribute(el, "aria-orientation")
        .map(|v| v.trim().to_ascii_lowercase());
    let horizontal = match orientation.as_deref() {
        Some("horizontal") => true,
        Some("vertical") => false,
        _ => matches!(
            role,
            AxRole::Slider
                | AxRole::Separator
                | AxRole::ScrollBar
                | AxRole::TabList
                | AxRole::MenuBar
                | AxRole::Toolbar
        ),
    };
    f.set(AxFlags::HORIZONTAL, horizontal);
    f.set(
        AxFlags::MULTISELECTABLE,
        (tag == Some("select") && rustomium_forms::value::is_multiple(dom, el))
            || aria_true(cx, el, "aria-multiselectable"),
    );
    node.flags = f;

    // Checked / pressed / expanded / selected.
    match (tag, role) {
        (Some("input"), AxRole::Checkbox | AxRole::Switch | AxRole::Radio) => {
            node.checked = Some(
                if rustomium_forms::value::indeterminate(dom, el) && role == AxRole::Checkbox {
                    AxToggle::Mixed
                } else if rustomium_forms::value::checked(dom, el) {
                    AxToggle::True
                } else {
                    AxToggle::False
                },
            );
        }
        (
            _,
            AxRole::Checkbox
            | AxRole::Switch
            | AxRole::Radio
            | AxRole::MenuItemCheckbox
            | AxRole::MenuItemRadio,
        ) => {
            node.checked = Some(toggle(cx, el, "aria-checked").unwrap_or(AxToggle::False));
        }
        (_, AxRole::Option | AxRole::TreeItem) => {
            node.checked = toggle(cx, el, "aria-checked");
        }
        _ => {}
    }
    if role == AxRole::Button {
        node.pressed = toggle(cx, el, "aria-pressed");
    }
    node.expanded = bool_attr(cx, el, "aria-expanded");
    if tag == Some("details") {
        node.expanded = Some(dom.has_attribute(el, "open"));
    }
    if tag == Some("summary")
        && let Some(d) = dom.parent_element(el)
        && html_tag(src, d) == Some("details")
    {
        node.expanded = Some(dom.has_attribute(d, "open"));
    }
    if role == AxRole::Combobox && node.expanded.is_none() {
        node.expanded = Some(false);
    }
    node.selected = match (tag, role) {
        (Some("option"), _) => Some(rustomium_forms::value::option_selected(dom, el)),
        (
            _,
            AxRole::Tab
            | AxRole::Option
            | AxRole::GridCell
            | AxRole::Row
            | AxRole::TreeItem
            | AxRole::ColumnHeader
            | AxRole::RowHeader,
        ) => bool_attr(cx, el, "aria-selected")
            .or((role == AxRole::Tab || role == AxRole::Option).then_some(false)),
        _ => None,
    };

    // Level.
    node.level = match tag {
        Some(h @ ("h1" | "h2" | "h3" | "h4" | "h5" | "h6")) if role == AxRole::Heading => {
            number_attr(cx, el, "aria-level")
                .filter(|&l| l >= 1.0)
                .map(|l| l as u32)
                .or_else(|| h[1..].parse().ok())
        }
        _ => number_attr(cx, el, "aria-level")
            .filter(|&l| l >= 1.0)
            .map(|l| l as u32)
            .or((role == AxRole::Heading).then_some(2)),
    }
    .map(|l| l.min(1000));

    // Values.
    let valuetext = dom
        .get_attribute(el, "aria-valuetext")
        .map(collapse)
        .filter(|v| !v.is_empty());
    match tag {
        Some("input" | "textarea") if is_text_input(cx, el) => {
            let v = rustomium_forms::value::value(dom, el);
            node.value = Some(if password {
                "\u{2022}".repeat(v.chars().count())
            } else {
                truncate(v, name::MAX_NAME)
            });
            if source != NameSource::Placeholder
                && let Some(p) = dom.get_attribute(el, "placeholder").map(collapse)
                && !p.is_empty()
            {
                node.placeholder = Some(p);
            }
        }
        Some("input") if role == AxRole::Slider || role == AxRole::SpinButton => {
            let ty = rustomium_forms::types::input_type(dom, el);
            let v = rustomium_forms::value::value_as_number(dom, el);
            let min = rustomium_forms::value::typed_attribute(dom, el, "min")
                .or((ty == InputType::Range).then_some(0.0));
            let max = rustomium_forms::value::typed_attribute(dom, el, "max")
                .or((ty == InputType::Range).then_some(100.0));
            let step = rustomium_forms::value::typed_attribute(dom, el, "step")
                .filter(|s| *s > 0.0)
                .or(Some(1.0));
            node.numeric = Some(AxNumeric {
                value: v,
                min,
                max,
                step,
            });
            node.value = valuetext.clone().or_else(|| v.map(fmt_number));
        }
        Some("select") => {
            let opts = rustomium_forms::value::selected_options(dom, el);
            let text: Vec<String> = opts
                .iter()
                .map(|&o| collapse(&rustomium_forms::value::option_label(dom, o)))
                .collect();
            node.value = Some(text.join(", "));
        }
        Some("progress") => {
            let max = number_attr(cx, el, "max")
                .filter(|m| *m > 0.0)
                .unwrap_or(1.0);
            let value = number_attr(cx, el, "value").map(|v| v.clamp(0.0, max));
            node.numeric = Some(AxNumeric {
                value,
                min: Some(0.0),
                max: Some(max),
                step: None,
            });
        }
        Some("meter") => {
            let min = number_attr(cx, el, "min").unwrap_or(0.0);
            let max = number_attr(cx, el, "max").unwrap_or(1.0).max(min);
            let value = number_attr(cx, el, "value").unwrap_or(0.0).clamp(min, max);
            node.numeric = Some(AxNumeric {
                value: Some(value),
                min: Some(min),
                max: Some(max),
                step: None,
            });
        }
        _ => {
            if matches!(
                role,
                AxRole::Slider
                    | AxRole::SpinButton
                    | AxRole::ScrollBar
                    | AxRole::ProgressBar
                    | AxRole::Meter
                    | AxRole::Separator
            ) && (dom.has_attribute(el, "aria-valuenow") || valuetext.is_some())
            {
                node.numeric = Some(AxNumeric {
                    value: number_attr(cx, el, "aria-valuenow"),
                    min: number_attr(cx, el, "aria-valuemin"),
                    max: number_attr(cx, el, "aria-valuemax"),
                    step: None,
                });
                node.value = valuetext.clone();
            }
            if matches!(role, AxRole::TextBox | AxRole::SearchBox | AxRole::Combobox)
                && is_editing_host(cx, el)
            {
                node.value = Some(truncate(
                    collapse(&cx.src.dom().text_content(el).unwrap_or_default()),
                    name::MAX_NAME,
                ));
            }
        }
    }
    if role == AxRole::Link
        && let Some(url) = src.link_url(el)
        && !url
            .trim_start()
            .to_ascii_lowercase()
            .starts_with("javascript:")
    {
        node.url = Some(truncate(url, MAX_URL));
    }
    node
}

fn fmt_number(v: f64) -> String {
    if v.fract() == 0.0 && v.abs() < 1e15 {
        format!("{}", v as i64)
    } else {
        format!("{v}")
    }
}

fn is_table(role: Option<AxRole>) -> bool {
    matches!(role, Some(AxRole::Table | AxRole::Grid | AxRole::TreeGrid))
}

fn is_cell(role: Option<AxRole>) -> bool {
    matches!(
        role,
        Some(AxRole::Cell | AxRole::GridCell | AxRole::ColumnHeader | AxRole::RowHeader)
    )
}

/// Row and column indices, spans and counts of tables and grids.
fn tables(cx: &Cx<'_>, out: &mut Built) {
    let tables: Vec<u64> = out
        .nodes
        .values()
        .filter(|n| is_table(n.role))
        .map(|n| n.id)
        .collect();
    for t in tables {
        // Rows of this table (not of nested tables), in order.
        let mut rows = Vec::new();
        let mut stack: Vec<u64> = out.nodes[&t].children.iter().rev().copied().collect();
        while let Some(id) = stack.pop() {
            let Some(n) = out.nodes.get(&id) else {
                continue;
            };
            if is_table(n.role) {
                continue;
            }
            if n.role == Some(AxRole::Row) {
                rows.push(id);
                continue;
            }
            stack.extend(n.children.iter().rev().copied());
        }
        let dom = cx.src.dom();
        let mut cols = 0u32;
        // Columns still covered by row spans from rows above.
        let mut covered: Vec<u32> = Vec::new();
        for (r, &row) in rows.iter().enumerate() {
            let r = r as u32;
            let cells: Vec<u64> = out.nodes[&row]
                .children
                .iter()
                .copied()
                .filter(|c| out.nodes.get(c).is_some_and(|n| is_cell(n.role)))
                .collect();
            let row_index = number_attr(cx, key_node(row), "aria-rowindex")
                .filter(|v| *v >= 1.0)
                .map(|v| v as u32 - 1)
                .unwrap_or(r);
            if let Some(n) = out.nodes.get_mut(&row) {
                n.table = Some(AxTableInfo {
                    row_index: Some(row_index),
                    ..AxTableInfo::default()
                });
            }
            let mut col = 0u32;
            for c in cells {
                while covered.get(col as usize).is_some_and(|&left| left > 0) {
                    col += 1;
                }
                let el = key_node(c);
                let span = |name: &str| {
                    dom.get_attribute(el, name)
                        .and_then(|v| v.trim().parse::<u32>().ok())
                        .filter(|&v| v >= 1)
                        .map(|v| v.min(1000))
                };
                let col_span = span("colspan")
                    .or_else(|| span("aria-colspan"))
                    .unwrap_or(1);
                let row_span = span("rowspan")
                    .or_else(|| span("aria-rowspan"))
                    .unwrap_or(1);
                let col_index = number_attr(cx, el, "aria-colindex")
                    .filter(|v| *v >= 1.0)
                    .map(|v| v as u32 - 1)
                    .unwrap_or(col);
                if let Some(n) = out.nodes.get_mut(&c) {
                    n.table = Some(AxTableInfo {
                        row_index: Some(row_index),
                        col_index: Some(col_index),
                        row_span: Some(row_span),
                        col_span: Some(col_span),
                        ..AxTableInfo::default()
                    });
                }
                for k in col..col + col_span {
                    let k = k as usize;
                    if covered.len() <= k {
                        covered.resize(k + 1, 0);
                    }
                    covered[k] = covered[k].max(row_span);
                }
                col += col_span;
            }
            cols = cols.max(col).max(covered.len() as u32);
            for left in &mut covered {
                *left = left.saturating_sub(1);
            }
        }
        let row_count = number_attr(cx, key_node(t), "aria-rowcount")
            .filter(|v| *v >= 0.0)
            .map(|v| v as u32)
            .unwrap_or(rows.len() as u32);
        let col_count = number_attr(cx, key_node(t), "aria-colcount")
            .filter(|v| *v >= 0.0)
            .map(|v| v as u32)
            .unwrap_or(cols);
        if let Some(n) = out.nodes.get_mut(&t) {
            n.table = Some(AxTableInfo {
                row_count: Some(row_count),
                col_count: Some(col_count),
                ..AxTableInfo::default()
            });
        }
    }
}
