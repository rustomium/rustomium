//! `querySelector(All)`, `matches` and `closest`, using the style engine's
//! Selectors Level 4 parser and matcher.
//!
//! `:scope` is supported by marking the scoping element with a private
//! attribute for the duration of the match.

use std::rc::Rc;

use rustomium_dom::{DocumentMode, Dom, ElementData, NodeId};
use rustomium_style::matching::MatchingContext;
use rustomium_style::selectors::{
    AttrCase, AttrNamespace, AttrOperator, AttrSelector, Component, Selector, parse_selector_str,
};

use crate::dom::node::{with_dom, with_dom_mut};
use crate::rt::{self, JsResult, ObjRef, Vm};

const SCOPE_ATTR: &str = "data-rustomium-scope\u{1}";

/// Most selector texts [`parse`] remembers.
const MAX_CACHED_SELECTORS: usize = 512;

thread_local! {
    /// Parsed selector lists by text: pages call `matches()` and
    /// `querySelectorAll()` with the same few selectors over and over (a
    /// deep query walks every element with `matches()`).
    static PARSED: std::cell::RefCell<std::collections::HashMap<String, Option<Rc<[Selector]>>>> =
        std::cell::RefCell::default();
}

fn parse_cached(text: &str) -> Option<Rc<[Selector]>> {
    if let Some(hit) = PARSED.with(|c| c.borrow().get(text).cloned()) {
        return hit;
    }
    let parsed: Option<Rc<[Selector]>> = parse_selector_str(text)
        .filter(|s| !s.is_empty())
        .map(Rc::from);
    PARSED.with(|c| {
        let mut c = c.borrow_mut();
        if c.len() >= MAX_CACHED_SELECTORS {
            c.clear();
        }
        c.insert(text.to_owned(), parsed.clone());
    });
    parsed
}

fn parse(vm: &mut Vm, text: &str) -> JsResult<Rc<[Selector]>> {
    match parse_cached(text) {
        Some(s) if !s.is_empty() => Ok(s),
        _ => Err(rt::dom_exception(
            vm,
            "SyntaxError",
            &format!("'{text}' is not a valid selector."),
        )),
    }
}

/// Whether `list` contains `:scope` (see [`rewrite`]).
fn uses_scope(list: &[Selector]) -> bool {
    fn comps(c: &[Component]) -> bool {
        c.iter().any(|c| match c {
            Component::Scope => true,
            Component::Is(l) | Component::Where(l) | Component::Not(l) => uses_scope(l),
            Component::Has(rel) => rel.iter().any(|r| comps(&r.selector.components)),
            Component::Nth(n) => n.of.as_deref().is_some_and(uses_scope),
            _ => false,
        })
    }
    list.iter().any(|s| comps(&s.components))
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
                    bits: rustomium_dom::class_token_bits(SCOPE_ATTR.as_bytes()),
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
    selectors: Rc<[Selector]>,
    f: impl FnOnce(&Dom, &MatchingContext<'_>, &[Selector]) -> R,
) -> R {
    let is_element = with_dom(vm, |d| d.element(scope).is_some());
    let mut found = false;
    // `:scope` is rewritten on a copy (most selectors have none).
    let mut selectors = selectors;
    if is_element && uses_scope(&selectors) {
        let mut copy = selectors.to_vec();
        rewrite_list(&mut copy, &mut found);
        selectors = Rc::from(copy);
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
    let (hover, active) = crate::view::pointer_state(vm);
    let r = with_dom(vm, |d| {
        let quirks = d.document_mode(d.node_document(scope)) == DocumentMode::Quirks;
        // Form state (`:checked`, `:valid`, …), focus (`:focus`) and the
        // pointer (`:hover`, `:active`).
        let state = crate::dom::forms::ScriptElementState {
            dom: d,
            focused,
            hover,
            active,
        };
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

/// [`matches_el`] for the walk of a query over a subtree: nearly every
/// element fails on the type, id, class or attribute selectors of the
/// subject compound, which are checked on the element's own data before
/// the matcher runs.
fn query_matches(cx: &MatchingContext<'_>, sel: &[Selector], n: NodeId, e: &ElementData) -> bool {
    sel.iter()
        .any(|s| s.pseudo_element.is_none() && cx.may_match(s, e) && cx.matches(s, n))
}

/// The id of a selector list that is one `#id` (looked up in the DOM's id
/// index instead of a walk), unless ids match case-insensitively (quirks
/// mode).
fn plain_id<'a>(d: &Dom, scope: NodeId, sel: &'a [Selector]) -> Option<&'a str> {
    let [s] = sel else { return None };
    let [Component::Id(id)] = &s.components[..] else {
        return None;
    };
    (s.pseudo_element.is_none() && d.document_mode(d.node_document(scope)) != DocumentMode::Quirks)
        .then_some(&**id)
}

/// `querySelector()`.
pub fn query_selector(vm: &mut Vm, this: NodeId, text: &str) -> JsResult<Option<NodeId>> {
    let sel = parse(vm, text)?;
    if let Some(found) = with_dom(vm, |d| {
        plain_id(d, this, &sel).map(|id| d.first_element_with_id(this, id))
    }) {
        return Ok(found);
    }
    Ok(with_scope(vm, this, sel, |d, cx, sel| {
        d.descendant_elements(this)
            .find(|&(n, e)| query_matches(cx, sel, n, e))
            .map(|(n, _)| n)
    }))
}

/// `querySelectorAll()`.
pub fn query_selector_all(vm: &mut Vm, this: NodeId, text: &str) -> JsResult<ObjRef> {
    let sel = parse(vm, text)?;
    let by_id = with_dom(vm, |d| {
        plain_id(d, this, &sel).map(|id| d.elements_with_id(this, id))
    });
    let found = if let Some(found) = by_id {
        found
    } else {
        with_scope(vm, this, sel, |d, cx, sel| {
            d.descendant_elements(this)
                .filter(|&(n, e)| query_matches(cx, sel, n, e))
                .map(|(n, _)| n)
                .collect::<Vec<_>>()
        })
    };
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plain_ids_use_the_index() {
        let mut d = Dom::new();
        let doc = d.create_document();
        let id = |d: &Dom, t: &str| {
            plain_id(d, doc, &parse_cached(t).expect("parses")).map(str::to_owned)
        };
        assert_eq!(id(&d, "#a").as_deref(), Some("a"));
        assert_eq!(id(&d, " #a-b\\.c ").as_deref(), Some("a-b.c"));
        // (`*#a` is `#a`.)
        assert_eq!(id(&d, "*#a").as_deref(), Some("a"));
        for t in ["#a, #b", "div#a", "#a::before", "#a > b", "#a.b"] {
            assert_eq!(id(&d, t), None, "{t}");
        }
        d.set_document_mode(doc, DocumentMode::Quirks);
        assert_eq!(id(&d, "#a"), None);
    }
}
