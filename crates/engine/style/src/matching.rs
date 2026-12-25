//! Selector matching against the DOM.
//!
//! <https://www.w3.org/TR/selectors-4/#match-a-selector-against-an-element>
//!
//! Matching is right to left. Failures carry a hint about where matching can
//! resume (the classic technique of returning "restart from the closest
//! descendant/later sibling combinator"), which keeps descendant and sibling
//! combinators from backtracking exponentially. Structural pseudo-classes
//! use a per-parent index cache, so `:nth-child()` is O(1) per element after
//! one pass over the siblings. `:has()` results are memoized per element,
//! descendant `:has(compound)` is computed bottom-up, and the total work
//! spent in `:has()` per style resolution is bounded ([`HAS_BUDGET`]).

use std::cell::{Cell, RefCell};
use std::collections::HashMap;

use crate::fxhash::FxHashMap;

use rustomium_dom::{Dom, ElementData, Namespace, NodeData, NodeId};

use crate::selectors::{
    AttrCase, AttrNamespace, AttrOperator, AttrSelector, Combinator, Component, Dir, NthKind,
    NthSelector, RelativeSelector, Selector,
};

/// Upper bound on nodes visited by `:has()` per resolution; beyond it,
/// `:has()` stops matching (protects against pathological pages).
pub const HAS_BUDGET: u64 = 20_000_000;

/// Dynamic element state (hover, focus, …), supplied by the embedder.
///
/// The default implementation of every method reports "no state", which is
/// what a page without user interaction looks like.
pub trait ElementStateProvider: std::fmt::Debug {
    /// The element under the pointer (`:hover` matches it and its ancestors).
    fn hovered(&self) -> Option<NodeId> {
        None
    }
    /// The element being activated (`:active` matches it and its ancestors).
    fn active(&self) -> Option<NodeId> {
        None
    }
    /// The focused element (`:focus`, `:focus-within`).
    fn focused(&self) -> Option<NodeId> {
        None
    }
    /// Whether the focused element should show a focus indicator (`:focus-visible`).
    fn focus_visible(&self) -> bool {
        false
    }
    /// The document's target element (`:target`).
    fn target(&self) -> Option<NodeId> {
        None
    }
    /// Overrides checkedness (`:checked`); `None` uses the `checked`/`selected` attributes.
    fn checked(&self, _element: NodeId) -> Option<bool> {
        None
    }
    /// Overrides custom element definedness (`:defined`); `None` treats
    /// elements with a valid custom element name as undefined.
    fn defined(&self, _element: NodeId) -> Option<bool> {
        None
    }
    /// Constraint validity (`:valid` / `:invalid`); `None` makes `:valid`
    /// match everything and `:invalid` nothing (no form state known).
    fn validity(&self, _element: NodeId) -> Option<ConstraintValidity> {
        None
    }
    /// Overrides `:placeholder-shown` (the control's current value is
    /// empty); `None` uses the `value` attribute / text content.
    fn placeholder_shown(&self, _element: NodeId) -> Option<bool> {
        None
    }
    /// Whether the link `element` is visited (`:visited`; `:link` matches
    /// the other links).
    fn visited(&self, _element: NodeId) -> bool {
        false
    }
}

/// The constraint-validation state of an element for `:valid` / `:invalid`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConstraintValidity {
    /// A candidate for constraint validation that satisfies its constraints
    /// (or a form / fieldset without invalid controls).
    Valid,
    /// It does not satisfy its constraints.
    Invalid,
    /// Neither `:valid` nor `:invalid` matches.
    NotApplicable,
}

/// No dynamic state.
#[derive(Debug, Default, Clone, Copy)]
pub struct NoElementState;

impl ElementStateProvider for NoElementState {}

/// Result of matching part of a complex selector.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MatchResult {
    Matched,
    NotMatchedRestartFromClosestLaterSibling,
    NotMatchedRestartFromClosestDescendant,
    NotMatchedGlobally,
}

#[derive(Debug, Clone, Copy, Default)]
struct NthInfo {
    index: u32,
    last_index: u32,
    type_index: u32,
    type_last_index: u32,
}

/// Matching state for one document (caches live as long as this does; it
/// must not outlive DOM changes).
#[derive(Debug)]
pub struct MatchingContext<'a> {
    /// The DOM.
    pub dom: &'a Dom,
    /// Whether the document is in quirks mode (class/ID matching is then
    /// ASCII case-insensitive).
    pub quirks: bool,
    /// Dynamic state.
    pub state: &'a dyn ElementStateProvider,
    /// Sibling positions by node index (a map, not a table: a context is
    /// often made for a single query, and a table would be as long as the
    /// highest node index of the whole arena).
    nth_cache: RefCell<FxHashMap<u32, NthInfo>>,
    has_cache: RefCell<FxHashMap<(usize, NodeId), bool>>,
    /// What the rest of a selector gives from an ancestor, for
    /// [`MatchingContext::matches_memo`]: by the address of the child or
    /// descendant combinator and the first element it steps to (the DOM and
    /// the element states do not change while a context lives, and the
    /// selectors matched with it outlive it).
    ancestors: RefCell<FxHashMap<(usize, NodeId), MatchResult>>,
    /// Hits of `ancestors` (for the occasional check against a walk).
    ancestor_hits: Cell<u32>,
    /// "Some descendant matches the compound", per relative selector
    /// (by address) and node index: 0 unknown, 1 no, 2 yes.
    has_subtree: RefCell<FxHashMap<usize, Vec<u8>>>,
    has_budget: Cell<u64>,
    /// While tracing: `:has()` arguments computed (not from the cache), by
    /// relative selector address: (text, computations, nanoseconds).
    has_stats: Option<RefCell<FxHashMap<usize, HasStat>>>,
    /// The shadow root whose style rules are being matched (`None` for
    /// the document's): its host is featureless and the top of the
    /// ancestor chain for combinators.
    scope: Cell<Option<NodeId>>,
    /// The scoping root `:scope` matches while an `@scope` rule's
    /// selectors are matched (`None`: the root element).
    scope_root: Cell<Option<NodeId>>,
    /// Whether an element is a scoping root of an `@scope` rule (by the
    /// rule's address): nested scopes ask about the same ancestors again.
    scope_roots: RefCell<FxHashMap<(usize, NodeId), bool>>,
}

fn is_html(e: &ElementData) -> bool {
    e.namespace == Some(Namespace::Html)
}

/// HTML attributes whose values are matched case-insensitively by
/// attribute selectors without a flag.
///
/// <https://html.spec.whatwg.org/multipage/semantics-other.html#case-sensitivity-of-selectors>
fn html_case_insensitive_attr(name: &str) -> bool {
    matches!(
        name,
        "accept"
            | "accept-charset"
            | "align"
            | "alink"
            | "axis"
            | "bgcolor"
            | "charset"
            | "checked"
            | "clear"
            | "codetype"
            | "color"
            | "compact"
            | "declare"
            | "defer"
            | "dir"
            | "direction"
            | "disabled"
            | "enctype"
            | "face"
            | "frame"
            | "hreflang"
            | "http-equiv"
            | "lang"
            | "language"
            | "link"
            | "media"
            | "method"
            | "multiple"
            | "nohref"
            | "noresize"
            | "noshade"
            | "nowrap"
            | "readonly"
            | "rel"
            | "rev"
            | "rules"
            | "scope"
            | "scrolling"
            | "selected"
            | "shape"
            | "target"
            | "text"
            | "type"
            | "valign"
            | "valuetype"
            | "vlink"
    )
}

