//! Element-specific behaviour from the HTML standard that runs while
//! parsing: currently the customizable `<select>` mirroring of the selected
//! `<option>` into `<selectedcontent>`.
//!
//! <https://html.spec.whatwg.org/multipage/form-elements.html#the-selectedcontent-element>
//!
//! Option selectedness is approximated from the `selected`, `disabled` and
//! `multiple` content attributes (no dirtiness, no `size`-based display
//! rules), which is what parsing needs.

use crate::node::{Dom, Namespace, NodeId};

/// <https://html.spec.whatwg.org/multipage/form-elements.html#get-the-nearest-ancestor-select>
fn nearest_ancestor_select(dom: &Dom, element: NodeId) -> Option<NodeId> {
    let mut seen_optgroup = false;
    for ancestor in dom.ancestors(element) {
        if ["datalist", "hr", "option"]
            .iter()
            .any(|n| dom.is_html_element(ancestor, n))
        {
            return None;
        }
        if dom.is_html_element(ancestor, "optgroup") {
            if seen_optgroup {
                return None;
            }
            seen_optgroup = true;
        }
        if dom.is_html_element(ancestor, "select") {
            return Some(ancestor);
        }
    }
    None
}

/// The select's list of options, in tree order.
fn list_of_options(dom: &Dom, select: NodeId) -> Vec<NodeId> {
    dom.descendants(select)
        .skip(1)
        .filter(|&d| {
            dom.is_html_element(d, "option") && nearest_ancestor_select(dom, d) == Some(select)
        })
        .collect()
}

fn is_disabled(dom: &Dom, option: NodeId) -> bool {
    dom.has_attribute(option, "disabled")
        || dom
            .parent(option)
            .is_some_and(|p| dom.is_html_element(p, "optgroup") && dom.has_attribute(p, "disabled"))
}

/// The first option of `select` whose selectedness is true.
fn selected_option(dom: &Dom, select: NodeId) -> Option<NodeId> {
    let options = list_of_options(dom, select);
    options
        .iter()
        .rev()
        .find(|&&o| dom.has_attribute(o, "selected"))
        .or_else(|| options.iter().find(|&&o| !is_disabled(dom, o)))
        .copied()
}

/// Recalculates a selectedcontent element's disabledness; returns its
/// select if it is not disabled.
///
/// <https://html.spec.whatwg.org/multipage/form-elements.html#the-selectedcontent-element>
fn selectedcontent_select(dom: &Dom, selectedcontent: NodeId) -> Option<NodeId> {
    let mut nearest = None;
    for ancestor in dom.ancestors(selectedcontent) {
        if dom.is_html_element(ancestor, "select") {
            if nearest.is_none() {
                nearest = Some(ancestor);
                continue;
            }
            return None;
        }
        if dom.is_html_element(ancestor, "option")
            || dom.is_html_element(ancestor, "selectedcontent")
        {
            return None;
        }
    }
    nearest
}

/// Updates a select's descendant selectedcontent elements.
///
/// <https://html.spec.whatwg.org/multipage/form-elements.html#the-selectedcontent-element>
pub(crate) fn update_select_selectedcontent(dom: &mut Dom, select: NodeId) {
    if dom.has_attribute(select, "multiple") {
        return;
    }
    let targets: Vec<NodeId> = dom
        .descendants(select)
        .filter(|&d| {
            dom.is_html_element(d, "selectedcontent")
                && selectedcontent_select(dom, d) == Some(select)
        })
        .collect();
    if targets.is_empty() {
        return;
    }
    let option = selected_option(dom, select);
    for target in targets {
        match option {
            None => dom.replace_all(None, target),
            Some(option) => clone_option_into(dom, option, target),
        }
    }
}

/// Clones an option's children into a selectedcontent element.
fn clone_option_into(dom: &mut Dom, option: NodeId, selectedcontent: NodeId) {
    let document = dom.node_document(option);
    let fragment = dom.create_document_fragment(document);
    let children: Vec<NodeId> = dom.children(option).collect();
    for child in children {
        let copy = dom.clone_node(child, true);
        dom.insert(copy, fragment, None);
    }
    let removed: Vec<NodeId> = dom
        .descendants(fragment)
        .filter(|&d| {
            dom.element(d).is_some_and(|e| match e.namespace {
                Some(Namespace::Html) => {
                    matches!(
                        &*e.local_name,
                        "script" | "frame" | "iframe" | "embed" | "object"
                    )
                }
                Some(Namespace::Svg) => &*e.local_name == "script",
                _ => false,
            })
        })
        .collect();
    for r in removed {
        dom.remove(r);
    }
    dom.replace_all(Some(fragment), selectedcontent);
}

/// The option "HTML element children parsed steps".
///
/// <https://html.spec.whatwg.org/multipage/form-elements.html#the-option-element>
pub(crate) fn option_children_parsed(dom: &mut Dom, option: NodeId) {
    let Some(select) = nearest_ancestor_select(dom, option) else {
        return;
    };
    if is_selected_option(dom, select, option) {
        update_select_selectedcontent(dom, select);
    }
}

/// Whether `option` is the selected option of `select`, computed without
/// listing every option in the common cases (so parsing a long list of
/// options stays linear).
fn is_selected_option(dom: &Dom, select: NodeId, option: NodeId) -> bool {
    let is_option_of_select = |d: NodeId| {
        dom.is_html_element(d, "option") && nearest_ancestor_select(dom, d) == Some(select)
    };
    if dom.has_attribute(option, "selected") {
        // The last option with the attribute wins; options are usually
        // parsed in order, so there is typically nothing after `option`.
        return !dom
            .following_within(select, option)
            .any(|d| is_option_of_select(d) && dom.has_attribute(d, "selected"));
    }
    let first_enabled = dom
        .descendants(select)
        .skip(1)
        .find(|&d| is_option_of_select(d) && !is_disabled(dom, d));
    first_enabled == Some(option)
        && !dom
            .descendants(select)
            .skip(1)
            .any(|d| is_option_of_select(d) && dom.has_attribute(d, "selected"))
}

/// Post-insertion steps relevant to parsing: inserting a connected
/// `selectedcontent` updates its select. (Inserting an option also queues
/// an update in the spec, but while parsing every selected option is
/// finished later and updates the select then, with the same result.)
pub(crate) fn inserted(dom: &mut Dom, node: NodeId) {
    if !dom.is_html_element(node, "selectedcontent") {
        return;
    }
    if let Some(select) = selectedcontent_select(dom, node)
        && dom.is_connected(node)
    {
        update_select_selectedcontent(dom, select);
    }
}
