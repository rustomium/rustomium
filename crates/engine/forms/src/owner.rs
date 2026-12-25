//! Form owners, listed elements, labels and disabledness (HTML §4.10.17,
//! §4.10.4, §4.10.18.2).

use rustomium_dom::{Dom, NodeId};

use crate::types::{
    ControlKind, InputType, control_kind, html_name, is_html, is_labelable, is_listed,
    is_submit_button,
};

/// The form owner of a listed element: the form named by its `form`
/// attribute (if it has one), else its nearest `form` ancestor.
///
/// <https://html.spec.whatwg.org/multipage/form-control-infrastructure.html#reset-the-form-owner>
pub fn form_owner(dom: &Dom, el: NodeId) -> Option<NodeId> {
    if !dom.contains(el) || !is_listed(dom, el) {
        return None;
    }
    if let Some(id) = dom.get_attribute(el, "form") {
        if id.is_empty() {
            return None;
        }
        let root = dom.root(el);
        return dom
            .descendants(root)
            .find(|&n| dom.element(n).is_some() && dom.get_attribute(n, "id") == Some(id))
            .filter(|&n| is_html(dom, n, "form"));
    }
    dom.ancestors(el).find(|&n| is_html(dom, n, "form"))
}

/// The listed elements whose form owner is `form`, in tree order
/// (`form.elements`).
pub fn listed_elements(dom: &Dom, form: NodeId) -> Vec<NodeId> {
    if !dom.contains(form) {
        return Vec::new();
    }
    let root = dom.root(form);
    dom.descendants(root)
        .filter(|&n| is_listed(dom, n) && form_owner(dom, n) == Some(form))
        .collect()
}

/// `form.elements` minus `object` and image buttons (HTML: the
/// `HTMLFormControlsCollection` excludes image buttons).
pub fn form_elements(dom: &Dom, form: NodeId) -> Vec<NodeId> {
    listed_elements(dom, form)
        .into_iter()
        .filter(|&n| {
            !matches!(
                control_kind(dom, n),
                Some(ControlKind::Input(InputType::Image))
            )
        })
        .collect()
}

/// Whether an element is actually disabled.
///
/// <https://html.spec.whatwg.org/multipage/semantics-other.html#concept-element-disabled>
pub fn is_disabled(dom: &Dom, el: NodeId) -> bool {
    let Some(name) = html_name(dom, el) else {
        return false;
    };
    let custom = dom.form_associated(el).is_some();
    match name {
        "option" => crate::value::option_disabled(dom, el),
        "optgroup" => dom.has_attribute(el, "disabled"),
        _ if custom
            || matches!(
                name,
                "button" | "input" | "select" | "textarea" | "fieldset"
            ) =>
        {
            if dom.has_attribute(el, "disabled") {
                return true;
            }
            let mut child = el;
            for anc in dom.ancestors(el) {
                if is_html(dom, anc, "fieldset") && dom.has_attribute(anc, "disabled") {
                    let first_legend = dom
                        .element_children(anc)
                        .find(|&c| is_html(dom, c, "legend"));
                    if first_legend != Some(child) {
                        return true;
                    }
                }
                child = anc;
            }
            false
        }
        _ => false,
    }
}

/// Whether the `readonly` attribute applies and is set.
pub fn is_readonly(dom: &Dom, el: NodeId) -> bool {
    match control_kind(dom, el) {
        Some(ControlKind::Input(t)) => t.readonly_applies() && dom.has_attribute(el, "readonly"),
        Some(ControlKind::TextArea) => dom.has_attribute(el, "readonly"),
        _ => false,
    }
}

/// Whether the user may change the control's value.
pub fn is_mutable(dom: &Dom, el: NodeId) -> bool {
    !is_disabled(dom, el) && !is_readonly(dom, el)
}

/// The labeled control of a `label`: the element named by `for` (if
/// labelable), else the first labelable descendant.
pub fn labeled_control(dom: &Dom, label: NodeId) -> Option<NodeId> {
    if !dom.contains(label) {
        return None;
    }
    if let Some(id) = dom.get_attribute(label, "for") {
        let root = dom.root(label);
        return dom
            .descendants(root)
            .find(|&n| dom.element(n).is_some() && dom.get_attribute(n, "id") == Some(id))
            .filter(|&n| is_labelable(dom, n));
    }
    dom.descendants(label)
        .skip(1)
        .find(|&n| is_labelable(dom, n))
}