fn eq_case(a: &str, b: &str, insensitive: bool) -> bool {
    if insensitive {
        a.eq_ignore_ascii_case(b)
    } else {
        a == b
    }
}

fn is_ascii_ws(c: char) -> bool {
    matches!(c, ' ' | '\t' | '\n' | '\x0C' | '\r')
}

/// Whether element `e` matches attribute selector `a`.
///
/// This runs for every element a `querySelector()` with an attribute
/// selector walks over, nearly always without finding the attribute.
pub(crate) fn attribute_matches(a: &AttrSelector, e: &ElementData) -> bool {
    // (The attribute word rejects nearly every element a query walks.)
    if e.attribute_word() & a.bits != a.bits {
        return false;
    }
    let html = is_html(e);
    let name: &str = if html { &a.lower_name } else { &a.name };
    e.attributes.iter().any(|attr| {
        *attr.local_name == *name
            && match &a.namespace {
                AttrNamespace::None => attr.namespace.is_none(),
                AttrNamespace::Any => true,
                AttrNamespace::Specific(ns) => attr.namespace.as_ref() == Some(ns),
            }
            && attribute_value_matches(a, &attr.value, html)
    })
}

/// Whether the value `v` of an attribute that `a` names satisfies `a` (on
/// an HTML element if `html`).
fn attribute_value_matches(a: &AttrSelector, v: &str, html: bool) -> bool {
    let want: &str = &a.value;
    if a.operator == AttrOperator::Exists {
        return true;
    }
    let insensitive = match a.case {
        AttrCase::Insensitive => true,
        AttrCase::Sensitive => false,
        AttrCase::Default => html && html_case_insensitive_attr(&a.lower_name),
    };
    match a.operator {
        AttrOperator::Exists => true,
        AttrOperator::Equals => eq_case(v, want, insensitive),
        AttrOperator::Includes => {
            !want.is_empty()
                && !want.contains(is_ascii_ws)
                && v.split(is_ascii_ws).any(|w| eq_case(w, want, insensitive))
        }
        AttrOperator::DashMatch => {
            eq_case(v, want, insensitive)
                || (v.len() > want.len()
                    && v.as_bytes()[want.len()] == b'-'
                    && v.is_char_boundary(want.len())
                    && eq_case(&v[..want.len()], want, insensitive))
        }
        AttrOperator::Prefix => {
            !want.is_empty()
                && v.len() >= want.len()
                && v.is_char_boundary(want.len())
                && eq_case(&v[..want.len()], want, insensitive)
        }
        AttrOperator::Suffix => {
            !want.is_empty()
                && v.len() >= want.len()
                && v.is_char_boundary(v.len() - want.len())
                && eq_case(&v[v.len() - want.len()..], want, insensitive)
        }
        AttrOperator::Substring => {
            !want.is_empty()
                && if insensitive {
                    // Bytes compared without allocating lowercase copies;
                    // a match of valid UTF-8 starts on a character boundary.
                    v.as_bytes()
                        .windows(want.len())
                        .any(|w| w.eq_ignore_ascii_case(want.as_bytes()))
                } else {
                    v.contains(want)
                }
        }
    }
}

fn id_matches(e: &ElementData, id: &str, quirks: bool) -> bool {
    e.attribute_ns(None, "id")
        .is_some_and(|v| eq_case(v, id, quirks))
}

fn class_matches(e: &ElementData, class: &str, bits: u64, quirks: bool) -> bool {
    rustomium_base::stats::count("match.class");
    // (The class word rejects nearly every element a query walks.)
    if e.class_word() & bits != bits {
        return false;
    }
    rustomium_base::stats::count("match.class.scanned");
    let hit = e
        .attribute_ns(None, "class")
        .is_some_and(|v| class_list_contains(v.as_bytes(), class.as_bytes(), quirks));
    if hit {
        rustomium_base::stats::count("match.class.hit");
    }
    hit
}

/// Whether the whitespace-separated list `list` has the token `want`
/// (ASCII case-insensitively in quirks mode). Bytes, not characters: the
/// separators are ASCII, and a token of the same length that equals `want`
/// is `want` (no UTF-8 decoding, which `str::split` with a `char` predicate
/// did for every byte of every `class` attribute matched).
fn class_list_contains(list: &[u8], want: &[u8], insensitive: bool) -> bool {
    let is_ws = |b: u8| matches!(b, b' ' | b'\t' | b'\n' | b'\x0C' | b'\r');
    let n = want.len();
    if n == 0 || list.len() < n {
        return false;
    }
    let mut i = 0;
    while i < list.len() {
        if is_ws(list[i]) {
            i += 1;
            continue;
        }
        let start = i;
        while i < list.len() && !is_ws(list[i]) {
            i += 1;
        }
        let token = &list[start..i];
        if token.len() == n
            && if insensitive {
                token.eq_ignore_ascii_case(want)
            } else {
                token == want
            }
        {
            return true;
        }
    }
    false
}

fn local_name_matches(e: &ElementData, name: &str, lower: &str) -> bool {
    if is_html(e) {
        *e.local_name == *lower
    } else {
        *e.local_name == *name
    }
}

impl<'a> MatchingContext<'a> {
    /// A context for matching in `dom`.
    pub fn new(dom: &'a Dom, quirks: bool, state: &'a dyn ElementStateProvider) -> Self {
        MatchingContext {
            dom,
            quirks,
            state,
            nth_cache: RefCell::new(FxHashMap::default()),
            has_cache: RefCell::new(FxHashMap::default()),
            ancestors: RefCell::new(FxHashMap::default()),
            ancestor_hits: Cell::new(0),
            has_subtree: RefCell::new(FxHashMap::default()),
            has_budget: Cell::new(HAS_BUDGET),
            has_stats: rustomium_base::trace::enabled().then(RefCell::default),
            scope: Cell::new(None),
            scope_root: Cell::new(None),
            scope_roots: RefCell::new(FxHashMap::default()),
        }
    }

    /// Runs `f` with `root` as the element `:scope` matches.
    fn with_scope_root<R>(&self, root: Option<NodeId>, f: impl FnOnce() -> R) -> R {
        let saved = self.scope_root.replace(root);
        let r = f();
        self.scope_root.set(saved);
        r
    }

    /// Matches a rule of the `@scope` rules `scopes` (outermost first)
    /// against `el` (CSS Cascade 6 §2.5): `f` matches its selector, with
    /// `:scope` standing for a scoping root of the innermost rule that is
    /// an inclusive ancestor of `el`, `el` not being in or below one of
    /// that root's scoping limits. Returns the hops between the nearest
    /// such root and `el` (the scope proximity).
    pub(crate) fn match_in_scopes(
        &self,
        scopes: &[std::sync::Arc<crate::stylesheet::ScopeRule>],
        el: NodeId,
        f: &dyn Fn() -> bool,
    ) -> Option<u32> {
        let (scope, outer) = scopes.split_last()?;
        let implicit = scope
            .start
            .is_none()
            .then(|| self.implicit_scope_root(scope.owner, el));
        if implicit == Some(None) {
            return None;
        }
        let mut hops = 0u32;
        let mut at = Some(el);
        let key = std::sync::Arc::as_ptr(scope) as usize;
        while let Some(root) = at {
            let known = self.scope_roots.borrow().get(&(key, root)).copied();
            let is_root = if let Some(known) = known {
                known
            } else {
                let is_root = match (&scope.start, implicit) {
                    (_, Some(r)) => {
                        r == Some(root)
                            && (outer.is_empty()
                                || self.match_in_scopes(outer, root, &|| true).is_some())
                    }
                    (Some(start), None) => {
                        if outer.is_empty() {
                            self.with_scope_root(None, || self.matches_any(start, root))
                        } else {
                            self.match_in_scopes(outer, root, &|| self.matches_any(start, root))
                                .is_some()
                        }
                    }
                    (None, None) => false,
                };
                self.scope_roots.borrow_mut().insert((key, root), is_root);
                is_root
            };
            if is_root && !self.limited(scope, root, el) && self.with_scope_root(Some(root), f) {
                return Some(hops);
            }
            if implicit.is_some_and(|r| r == Some(root)) {
                return None;
            }
            hops += 1;
            at = self.scope_parent(root);
        }
        None
    }

