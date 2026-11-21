//! `querySelector(All)`, `matches` and `closest`, using the style engine's
//! Selectors Level 4 parser and matcher.
//!
//! `:scope` is supported by marking the scoping element with a private
//! attribute for the duration of the match.

use rustomium_dom::{DocumentMode, Dom, NodeId};
use rustomium_style::matching::MatchingContext;
use rustomium_style::selectors::{
    AttrCase, AttrNamespace, AttrOperator, AttrSelector, Component, Selector, parse_selector_str,
};

use crate::dom::node::{with_dom, with_dom_mut};
use crate::rt::{self, JsResult, ObjRef, Vm};

const SCOPE_ATTR: &str = "data-rustomium-scope\u{1}";

fn parse(vm: &mut Vm, text: &str) -> JsResult<Vec<Selector>> {
    match parse_selector_str(text) {
        Some(s) if !s.is_empty() => Ok(s),
        _ => Err(rt::dom_exception(
            vm,
            "SyntaxError",
            &format!("'{text}' is not a valid selector."),
        )),
    }
}

fn rewrite_list(list: &mut [Selector], found: &mut bool) {
    for s in list {
        rewrite(&mut s.components, found);
    }
}

fn rewrite(comps: &mut [Component], found: &mut bool) {
    for c in comps {
        match c {
            Component::Scope => {
                *found = true;
                *c = Component::Attribute(Box::new(AttrSelector {
                    name: SCOPE_ATTR.into(),
                    lower_name: SCOPE_ATTR.into(),
                    namespace: AttrNamespace::None,
                    operator: AttrOperator::Exists,
                    value: "".into(),
                    case: AttrCase::Default,
                }));
            }
            Component::Is(l) | Component::Where(l) | Component::Not(l) => rewrite_list(l, found),
            Component::Has(rel) => {
                for r in rel.iter_mut() {
                    rewrite(&mut r.selector.components, found);
                }
            }
            Component::Nth(n) => {
                if let Some(of) = &mut n.of {
                    rewrite_list(of, found);
                }
            }
            _ => {}
        }
    }
}

/// Runs `f` with the selectors matched relative to `scope`.
fn with_scope<R>(
    vm: &mut Vm,
    scope: NodeId,
    mut selectors: Vec<Selector>,
    f: impl FnOnce(&Dom, &MatchingContext<'_>, &[Selector]) -> R,
) -> R {
    let is_element = with_dom(vm, |d| d.element(scope).is_some());
    let mut found = false;
    if is_element {
        rewrite_list(&mut selectors, &mut found);
    }
    if found {
        with_dom_mut(vm, |d| {
            if let Some(e) = d.element_mut(scope) {
                e.attributes
                    .push(rustomium_dom::Attribute::new(SCOPE_ATTR, ""));
            }
        });
    }
    let focused = crate::view::focused(vm);
    let r = with_dom(vm, |d| {
        let quirks = d.document_mode(d.node_document(scope)) == DocumentMode::Quirks;
        // Form state (`:checked`, `:valid`, …) and focus (`:focus`).
        let state = crate::dom::forms::ScriptElementState { dom: d, focused };
        let cx = MatchingContext::new(d, quirks, &state);
        f(d, &cx, &selectors)
    });
    if found {
        with_dom_mut(vm, |d| {
            if let Some(e) = d.element_mut(scope) {
                e.attributes.retain(|a| &*a.local_name != SCOPE_ATTR);
            }
        });
    }
    r
}

fn matches_el(cx: &MatchingContext<'_>, sel: &[Selector], el: NodeId) -> bool {
    sel.iter()
        .any(|s| s.pseudo_element.is_none() && cx.matches(s, el))
}

/// `querySelector()`.
pub fn query_selector(vm: &mut Vm, this: NodeId, text: &str) -> JsResult<Option<NodeId>> {
    let sel = parse(vm, text)?;
    Ok(with_scope(vm, this, sel, |d, cx, sel| {
        d.descendants(this)
            .skip(1)
            .find(|&n| d.element(n).is_some() && matches_el(cx, sel, n))
    }))
}

/// `querySelectorAll()`.
pub fn query_selector_all(vm: &mut Vm, this: NodeId, text: &str) -> JsResult<ObjRef> {
    let sel = parse(vm, text)?;
    let found = with_scope(vm, this, sel, |d, cx, sel| {
        d.descendants(this)
            .skip(1)
            .filter(|&n| d.element(n).is_some() && matches_el(cx, sel, n))
            .collect::<Vec<_>>()
    });
    Ok(crate::dom::collections::new_node_list(
        vm,
        crate::dom::collections::ListKind::Static(found),
    ))
}

/// `Element.matches()`.
pub fn matches(vm: &mut Vm, this: NodeId, text: &str) -> JsResult<bool> {
    let sel = parse(vm, text)?;
    Ok(with_scope(vm, this, sel, |_, cx, sel| {
        matches_el(cx, sel, this)
    }))
}

/// `Element.closest()`.
pub fn closest(vm: &mut Vm, this: NodeId, text: &str) -> JsResult<Option<NodeId>> {
    let sel = parse(vm, text)?;
    Ok(with_scope(vm, this, sel, |d, cx, sel| {
        std::iter::once(this)
            .chain(d.ancestors(this))
            .find(|&n| d.element(n).is_some() && matches_el(cx, sel, n))
    }))
}