/// The `label` elements labeling `el`, in tree order.
pub fn labels(dom: &Dom, el: NodeId) -> Vec<NodeId> {
    if !is_labelable(dom, el) {
        return Vec::new();
    }
    let root = dom.root(el);
    dom.descendants(root)
        .filter(|&n| is_html(dom, n, "label") && labeled_control(dom, n) == Some(el))
        .collect()
}

/// The default button of a form: its first submit button in tree order.
pub fn default_button(dom: &Dom, form: NodeId) -> Option<NodeId> {
    listed_elements(dom, form)
        .into_iter()
        .find(|&n| is_submit_button(dom, n))
}

/// Whether an element has a `datalist` ancestor.
fn in_datalist(dom: &Dom, el: NodeId) -> bool {
    dom.ancestors(el).any(|a| is_html(dom, a, "datalist"))
}

/// Whether `el` is a candidate for constraint validation (`willValidate`).
pub fn will_validate(dom: &Dom, el: NodeId) -> bool {
    let ok = match control_kind(dom, el) {
        Some(ControlKind::Input(t)) => {
            !matches!(t, InputType::Hidden | InputType::Reset | InputType::Button)
                && !(t.readonly_applies() && dom.has_attribute(el, "readonly"))
        }
        Some(ControlKind::TextArea | ControlKind::Custom) => !dom.has_attribute(el, "readonly"),
        Some(ControlKind::Select) => true,
        Some(ControlKind::Button(b)) => b == crate::types::ButtonType::Submit,
        _ => false,
    };
    ok && !is_disabled(dom, el) && !in_datalist(dom, el)
}

/// Whether `el` is focusable by the user (click / sequential navigation):
/// enabled form controls, links with `href`, elements with `tabindex`,
/// editing hosts.
pub fn is_focusable(dom: &Dom, el: NodeId) -> bool {
    if !dom.contains(el) || dom.element(el).is_none() {
        return false;
    }
    let tabindex = tab_index(dom, el).is_some();
    match html_name(dom, el) {
        Some("input") => {
            crate::types::input_type(dom, el) != InputType::Hidden && !is_disabled(dom, el)
        }
        Some("button" | "select" | "textarea") => !is_disabled(dom, el),
        Some(_) if dom.form_associated(el).is_some() && is_disabled(dom, el) => false,
        Some("a" | "area") => dom.has_attribute(el, "href") || tabindex,
        Some("iframe" | "summary") => true,
        // Media elements with the UA's controls (`<audio controls>`).
        Some("audio" | "video") => dom.has_attribute(el, "controls") || tabindex,
        _ => {
            tabindex
                || dom
                    .get_attribute(el, "contenteditable")
                    .is_some_and(|v| !v.eq_ignore_ascii_case("false"))
        }
    }
}

/// The `tabindex` value used for sequential navigation (`None`: not in
/// the sequential order; `Some(0)`: document order).
pub fn tab_order(dom: &Dom, el: NodeId) -> Option<i32> {
    if !is_focusable(dom, el) {
        return None;
    }
    match tab_index(dom, el) {
        Some(n) if n < 0 => None,
        Some(n) => Some(n),
        None => Some(0),
    }
}

/// The value of the `tabindex` attribute, by the rules for parsing integers
/// (`None`: absent or not an integer, which counts as absent).
fn tab_index(dom: &Dom, el: NodeId) -> Option<i32> {
    let v = dom.get_attribute(el, "tabindex")?;
    let v = v.trim_start_matches([' ', '\t', '\n', '\r', '\x0c']);
    let digits = v.strip_prefix(['-', '+']).unwrap_or(v);
    let end = digits.find(|c: char| !c.is_ascii_digit());
    let end = v.len() - digits.len() + end.unwrap_or(digits.len());
    v[..end].parse().ok()
}

/// The sequential focus navigation order of a document: elements with a
/// positive `tabindex` first (ascending, then tree order), then the rest in
/// tree order.
pub fn sequential_order(
    dom: &Dom,
    document: NodeId,
    rendered: impl Fn(NodeId) -> bool,
) -> Vec<NodeId> {
    let mut positive: Vec<(i32, usize, NodeId)> = Vec::new();
    let mut zero = Vec::new();
    for (i, n) in dom.descendants(document).enumerate() {
        match tab_order(dom, n) {
            Some(t) if rendered(n) => {
                if t > 0 {
                    positive.push((t, i, n));
                } else {
                    zero.push(n);
                }
            }
            _ => {}
        }
    }
    positive.sort_by_key(|&(t, i, _)| (t, i));
    positive
        .into_iter()
        .map(|(_, _, n)| n)
        .chain(zero)
        .collect()
}