    /// The parent element of `n`, the host of its shadow root, or its
    /// document (an implicit scope's root).
    fn scope_parent(&self, n: NodeId) -> Option<NodeId> {
        self.dom.parent_element(n).or_else(|| {
            let p = self.dom.parent(n)?;
            match self.dom.data(p) {
                NodeData::Document(_) => Some(p),
                _ => self.dom.shadow_host(p),
            }
        })
    }

    /// The scoping root above the root element when it is a document
    /// (a featureless ancestor that only `:scope` matches).
    fn document_scope_root(&self, el: NodeId) -> Option<NodeId> {
        let root = self.scope_root.get()?;
        (self.dom.element(root).is_none() && self.dom.parent(el) == Some(root)).then_some(root)
    }

    /// Whether `el` is in or below a scoping limit of the scope rooted at
    /// `root` (which may be a limit itself).
    fn limited(&self, scope: &crate::stylesheet::ScopeRule, root: NodeId, el: NodeId) -> bool {
        let Some(end) = &scope.end else {
            return false;
        };
        self.with_scope_root(Some(root), || {
            let mut at = Some(el);
            while let Some(n) = at {
                if self.matches_any(end, n) {
                    return true;
                }
                if n == root {
                    return false;
                }
                at = self.scope_parent(n);
            }
            false
        })
    }

    /// The root of an implicit scope: the parent element of the sheet's
    /// owner (the host when its parent is a shadow root); without an owner,
    /// the root of `el`'s tree (its root element, or its shadow host).
    fn implicit_scope_root(&self, owner: Option<NodeId>, el: NodeId) -> Option<NodeId> {
        let parent = match owner.filter(|&o| self.dom.contains(o)) {
            Some(owner) => self.dom.parent(owner)?,
            None => {
                // (A constructed sheet: the shadow host for a shadow
                // root's; the document node for a document's.)
                let mut top = el;
                while let Some(p) = self.dom.parent(top) {
                    top = p;
                }
                top
            }
        };
        match self.dom.data(parent) {
            NodeData::Element(_) => Some(parent),
            NodeData::Document(_) => Some(parent),
            _ => self.dom.shadow_host(parent),
        }
    }

    /// While tracing: the `:has()` arguments computed so far (selector
    /// text, computations, nanoseconds), most expensive first.
    pub fn has_stats(&self) -> Vec<HasStat> {
        let Some(stats) = &self.has_stats else {
            return Vec::new();
        };
        let mut v: Vec<HasStat> = stats.borrow().values().cloned().collect();
        v.sort_by_key(|a| std::cmp::Reverse(a.2));
        v
    }

    /// Sets the tree scope of the rules matched next (a shadow root, or
    /// `None` for the document) and returns the previous one.
    pub fn set_scope(&self, scope: Option<NodeId>) -> Option<NodeId> {
        self.scope.replace(scope)
    }

    /// The host of the current scope.
    fn scope_host(&self) -> Option<NodeId> {
        self.scope.get().and_then(|r| self.dom.shadow_host(r))
    }

    /// Whether `el` is the featureless shadow host of the current scope.
    fn featureless(&self, el: NodeId) -> bool {
        self.scope.get().is_some() && self.scope_host() == Some(el)
    }

    /// The parent element for combinators: the DOM parent element, or the
    /// (featureless) host for the top-level elements of the scope's shadow
    /// tree.
    fn parent_for_matching(&self, el: NodeId) -> Option<NodeId> {
        if self.featureless(el) {
            return None;
        }
        let p = self.dom.parent(el)?;
        if self.dom.element(p).is_some() {
            return Some(p);
        }
        match self.scope.get() {
            Some(root) if root == p => self.dom.shadow_host(root),
            _ => None,
        }
    }

    /// The slot of the current scope that `el` is assigned to (directly
    /// or through nested slots).
    fn scoped_slot(&self, el: NodeId) -> Option<NodeId> {
        let root = self.scope.get()?;
        let mut cur = el;
        for _ in 0..64 {
            let slot = self.dom.assigned_slot(cur)?;
            if self.dom.containing_shadow_root(slot) == Some(root) {
                return Some(slot);
            }
            cur = slot;
        }
        None
    }

    fn with_scope<R>(&self, scope: Option<NodeId>, f: impl FnOnce() -> R) -> R {
        let saved = self.scope.replace(scope);
        let r = f();
        self.scope.set(saved);
        r
    }

    fn element(&self, id: NodeId) -> Option<&'a ElementData> {
        if !self.dom.contains(id) {
            return None;
        }
        self.dom.element(id)
    }

    fn prev_element_sibling(&self, id: NodeId) -> Option<NodeId> {
        let mut cur = self.dom.previous_sibling(id);
        while let Some(c) = cur {
            if self.dom.element(c).is_some() {
                return Some(c);
            }
            cur = self.dom.previous_sibling(c);
        }
        None
    }

    fn next_element_sibling(&self, id: NodeId) -> Option<NodeId> {
        let mut cur = self.dom.next_sibling(id);
        while let Some(c) = cur {
            if self.dom.element(c).is_some() {
                return Some(c);
            }
            cur = self.dom.next_sibling(c);
        }
        None
    }

    /// Whether `selector` matches `element` (the pseudo-element part, if
    /// any, is ignored: the caller decides which pseudo-element it styles).
    pub fn matches(&self, selector: &Selector, element: NodeId) -> bool {
        self.matches_complex(&selector.components, 0, element, None, false) == MatchResult::Matched
    }

    /// [`MatchingContext::matches`], keeping what the parts after child and
    /// descendant combinators give from each ancestor they reach, and
    /// reusing it: siblings and cousins matched against the same selector
    /// walk their common ancestors once. For selectors whose ancestor
    /// compounds the ancestor filter cannot decide (attributes,
    /// pseudo-classes: see `ancestor_memo`), which `selector` must
    /// outlive this context. Not with a shadow tree scope (as plain
    /// matching then).
    pub fn matches_memo(&self, selector: &Selector, element: NodeId) -> bool {
        let memo = self.scope.get().is_none();
        self.matches_complex(&selector.components, 0, element, None, memo) == MatchResult::Matched
    }

    /// A cheap necessary condition for [`MatchingContext::matches`]: whether
    /// the type, id, class and attribute selectors of the selector's
    /// subject compound hold for an element with the data `e`. `false`
    /// means the selector cannot match that element; `true` says nothing.
    ///
    /// For callers that test one selector against many elements
    /// (`querySelector()` over a large document): it looks at nothing but
    /// the element's own name and attributes, so most elements are
    /// rejected without running the matcher.
    pub fn may_match(&self, selector: &Selector, e: &ElementData) -> bool {
        for c in &selector.components {
            let holds = match c {
                Component::Combinator(_) => break,
                Component::LocalName { name, lower } => local_name_matches(e, name, lower),
                Component::Namespace(ns) => e.namespace == *ns,
                Component::Id(id) => id_matches(e, id, self.quirks),
                Component::Class(class, bits) => class_matches(e, class, *bits, self.quirks),
                Component::Attribute(a) => attribute_matches(a, e),
                _ => true,
            };
            if !holds {
                return false;
            }
        }
        true
    }

    /// Whether any selector of the list matches.
    pub fn matches_any(&self, list: &[Selector], element: NodeId) -> bool {
        list.iter().any(|s| self.matches(s, element))
    }

    fn matches_complex(
        &self,
        comps: &[Component],
        start: usize,
        element: NodeId,
        anchor: Option<NodeId>,
        memo: bool,
    ) -> MatchResult {
        let mut i = start;
        let featureless = self.featureless(element);
        while i < comps.len() {
            match &comps[i] {
                Component::Combinator(_) => break,
                c => {
                    if featureless
                        && !matches!(
                            c,
                            Component::Host(_)
                                | Component::HostContext(_)
                                | Component::Is(_)
                                | Component::Where(_)
                                | Component::Not(_)
                                | Component::Always
                        )
                    {
                        return MatchResult::NotMatchedRestartFromClosestLaterSibling;
                    }
                    if !self.matches_simple(c, element, anchor) {
                        return MatchResult::NotMatchedRestartFromClosestLaterSibling;
                    }
                }
            }
            i += 1;
        }
        let Some(Component::Combinator(comb)) = comps.get(i) else {
            return MatchResult::Matched;
        };
        let comb = *comb;
        let next = i + 1;
        let candidate_not_found = match comb {
            Combinator::NextSibling | Combinator::LaterSibling => {
                MatchResult::NotMatchedRestartFromClosestDescendant
            }
            Combinator::Child | Combinator::Descendant | Combinator::Slot => {
                MatchResult::NotMatchedGlobally
            }
        };
        let scoped = self.scope.get().is_some();
        let step = |e: NodeId| match comb {
            Combinator::Child | Combinator::Descendant if scoped => self.parent_for_matching(e),
            Combinator::Child | Combinator::Descendant => self
                .dom
                .parent_element(e)
                .or_else(|| self.document_scope_root(e)),
            Combinator::NextSibling | Combinator::LaterSibling => {
                if self.featureless(e) {
                    None
                } else {
                    self.prev_element_sibling(e)
                }
            }
            Combinator::Slot => self.scoped_slot(e),
        };
        let mut cur = step(element);
        // (With the memo: the result of this combinator from the first
        // element it steps to, kept for the elements visited.)
        if memo
            && anchor.is_none()
            && matches!(comb, Combinator::Child | Combinator::Descendant)
            && let Some(first) = cur
        {
            let at = std::ptr::from_ref(&comps[i]) as usize;
            if let Some(&r) = self.ancestors.borrow().get(&(at, first)) {
                rustomium_base::stats::count("match.ancestor_memo.hits");
                let hits = self.ancestor_hits.get().wrapping_add(1);
                self.ancestor_hits.set(hits);
                if ancestor_memo_checked(hits) {
                    let walked =
                        self.walk(comps, comb, next, first, candidate_not_found, &mut None);
                    if walked != r {
                        let line = format!(
                            "ancestor memo: {:?} kept, {walked:?} walked ({})",
                            r,
                            describe_components_of(comps)
                        );
                        if cfg!(test) {
                            panic!("{line}");
                        }
                        eprintln!("rustomium-verify: {line}");
                    }
                }
                return r;
            }
            let mut visited = Visited::default();
            let r = self.walk(
                comps,
                comb,
                next,
                first,
                candidate_not_found,
                &mut Some(&mut visited),
            );
            let mut map = self.ancestors.borrow_mut();
            for &v in &visited.nodes[..visited.len] {
                map.insert((at, v), r);
            }
            rustomium_base::stats::add("match.ancestor_memo.kept", visited.len as u64);
            return r;
        }
        loop {
            let Some(e) = cur else {
                return candidate_not_found;
            };
            if matches!(comb, Combinator::Child | Combinator::Descendant) {
                rustomium_base::stats::count("match.combinator_steps");
            }
            let r = self.matches_complex(comps, next, e, anchor, false);
            match (r, comb) {
                (MatchResult::Matched | MatchResult::NotMatchedGlobally, _)
                | (_, Combinator::NextSibling | Combinator::Slot) => return r,
                (_, Combinator::Child) => {
                    return MatchResult::NotMatchedRestartFromClosestDescendant;
                }
                (MatchResult::NotMatchedRestartFromClosestDescendant, Combinator::LaterSibling) => {
                    return r;
                }
                _ => {}
            }
            cur = step(e);
        }
    }

    /// The result of a child or descendant combinator at `comps[next - 1]`
    /// from `first`, the element it steps to (no anchor, no scope; the
    /// parts after it with the memo). With `visited`: the elements whose
    /// result it is, as far as they fit, which end at an element whose
    /// result was kept (the walk stops there).
    fn walk(
        &self,
        comps: &[Component],
        comb: Combinator,
        next: usize,
        first: NodeId,
        not_found: MatchResult,
        visited: &mut Option<&mut Visited>,
    ) -> MatchResult {
        let at = std::ptr::from_ref(&comps[next - 1]) as usize;
        let mut cur = Some(first);
        while let Some(e) = cur {
            if e != first
                && visited.is_some()
                && let Some(&r) = self.ancestors.borrow().get(&(at, e))
            {
                rustomium_base::stats::count("match.ancestor_memo.walk_hits");
                return r;
            }
            if let Some(v) = visited.as_deref_mut()
                && v.len < v.nodes.len()
            {
                v.nodes[v.len] = e;
                v.len += 1;
            }
            rustomium_base::stats::count("match.ancestor_steps");
            let r = self.matches_complex(comps, next, e, None, visited.is_some());
            match (r, comb) {
                (MatchResult::Matched | MatchResult::NotMatchedGlobally, _) => return r,
                (_, Combinator::Child) => {
                    return MatchResult::NotMatchedRestartFromClosestDescendant;
                }
                _ => {}
            }
            cur = self.dom.parent_element(e);
        }
        not_found
    }

    fn matches_simple(&self, c: &Component, el: NodeId, anchor: Option<NodeId>) -> bool {
        let Some(e) = self.element(el) else {
            // A document as an `@scope` root: only `:scope` matches it.
            return self.scope_root.get() == Some(el)
                && match c {
                    Component::Scope => true,
                    Component::Is(l) | Component::Where(l) => self.matches_any(l, el),
                    _ => false,
                };
        };
        match c {
            Component::Combinator(_) => false,
            // These five are also what `may_match` evaluates.
            Component::LocalName { name, lower } => local_name_matches(e, name, lower),
            Component::Namespace(ns) => e.namespace == *ns,
            Component::Id(id) => id_matches(e, id, self.quirks),
            Component::Class(class, bits) => class_matches(e, class, *bits, self.quirks),
            Component::Attribute(a) => self.matches_attribute(a, e),
            Component::Root => self
                .dom
                .parent(el)
                .is_some_and(|p| matches!(self.dom.data(p), NodeData::Document(_))),
            Component::Scope => match self.scope_root.get() {
                Some(root) => el == root,
                None => self
                    .dom
                    .parent(el)
                    .is_some_and(|p| matches!(self.dom.data(p), NodeData::Document(_))),
            },
            Component::Empty => self.dom.children(el).all(|c| match self.dom.data(c) {
                NodeData::Element(_) => false,
                NodeData::Text(t) => t.is_empty(),
                _ => true,
            }),
            Component::Nth(n) => self.matches_nth(n, el, e),
            Component::OnlyChild => {
                self.prev_element_sibling(el).is_none() && self.next_element_sibling(el).is_none()
            }
            Component::OnlyOfType => {
                let info = self.nth_info(el);
                info.type_index == 1 && info.type_last_index == 1
            }
            Component::AnyLink | Component::Link | Component::Visited => {
                is_html(e)
                    && matches!(&*e.local_name, "a" | "area")
                    && e.attribute_ns(None, "href").is_some()
                    && match c {
                        Component::Link => !self.state.visited(el),
                        Component::Visited => self.state.visited(el),
                        _ => true,
                    }
            }
            Component::Hover => self
                .state
                .hovered()
                .is_some_and(|h| self.dom.contains(h) && self.dom.is_inclusive_ancestor(el, h)),
            Component::Active => self
                .state
                .active()
                .is_some_and(|h| self.dom.contains(h) && self.dom.is_inclusive_ancestor(el, h)),
            Component::Focus => self.state.focused() == Some(el),
            Component::FocusVisible => {
                self.state.focused() == Some(el) && self.state.focus_visible()
            }
            Component::FocusWithin => self
                .state
                .focused()
                .is_some_and(|f| self.dom.contains(f) && self.dom.is_inclusive_ancestor(el, f)),
            Component::Target => self.state.target() == Some(el),
            Component::Checked => self.is_checked(el, e),
            Component::Indeterminate => {
                is_html(e)
                    && &*e.local_name == "progress"
                    && e.attribute_ns(None, "value").is_none()
            }
            Component::Disabled => self.is_disabled(el, e) == Some(true),
            Component::Enabled => self.is_disabled(el, e) == Some(false),
            Component::Required => is_form_input(e) && e.attribute_ns(None, "required").is_some(),
            Component::Optional => is_form_input(e) && e.attribute_ns(None, "required").is_none(),
            Component::ReadWrite => self.is_read_write(el, e),
            Component::ReadOnly => !self.is_read_write(el, e),
            Component::PlaceholderShown => self
                .state
                .placeholder_shown(el)
                .unwrap_or_else(|| self.placeholder_shown(el, e)),
            Component::Valid => self
                .state
                .validity(el)
                .is_none_or(|v| v == ConstraintValidity::Valid),
            Component::Invalid => self.state.validity(el) == Some(ConstraintValidity::Invalid),
            Component::Default => self.is_checked(el, e),
            Component::State(name) => self.dom.has_custom_state(el, name),
            Component::Defined => self
                .state
                .defined(el)
                .unwrap_or_else(|| self.dom.is_defined(el)),
            Component::Lang(langs) => {
                let lang = self.lang_of(el);
                langs.iter().any(|l| lang_matches(lang, l))
            }
            Component::Dir(d) => self.dir_of(el) == *d,
            Component::Heading(levels) => {
                is_html(e)
                    && heading_level(&e.local_name)
                        .is_some_and(|lvl| levels.is_empty() || levels.contains(&lvl))
            }
            Component::Modal => self.dom.is_modal(el),
            Component::PopoverOpen => self.dom.is_popover_showing(el),
            Component::Fullscreen => self.dom.is_fullscreen(el),
            Component::PictureInPicture => self.dom.is_picture_in_picture(el),
            Component::Open => {
                is_html(e)
                    && matches!(&*e.local_name, "details" | "dialog")
                    && e.attribute_ns(None, "open").is_some()
            }
            Component::Never => false,
            Component::Always => true,
            Component::Is(list) | Component::Where(list) => list.iter().any(|s| {
                self.matches_complex(&s.components, 0, el, anchor, false) == MatchResult::Matched
            }),
            Component::Not(list) => !list.iter().any(|s| {
                self.matches_complex(&s.components, 0, el, anchor, false) == MatchResult::Matched
            }),
            Component::Has(rels) => rels.iter().any(|r| self.matches_has(r, el)),
            Component::RelativeAnchor => anchor == Some(el),
            Component::Host(arg) => {
                self.featureless(el)
                    && arg
                        .as_deref()
                        .is_none_or(|l| self.with_scope(None, || self.matches_any(l, el)))
            }
            Component::HostContext(list) => {
                self.featureless(el)
                    && self.with_scope(None, || {
                        let mut cur = Some(el);
                        while let Some(n) = cur {
                            if self.dom.element(n).is_some() && self.matches_any(list, n) {
                                return true;
                            }
                            cur = self.dom.parent_or_host(n);
                        }
                        false
                    })
            }
            Component::Slotted(list) => self.with_scope(None, || self.matches_any(list, el)),
        }
    }

    fn matches_attribute(&self, a: &AttrSelector, e: &ElementData) -> bool {
        attribute_matches(a, e)
    }

    fn nth_info(&self, el: NodeId) -> NthInfo {
        if let Some(info) = self.nth_cache.borrow().get(&el.index()) {
            return *info;
        }
        // Fill the cache for all element siblings at once.
        let Some(parent) = self.dom.parent(el) else {
            return NthInfo {
                index: 1,
                last_index: 1,
                type_index: 1,
                type_last_index: 1,
            };
        };
        let children: Vec<NodeId> = self.dom.element_children(parent).collect();
        let n = children.len() as u32;
        let mut type_counts: HashMap<(Option<&Namespace>, &str), u32> = HashMap::new();
        let mut infos: Vec<NthInfo> = Vec::with_capacity(children.len());
        for (i, &c) in children.iter().enumerate() {
            let e = self.dom.element(c);
            let key = e.map(|e| (e.namespace.as_ref(), &*e.local_name));
            let ti = key.map_or(1, |k| {
                let t = type_counts.entry(k).or_insert(0);
                *t += 1;
                *t
            });
            infos.push(NthInfo {
                index: i as u32 + 1,
                last_index: n - i as u32,
                type_index: ti,
                type_last_index: 0,
            });
        }
        for (info, &c) in infos.iter_mut().zip(&children) {
            let e = self.dom.element(c);
            let total = e
                .map(|e| (e.namespace.as_ref(), &*e.local_name))
                .and_then(|k| type_counts.get(&k).copied())
                .unwrap_or(1);
            info.type_last_index = total - info.type_index + 1;
        }
        let mut cache = self.nth_cache.borrow_mut();
        cache.reserve(children.len());
        let mut result = NthInfo::default();
        for (info, &c) in infos.iter().zip(&children) {
            cache.insert(c.index(), *info);
            if c == el {
                result = *info;
            }
        }
        result
    }

    fn matches_nth(&self, n: &NthSelector, el: NodeId, _e: &ElementData) -> bool {
        if let Some(of) = &n.of {
            // `of S`: count only siblings matching S (computed directly).
            if !self.matches_any(of, el) {
                return false;
            }
            let mut index = 1i64;
            let mut cur = el;
            loop {
                let sib = match n.kind {
                    NthKind::LastChild => self.next_element_sibling(cur),
                    _ => self.prev_element_sibling(cur),
                };
                let Some(s) = sib else { break };
                if self.matches_any(of, s) {
                    index += 1;
                }
                cur = s;
            }
            return n.matches_index(index);
        }
        let info = self.nth_info(el);
        let index = match n.kind {
            NthKind::Child => info.index,
            NthKind::LastChild => info.last_index,
            NthKind::OfType => info.type_index,
            NthKind::LastOfType => info.type_last_index,
        };
        n.matches_index(i64::from(index))
    }

    fn is_checked(&self, el: NodeId, e: &ElementData) -> bool {
        if let Some(c) = self.state.checked(el) {
            return c;
        }
        if !is_html(e) {
            return false;
        }
        match &*e.local_name {
            "input" => {
                let ty = e.attribute_ns(None, "type").unwrap_or("");
                (ty.eq_ignore_ascii_case("checkbox") || ty.eq_ignore_ascii_case("radio"))
                    && e.attribute_ns(None, "checked").is_some()
            }
            "option" => e.attribute_ns(None, "selected").is_some(),
            _ => false,
        }
    }

    /// `Some(disabled)` for elements that can be disabled, `None` otherwise.
    ///
    /// <https://html.spec.whatwg.org/multipage/semantics-other.html#concept-element-disabled>
    fn is_disabled(&self, el: NodeId, e: &ElementData) -> Option<bool> {
        if !is_html(e) {
            return None;
        }
        let name = &*e.local_name;
        if !matches!(
            name,
            "button" | "input" | "select" | "textarea" | "optgroup" | "option" | "fieldset"
        ) && self.dom.form_associated(el).is_none()
        {
            return None;
        }
        if e.attribute_ns(None, "disabled").is_some() {
            return Some(true);
        }
        match name {
            "option" => {
                let parent = self.dom.parent_element(el);
                Some(parent.and_then(|p| self.element(p)).is_some_and(|p| {
                    p.is_html("optgroup") && p.attribute_ns(None, "disabled").is_some()
                }))
            }
            "optgroup" => Some(false),
            _ => {
                // Inside a disabled fieldset, unless in its first legend.
                let mut child = el;
                for anc in self.dom.ancestors(el) {
                    if let Some(a) = self.element(anc)
                        && a.is_html("fieldset")
                        && a.attribute_ns(None, "disabled").is_some()
                    {
                        let first_legend = self
                            .dom
                            .element_children(anc)
                            .find(|&c| self.element(c).is_some_and(|c| c.is_html("legend")));
                        if first_legend != Some(child) {
                            return Some(true);
                        }
                    }
                    child = anc;
                }
                Some(false)
            }
        }
    }

    fn is_read_write(&self, el: NodeId, e: &ElementData) -> bool {
        if !is_html(e) {
            return false;
        }
        match &*e.local_name {
            "input" => {
                let ty = e
                    .attribute_ns(None, "type")
                    .unwrap_or("text")
                    .to_ascii_lowercase();
                let text_like = matches!(
                    ty.as_str(),
                    "text"
                        | "search"
                        | "url"
                        | "tel"
                        | "email"
                        | "password"
                        | "date"
                        | "month"
                        | "week"
                        | "time"
                        | "datetime-local"
                        | "number"
                        | ""
                ) || !matches!(
                    ty.as_str(),
                    "hidden"
                        | "checkbox"
                        | "radio"
                        | "file"
                        | "submit"
                        | "image"
                        | "reset"
                        | "button"
                        | "range"
                        | "color"
                ) && !ty.is_empty();
                text_like
                    && e.attribute_ns(None, "readonly").is_none()
                    && self.is_disabled(el, e) != Some(true)
            }
            "textarea" => {
                e.attribute_ns(None, "readonly").is_none() && self.is_disabled(el, e) != Some(true)
            }
            _ => {
                // contenteditable (inherited unless "false").
                for anc in std::iter::once(el).chain(self.dom.ancestors(el)) {
                    if let Some(a) = self.element(anc)
                        && let Some(v) = a.attribute_ns(None, "contenteditable")
                    {
                        return !v.eq_ignore_ascii_case("false");
                    }
                }
                false
            }
        }
    }

    fn placeholder_shown(&self, el: NodeId, e: &ElementData) -> bool {
        if !is_html(e) || e.attribute_ns(None, "placeholder").is_none() {
            return false;
        }
        match &*e.local_name {
            "input" => e.attribute_ns(None, "value").is_none_or(str::is_empty),
            "textarea" => self
                .dom
                .children(el)
                .all(|c| self.dom.character_data(c).is_none_or(str::is_empty)),
            _ => false,
        }
    }

    /// The element's language (from `lang`/`xml:lang` on it or an ancestor).
    pub fn lang_of(&self, el: NodeId) -> &'a str {
        for anc in std::iter::once(el).chain(self.dom.ancestors(el)) {
            if let Some(a) = self.element(anc) {
                if let Some(v) = a.attribute_ns(Some(&Namespace::Xml), "lang") {
                    return v;
                }
                if is_html(a)
                    && let Some(v) = a.attribute_ns(None, "lang")
                {
                    return v;
                }
            }
        }
        ""
    }

    /// The element's directionality (from `dir` attributes; `auto` is treated as `ltr`).
    pub fn dir_of(&self, el: NodeId) -> Dir {
        for anc in std::iter::once(el).chain(self.dom.ancestors(el)) {
            if let Some(a) = self.element(anc)
                && let Some(v) = a.attribute_ns(None, "dir")
            {
                if v.eq_ignore_ascii_case("rtl") {
                    return Dir::Rtl;
                }
                if v.eq_ignore_ascii_case("ltr") || v.eq_ignore_ascii_case("auto") {
                    return Dir::Ltr;
                }
            }
        }
        Dir::Ltr
    }

    fn spend(&self, n: u64) -> bool {
        let left = self.has_budget.get();
        if left < n {
            self.has_budget.set(0);
            return false;
        }
        self.has_budget.set(left - n);
        true
    }

    fn matches_has(&self, rel: &RelativeSelector, el: NodeId) -> bool {
        let key = (rel as *const RelativeSelector as usize, el);
        if let Some(&r) = self.has_cache.borrow().get(&key) {
            return r;
        }
        let r = match &self.has_stats {
            None => self.compute_has(rel, el),
            Some(stats) => {
                let t = std::time::Instant::now();
                let r = self.compute_has(rel, el);
                let ns = t.elapsed().as_nanos() as u64;
                let mut stats = stats.borrow_mut();
                let entry = stats.entry(key.0).or_insert_with(|| {
                    let mut text = String::from(":has(");
                    text.push_str(&describe_relative(rel));
                    text.push(')');
                    (text, 0, 0)
                });
                entry.1 += 1;
                entry.2 += ns;
                r
            }
        };
        self.has_cache.borrow_mut().insert(key, r);
        r
    }

    fn compute_has(&self, rel: &RelativeSelector, el: NodeId) -> bool {
        let comps = &rel.selector.components;
        // Single compound (`:has(> img)`, `:has(img)`, `:has(+ p)`)?
        let compound_len = comps.len() - 2;
        let simple = !comps[..compound_len]
            .iter()
            .any(|c| matches!(c, Component::Combinator(_)));
        let compound = &comps[..compound_len];
        let matches_compound =
            |n: NodeId| compound.iter().all(|c| self.matches_simple(c, n, Some(el)));
        if simple {
            match rel.combinator {
                Combinator::Child => {
                    return self
                        .dom
                        .element_children(el)
                        .any(|c| self.spend(1) && matches_compound(c));
                }
                Combinator::NextSibling => {
                    return self.next_element_sibling(el).is_some_and(matches_compound);
                }
                Combinator::LaterSibling => {
                    let mut cur = self.next_element_sibling(el);
                    while let Some(s) = cur {
                        if !self.spend(1) {
                            return false;
                        }
                        if matches_compound(s) {
                            return true;
                        }
                        cur = self.next_element_sibling(s);
                    }
                    return false;
                }
                Combinator::Descendant => {
                    // Anchor-independent compound: memoize "subtree contains a match".
                    if !compound.iter().any(uses_anchor) {
                        return self.subtree_has(rel, compound, el);
                    }
                }
                Combinator::Slot => return false,
            }
        }
        // General case. The compound next to the anchor must match a child
        // (`>`) or a descendant (` `) of `el` for anything to match: check
        // that first (memoized per subtree), instead of matching the whole
        // selector at every descendant (`:has(> .host [role=dialog])` on
        // every ancestor of a change scanned the whole document).
        let leftmost_start = compound
            .iter()
            .rposition(|c| matches!(c, Component::Combinator(_)))
            .map_or(0, |i| i + 1);
        let leftmost = &compound[leftmost_start..];
        if !simple && !leftmost.iter().any(uses_anchor) {
            let possible = match rel.combinator {
                Combinator::Child => self
                    .dom
                    .element_children(el)
                    .any(|c| leftmost.iter().all(|s| self.matches_simple(s, c, Some(el)))),
                // Keyed apart from the relative selector's own memo (the
                // pointer is aligned, so `| 1` names no other selector).
                Combinator::Descendant => {
                    let id = (rel as *const RelativeSelector as usize) | 1;
                    self.subtree_has_compound(id, leftmost, el)
                }
                _ => true,
            };
            if !possible {
                return false;
            }
        }
        // Test every candidate in scope.
        let candidates: Box<dyn Iterator<Item = NodeId>> = match rel.combinator {
            Combinator::Descendant | Combinator::Child => {
                Box::new(self.dom.descendants(el).skip(1))
            }
            Combinator::Slot => return false,
            Combinator::NextSibling | Combinator::LaterSibling => {
                let mut sibs = Vec::new();
                let mut cur = self.next_element_sibling(el);
                while let Some(s) = cur {
                    sibs.push(s);
                    cur = self.next_element_sibling(s);
                }
                Box::new(sibs.into_iter().flat_map(move |s| self.dom.descendants(s)))
            }
        };
        for c in candidates {
            if !self.spend(1) {
                return false;
            }
            if self.dom.element(c).is_some()
                && self.matches_complex(comps, 0, c, Some(el), false) == MatchResult::Matched
            {
                return true;
            }
        }
        false
    }

    /// Whether any descendant of `el` matches `compound` (memoized bottom-up
    /// per node, so nested subjects share the work).
    fn subtree_has(&self, rel: &RelativeSelector, compound: &[Component], el: NodeId) -> bool {
        self.subtree_has_compound(rel as *const RelativeSelector as usize, compound, el)
    }

    /// [`Self::subtree_has`] with the memo named by `id`.
    fn subtree_has_compound(&self, id: usize, compound: &[Component], el: NodeId) -> bool {
        const UNKNOWN: u8 = 0;
        const NO: u8 = 1;
        const YES: u8 = 2;
        let ix = |n: NodeId| n.index() as usize;
        // Taken out of the map while in use: matching a compound can
        // evaluate other `:has()` selectors.
        let mut memo = self
            .has_subtree
            .borrow_mut()
            .remove(&id)
            .unwrap_or_default();
        let get = |memo: &Vec<u8>, n: NodeId| memo.get(ix(n)).copied().unwrap_or(UNKNOWN);
        let set = |memo: &mut Vec<u8>, n: NodeId, v: u8| {
            let i = ix(n);
            if memo.len() <= i {
                memo.resize(i + 1, UNKNOWN);
            }
            memo[i] = v;
        };
        let mut result = None;
        if get(&memo, el) == UNKNOWN {
            // Post-order over the subtree with an explicit stack.
            let mut stack: Vec<(NodeId, bool)> = vec![(el, false)];
            while let Some((n, children_done)) = stack.pop() {
                if get(&memo, n) != UNKNOWN {
                    continue;
                }
                if !children_done {
                    stack.push((n, true));
                    for c in self.dom.element_children(n) {
                        if get(&memo, c) == UNKNOWN {
                            stack.push((c, false));
                        }
                    }
                    continue;
                }
                if !self.spend(1) {
                    result = Some(false);
                    break;
                }
                let r = self.dom.element_children(n).any(|c| {
                    get(&memo, c) == YES || compound.iter().all(|s| self.matches_simple(s, c, None))
                });
                set(&mut memo, n, if r { YES } else { NO });
            }
        }
        let r = result.unwrap_or_else(|| get(&memo, el) == YES);
        self.has_subtree.borrow_mut().insert(id, memo);
        r
    }
}

/// `:has()` work while tracing: (argument text, computations, nanoseconds).
pub type HasStat = (String, u64, u64);

/// The text of a relative selector (for traces).
fn describe_relative(rel: &RelativeSelector) -> String {
    let has = Selector {
        components: vec![Component::Has(Box::new([rel.clone()]))],
        specificity: 0,
        pseudo_element: None,
    };
    let text = has.describe();
    text.strip_prefix(":has(")
        .and_then(|t| t.strip_suffix(')'))
        .unwrap_or(&text)
        .to_owned()
}

fn uses_anchor(c: &Component) -> bool {
    match c {
        Component::RelativeAnchor => true,
        Component::Is(l) | Component::Where(l) | Component::Not(l) => {
            l.iter().any(|s| s.components.iter().any(uses_anchor))
        }
        Component::Nth(n) => {
            n.of.as_deref()
                .is_some_and(|l| l.iter().any(|s| s.components.iter().any(uses_anchor)))
        }
        _ => false,
    }
}

fn is_form_input(e: &ElementData) -> bool {
    is_html(e) && matches!(&*e.local_name, "input" | "select" | "textarea")
}

fn heading_level(name: &str) -> Option<i32> {
    match name {
        "h1" => Some(1),
        "h2" => Some(2),
        "h3" => Some(3),
        "h4" => Some(4),
        "h5" => Some(5),
        "h6" => Some(6),
        _ => None,
    }
}

/// `:lang()` matching (extended filtering, simplified): `en` matches `en`
/// and `en-US`; `*` matches any non-empty language; `*-CH` matches any
/// language with that subtag.
fn lang_matches(lang: &str, range: &str) -> bool {
    if range == "*" {
        return !lang.is_empty();
    }
    if let Some(sub) = range.strip_prefix("*-") {
        return lang.split('-').skip(1).any(|s| s.eq_ignore_ascii_case(sub));
    }
    if range.is_empty() {
        return lang.is_empty();
    }
    lang.len() >= range.len()
        && lang.is_char_boundary(range.len())
        && lang[..range.len()].eq_ignore_ascii_case(range)
        && (lang.len() == range.len() || lang.as_bytes()[range.len()] == b'-')
}

/// The elements a walk of [`MatchingContext::walk`] visited (the first
/// few: deeper ones are not kept).
struct Visited {
    nodes: [NodeId; 16],
    len: usize,
}

impl Default for Visited {
    fn default() -> Self {
        Visited {
            nodes: [NodeId::from_bits(0); 16],
            len: 0,
        }
    }
}

/// Whether the selector's ancestor compounds (after its first child or
/// descendant combinator) hold something the ancestor filter cannot
/// decide — attributes, pseudo-classes, `:is()` — so that each candidate
/// walks to a matching ancestor or the root: such selectors are matched
/// with [`MatchingContext::matches_memo`].
pub(crate) fn ancestor_memo(selector: &Selector) -> bool {
    let c = &selector.components;
    let Some(first) = c.iter().position(|x| {
        matches!(
            x,
            Component::Combinator(Combinator::Child | Combinator::Descendant)
        )
    }) else {
        return false;
    };
    c[first + 1..].iter().any(|x| {
        !matches!(
            x,
            Component::Combinator(_)
                | Component::LocalName { .. }
                | Component::Namespace(_)
                | Component::Id(_)
                | Component::Class(..)
                | Component::Always
                | Component::Never
        )
    })
}

/// Whether the `hits`-th hit of the ancestor memo is checked against a
/// walk: every one in tests, one in 64 with `RUSTOMIUM_VERIFY_STYLE`.
fn ancestor_memo_checked(hits: u32) -> bool {
    static ON: std::sync::LazyLock<bool> =
        std::sync::LazyLock::new(|| std::env::var_os("RUSTOMIUM_VERIFY_STYLE").is_some());
    cfg!(test) || (*ON && hits.is_multiple_of(64))
}

fn describe_components_of(comps: &[Component]) -> String {
    Selector {
        components: comps.to_vec(),
        specificity: 0,
        pseudo_element: None,
    }
    .describe()
}

/// A counting Bloom filter of the current element's ancestors' tag names,
/// IDs and classes, used to reject descendant selectors quickly.
#[derive(Debug, Clone)]
pub struct AncestorFilter {
    counts: Vec<u8>,
    /// The hashes added by each push, in order, and where each push's
    /// start (pushes and pops nest): a pop takes them off without hashing
    /// the element again.
    pushed: Vec<u32>,
    marks: Vec<u32>,
}

const FILTER_BITS: usize = 4096;

/// Hashes a selector key (case-folded) for the [`AncestorFilter`].
pub fn filter_hash(kind: u8, s: &str) -> u32 {
    filter_hash_bytes(kind, s.as_bytes())
}

/// [`filter_hash`] of bytes.
fn filter_hash_bytes(kind: u8, s: &[u8]) -> u32 {
    // FNV-1a over a kind byte and the ASCII-lowercased string.
    let mut h: u32 = 0x811c_9dc5;
    for b in std::iter::once(kind).chain(s.iter().map(|b| b.to_ascii_lowercase())) {
        h ^= u32::from(b);
        h = h.wrapping_mul(0x0100_0193);
    }
    h
}

impl Default for AncestorFilter {
    fn default() -> Self {
        Self::new()
    }
}

impl AncestorFilter {
    /// An empty filter.
    pub fn new() -> Self {
        AncestorFilter {
            counts: vec![0; FILTER_BITS],
            pushed: Vec::new(),
            marks: Vec::new(),
        }
    }

    fn slots(h: u32) -> [usize; 2] {
        [
            (h as usize) & (FILTER_BITS - 1),
            ((h >> 16) as usize) & (FILTER_BITS - 1),
        ]
    }

    fn element_hashes(e: &ElementData, mut out: impl FnMut(u32)) {
        out(filter_hash(b't', &e.local_name));
        if let Some(id) = e.attribute_ns(None, "id") {
            out(filter_hash(b'#', id));
        }
        if e.class_word() != 0
            && let Some(class) = e.attribute_ns(None, "class")
        {
            // (By bytes: the separators are ASCII.)
            for c in class
                .as_bytes()
                .split(u8::is_ascii_whitespace)
                .filter(|c| !c.is_empty())
            {
                out(filter_hash_bytes(b'.', c));
            }
        }
        // Attribute names: ancestor compounds such as UA's
        // `table[rules=none i] > tbody > tr > td` are rejected without
        // walking up when no ancestor has the attribute.
        for a in &e.attributes {
            out(filter_hash(b'[', &a.local_name));
        }
    }

    /// Adds an element (when descending into its children).
    pub fn push(&mut self, e: &ElementData) {
        rustomium_base::stats::count("filter.push");
        let counts = &mut self.counts;
        let pushed = &mut self.pushed;
        self.marks.push(pushed.len() as u32);
        Self::element_hashes(e, |h| {
            pushed.push(h);
            for s in Self::slots(h) {
                counts[s] = counts[s].saturating_add(1);
            }
        });
    }

    /// Removes the element pushed last (`e`).
    pub fn pop(&mut self, e: &ElementData) {
        let counts = &mut self.counts;
        let mut remove = |h: u32| {
            for s in Self::slots(h) {
                // Saturated counters stay (never cause false negatives).
                if counts[s] != u8::MAX {
                    counts[s] = counts[s].saturating_sub(1);
                }
            }
        };
        match self.marks.pop() {
            Some(m) => {
                let from = m as usize;
                #[cfg(debug_assertions)]
                {
                    let mut again = Vec::new();
                    Self::element_hashes(e, |h| again.push(h));
                    debug_assert_eq!(again, self.pushed[from..], "pops must undo the last push");
                }
                for h in self.pushed.drain(from..) {
                    remove(h);
                }
            }
            None => Self::element_hashes(e, remove),
        }
    }

    /// The counters (for checks that pushes and pops balance).
    #[cfg(debug_assertions)]
    pub(crate) fn counts(&self) -> &[u8] {
        &self.counts
    }

    /// Whether `h` may be present.
    pub fn may_contain(&self, h: u32) -> bool {
        Self::slots(h).iter().all(|&s| self.counts[s] > 0)
    }
}

/// Hashes of simple selectors that must match some ancestor for `selector`
/// to match (taken from compounds reached through descendant/child
/// combinators only), at most four.
pub fn ancestor_hashes(selector: &Selector) -> Vec<u32> {
    let mut out = Vec::new();
    let mut in_ancestor = false;
    let mut skip_compound = false;
    for c in &selector.components {
        match c {
            Component::Combinator(
                Combinator::Descendant | Combinator::Child | Combinator::Slot,
            ) => {
                in_ancestor = true;
                skip_compound = false;
            }
            Component::Combinator(_) => {
                // Sibling compounds aren't ancestors; but compounds further left
                // through descendant/child combinators still are ancestors of
                // the sibling, hence of the element.
                skip_compound = true;
            }
            _ if !in_ancestor || skip_compound => {}
            Component::LocalName { lower, .. } => out.push(filter_hash(b't', lower)),
            Component::Id(id) => out.push(filter_hash(b'#', id)),
            Component::Class(class, _) => out.push(filter_hash(b'.', class)),
            // Any namespace: the name alone (the hash ignores ASCII case,
            // so HTML and other elements agree).
            Component::Attribute(a) => out.push(filter_hash(b'[', &a.lower_name)),
            _ => {}
        }
        if out.len() >= 4 {
            break;
        }
    }
    out
}

#[cfg(test)]
mod class_list_tests {
    use super::class_list_contains;

    #[test]
    fn tokens_of_a_class_list() {
        let has = |list: &str, want: &str, quirks| {
            class_list_contains(list.as_bytes(), want.as_bytes(), quirks)
        };
        assert!(has("a", "a", false));
        assert!(has("  b\ta\n", "a", false));
        assert!(has("x\x0Cy\rz", "y", false));
        assert!(!has("ab", "a", false));
        assert!(!has("ba b", "a", false));
        assert!(!has("", "a", false));
        assert!(!has("a", "", false));
        assert!(!has("A", "a", false));
        assert!(has("A", "a", true));
        assert!(has("é x", "é", false));
        // (Non-ASCII whitespace separates nothing.)
        assert!(!has("a\u{a0}b", "a", false));
        assert!(!has("É", "é", true));
    }
}
