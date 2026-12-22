//! CSS counters (CSS Lists 3 §4), resolved before the boxes are built.
//!
//! When a document uses counters (`counter-reset`, `counter-increment`,
//! `counter-set` beyond the UA style sheet's, `counter()` / `counters()`
//! in `content`), one walk of the flat tree in box order instantiates,
//! increments, sets and reads them: the `list-item` counter of every list
//! item (the HTML attributes `start`, `reversed` and `value` acting as
//! `counter-reset` / `counter-set`, list items incrementing it
//! implicitly) and the text of `content` with counters. The initial value
//! of a reversed counter without one depends on what follows it, so the
//! walk is done twice then (the first one records the increments).
//!
//! Without counters the builder numbers list items itself. With them, a
//! partial build (see the `partial` module) keeps the values when no change
//! can have changed one ([`styles_differ`], [`changes_matter`]); else the
//! walk is done again, a value depending on everything before the element in
//! tree order, and the elements whose values differ are built.

use std::collections::HashMap;
use std::sync::{Arc, LazyLock};

use rustomium_dom::{Dom, DomChange, NodeData, NodeId, NodeMap, NodeSet};
use rustomium_style::computed::{
    ComputedValues, Content, ContentItem, Display, ElementStyles, StyleLookup,
};
use rustomium_style::counters::{CounterEntry, CounterProperty, Counters, mentions};

use crate::box_tree::counter_text;

/// Slots of an element's counter results.
pub(crate) const BEFORE: u8 = 1;
pub(crate) const AFTER: u8 = 2;
pub(crate) const MARKER: u8 = 3;

/// The counter values of a document's elements, for the builder.
#[derive(Debug, Default, PartialEq)]
pub(crate) struct CounterValues {
    /// The text of `content` with counters, by element and slot
    /// ([`BEFORE`], [`AFTER`], [`MARKER`]).
    content: NodeMap<[Option<String>; 3]>,
    /// The `list-item` counter of each list item.
    list_item: NodeMap<i64>,
}

impl CounterValues {
    /// The resolved `content` text of `node`'s pseudo-element `slot`.
    pub(crate) fn content(&self, node: NodeId, slot: u8) -> Option<&str> {
        self.content.get(&node)?[usize::from(slot) - 1].as_deref()
    }

    /// The `list-item` counter value of list item `node`.
    pub(crate) fn list_item(&self, node: NodeId) -> Option<i64> {
        self.list_item.get(&node).copied()
    }

    /// The elements with other values in `old`. List items whose ordinal
    /// alone differs only count if `shows_ordinal`.
    pub(crate) fn differences(
        &self,
        old: &CounterValues,
        shows_ordinal: impl Fn(NodeId) -> bool,
    ) -> NodeSet {
        fn differing<'a, V: PartialEq>(
            a: &'a NodeMap<V>,
            b: &'a NodeMap<V>,
        ) -> impl Iterator<Item = NodeId> + 'a {
            a.iter()
                .filter(|(n, v)| b.get(n) != Some(v))
                .map(|(&n, _)| n)
                .chain(b.keys().filter(|n| !a.contains_key(n)).copied())
        }
        differing(&self.list_item, &old.list_item)
            .filter(|&n| shows_ordinal(n))
            .chain(differing(&self.content, &old.content))
            .collect()
    }
}

/// Whether an element with styles `new` instead of `old` may change the
/// counters of the document.
pub(crate) fn styles_differ(old: Option<&ElementStyles>, new: Option<&ElementStyles>) -> bool {
    fn one(a: &ComputedValues, b: &ComputedValues) -> bool {
        a.display != b.display
            || a.counter_reset != b.counter_reset
            || a.counter_increment != b.counter_increment
            || a.counter_set != b.counter_set
            || a.container.ty != b.container.ty
            || a.contain != b.contain
            || a.content_visibility != b.content_visibility
            || a.content != b.content
                && (content_uses_counters(&a.content)
                    || content_uses_counters(&b.content)
                    // (A pseudo-element without content does not count.)
                    || !matches!((&a.content, &b.content), (Content::Items(_), Content::Items(_))))
    }
    let pseudo = |a: &Option<Arc<ComputedValues>>, b: &Option<Arc<ComputedValues>>| match (a, b) {
        (None, None) => false,
        (Some(a), Some(b)) => !Arc::ptr_eq(a, b) && one(a, b),
        (Some(s), None) | (None, Some(s)) => style_uses_counters(s),
    };
    match (old, new) {
        (None, None) => false,
        (Some(a), Some(b)) => {
            !Arc::ptr_eq(&a.primary, &b.primary) && one(&a.primary, &b.primary)
                || pseudo(&a.before, &b.before)
                || pseudo(&a.after, &b.after)
                || pseudo(&a.marker, &b.marker)
        }
        _ => true,
    }
}

/// Whether the DOM changes `changes` may change the counters of the
/// document: list attributes, and elements that take part coming or going
/// (with shadow trees, whatever may move a slotted one). `was` gives the
/// styles an element had when the counters were computed.
pub(crate) fn changes_matter<'a>(
    dom: &Dom,
    styles: &'a dyn StyleLookup,
    was: impl Fn(NodeId) -> Option<&'a ElementStyles>,
    changes: &[(u64, DomChange)],
) -> bool {
    let list = |n: NodeId| {
        ["ol", "ul", "menu", "li"]
            .iter()
            .any(|t| dom.is_html_element(n, t))
    };
    let takes_part = |n: NodeId, es: Option<&ElementStyles>| {
        es.is_some_and(|es| {
            list(n)
                || matches!(
                    es.primary.display,
                    Display::Normal {
                        list_item: true,
                        ..
                    }
                )
                || uses_counters(dom, n, es)
        })
    };
    let shadows = dom.has_shadow_roots();
    let mut previous_children = None;
    for &(_, change) in changes {
        let children = previous_children.take();
        let matters = match change {
            DomChange::Data(n) => {
                dom.contains(n) && dom.element(n).is_some() && (shadows || list(n))
            }
            // Logged before `Inserted` and `Removed`, which are judged.
            DomChange::Children(p) => {
                previous_children = Some(p);
                false
            }
            DomChange::Inserted(n) => {
                dom.contains(n)
                    && dom.element(n).is_some()
                    && (shadows
                        || std::iter::once(n)
                            .chain(dom.descendants(n))
                            .any(|d| takes_part(d, styles.element_styles(d))))
            }
            // (What was taken out of the removed subtree since has a change
            // of its own.)
            DomChange::Removed { node, .. } => {
                !dom.contains(node)
                    || dom.element(node).is_some()
                        && (shadows
                            || std::iter::once(node)
                                .chain(dom.descendants(node))
                                .any(|d| takes_part(d, was(d))))
            }
        };
        let explained = matches!(change, DomChange::Inserted(_) | DomChange::Removed { .. });
        if matters || children.is_some() && !explained {
            return true;
        }
    }
    previous_children.is_some()
}

fn content_uses_counters(content: &Content) -> bool {
    match content {
        Content::Items(items) => items
            .iter()
            .any(|i| matches!(i, ContentItem::Counter(..) | ContentItem::Counters(..))),
        _ => false,
    }
}

fn style_uses_counters(s: &ComputedValues) -> bool {
    s.counter_reset.is_some()
        || s.counter_increment.is_some()
        || s.counter_set.is_some()
        || content_uses_counters(&s.content)
}

/// Whether `list` is exactly `name value` (`None`: without an integer).
fn is_only(list: &Counters, name: &str, value: Option<i32>) -> bool {
    list.as_deref()
        .is_some_and(|l| matches!(l, [e] if &*e.name == name && e.value == value && !e.reversed))
}

/// Whether element `node` (with styles `es`) uses counters: then box
/// construction needs [`compute`]. The UA style sheet's `list-item`
/// reset on lists and the `list-item 0` increment of `<summary>` do not
/// count: the builder numbers list items the same way without them (and
/// keeps partial builds possible).
pub(crate) fn uses_counters(dom: &Dom, node: NodeId, es: &ElementStyles) -> bool {
    let p = &es.primary;
    let ua_reset = ["ol", "ul", "menu", "dir"]
        .iter()
        .any(|n| dom.is_html_element(node, n))
        && is_only(&p.counter_reset, "list-item", None);
    let ua_increment =
        dom.is_html_element(node, "summary") && is_only(&p.counter_increment, "list-item", Some(0));
    (p.counter_reset.is_some() && !ua_reset)
        || (p.counter_increment.is_some() && !ua_increment)
        || p.counter_set.is_some()
        || content_uses_counters(&p.content)
        || [&es.before, &es.after, &es.marker]
            .into_iter()
            .flatten()
            .any(|s| style_uses_counters(s))
}

#[derive(Debug, Clone)]
struct Counter {
    name: Arc<str>,
    /// The parent of the originating element (or the originating element
    /// of a pseudo-element's counter): the counter goes out of scope when
    /// this node's subtree ends.
    scope: NodeId,
    /// The element that instantiated it.
    origin: NodeId,
    value: i64,
    reversed: bool,
    /// Instantiation order (the same in both walks).
    id: usize,
}

/// What an element did to a reversed counter without an initial value:
/// its increment and the value it set.
type Event = (i64, Option<i64>);

#[derive(Default)]
struct Walk {
    stack: Vec<Counter>,
    next_id: usize,
    /// Initial values of reversed counters (second walk), by id.
    initial: HashMap<usize, i64>,
    /// Reversed counters without an initial value and what the elements
    /// in their scope did (first walk), by id.
    events: HashMap<usize, Vec<Event>>,
    out: CounterValues,
    used: bool,
    /// The element (or pseudo-element's element) being processed, and
    /// for an element its parent: an increment or set of a child is
    /// counted for the initial value of the reversed counter its parent
    /// instantiated, as browsers do, even when it changes a counter a
    /// previous sibling instantiated.
    origin: Option<NodeId>,
    parent: Option<NodeId>,
    /// The innermost element with style containment being walked, and the stack length when it
    /// was entered: `counter-increment` and `counter-set` inside it do not
    /// change counters from outside but a new counter that ends with its
    /// subtree (CSS Containment 2 §3.3).
    contained: Option<(usize, NodeId)>,
}

/// Clamps to the 32-bit range browsers use for counter values.
fn clamp(v: i64) -> i64 {
    v.clamp(i64::from(i32::MIN), i64::from(i32::MAX))
}

impl Walk {
    fn innermost(&self, name: &str) -> Option<usize> {
        self.stack.iter().rposition(|c| &*c.name == name)
    }

    /// Instantiates counter `name` for an element whose counters are in
    /// scope until `scope` ends: a counter of a previous sibling (or of
    /// the same element) is replaced.
    fn instantiate(&mut self, name: &Arc<str>, scope: NodeId, reversed: bool, value: Option<i64>) {
        if let Some(i) = self.innermost(name)
            && self.stack[i].scope == scope
        {
            self.stack.remove(i);
        }
        let id = self.next_id;
        self.next_id += 1;
        let value = match value {
            Some(v) => v,
            None if reversed => {
                self.events.insert(id, Vec::new());
                self.initial.get(&id).copied().unwrap_or(0)
            }
            None => 0,
        };
        self.stack.push(Counter {
            name: name.clone(),
            scope,
            origin: self.origin.unwrap_or(scope),
            value: clamp(value),
            reversed,
            id,
        });
    }

    /// The counter whose initial value a change of `self.stack[i]` counts
    /// for: the parent's reversed counter of that name without an initial
    /// value (see [`Walk::origin`]), or that one.
    fn credit(&self, i: usize) -> usize {
        let c = &self.stack[i];
        self.parent
            .and_then(|p| {
                self.stack
                    .iter()
                    .rev()
                    .find(|o| o.origin == p && o.name == c.name)
            })
            .filter(|o| self.events.contains_key(&o.id))
            .map_or(c.id, |o| o.id)
    }

    /// The counter `name` that `counter-increment` or `counter-set`
    /// changes: the innermost one, or a new one at 0 when there is none or
    /// when it is outside the innermost style containment boundary.
    fn changed(&mut self, name: &Arc<str>, scope: NodeId) -> usize {
        match (self.innermost(name), self.contained) {
            (Some(i), Some((boundary, _))) if i >= boundary => i,
            (Some(i), None) => i,
            (_, Some((_, container))) => {
                self.instantiate(name, container, false, None);
                self.stack.len() - 1
            }
            (None, None) => {
                self.instantiate(name, scope, false, None);
                self.stack.len() - 1
            }
        }
    }

    /// The innermost counter `name`, instantiated with 0 when there is
    /// none.
    fn get_or_instantiate(&mut self, name: &Arc<str>, scope: NodeId) -> usize {
        match self.innermost(name) {
            Some(i) => i,
            None => {
                self.instantiate(name, scope, false, None);
                self.stack.len() - 1
            }
        }
    }

    /// Applies the `counter-*` values of one element or pseudo-element
    /// (`scope`: see [`Counter::scope`]); `html`: the counter operations
    /// HTML attributes imply (a `list-item` reset and set), `list_item`:
    /// whether it is a list item (implicitly incrementing `list-item`).
    fn apply(
        &mut self,
        style: &ComputedValues,
        scope: NodeId,
        html_reset: Option<(bool, Option<i64>)>,
        html_set: Option<i64>,
        list_item: bool,
    ) {
        if html_reset.is_none()
            && html_set.is_none()
            && !list_item
            && style.counter_reset.is_none()
            && style.counter_increment.is_none()
            && style.counter_set.is_none()
        {
            return;
        }
        static LIST_ITEM: LazyLock<Arc<str>> = LazyLock::new(|| Arc::from("list-item"));
        let list_item_name: Arc<str> = LIST_ITEM.clone();
        // The HTML attributes (`start`, `reversed`) are presentational
        // hints: they win over the UA style sheet's plain `list-item`
        // reset, not over an author's `list-item` with a value.
        let bare_list_item =
            |e: &CounterEntry| &*e.name == "list-item" && e.value.is_none() && !e.reversed;
        let html_reset = html_reset.filter(|_| {
            style.counter_reset.as_ref().is_none_or(|l| {
                l.iter()
                    .rev()
                    .find(|e| &*e.name == "list-item")
                    .is_none_or(bare_list_item)
            })
        });
        // Reset: only the last of a name counts.
        if let Some(list) = &style.counter_reset {
            for (i, e) in list.iter().enumerate() {
                if list[i + 1..].iter().any(|o| o.name == e.name)
                    || (html_reset.is_some() && &*e.name == "list-item")
                {
                    continue;
                }
                let value = match e.value {
                    Some(v) => Some(i64::from(v)),
                    None if e.reversed => None,
                    None => Some(0),
                };
                self.instantiate(&e.name, scope, e.reversed, value);
            }
        }
        if let Some((reversed, value)) = html_reset {
            self.instantiate(&list_item_name, scope, reversed, value);
        }
        // What this element does to each counter, for reversed ones.
        let mut touched: Vec<(usize, i64, Option<i64>)> = Vec::new();
        let note = |touched: &mut Vec<(usize, i64, Option<i64>)>,
                    id: usize,
                    inc: i64,
                    set: Option<i64>| {
            match touched.iter_mut().find(|t| t.0 == id) {
                Some(t) => {
                    t.1 += inc;
                    if set.is_some() {
                        t.2 = set;
                    }
                }
                None => touched.push((id, inc, set)),
            }
        };
        let mut increments: Vec<(Arc<str>, i64)> = style
            .counter_increment
            .iter()
            .flat_map(|l| l.iter())
            .map(|e| {
                (
                    e.name.clone(),
                    i64::from(
                        e.value
                            .unwrap_or(CounterProperty::Increment.default_value()),
                    ),
                )
            })
            .collect();
        if list_item && !mentions(&style.counter_increment, "list-item") {
            let reversed = self
                .innermost("list-item")
                .is_some_and(|i| self.stack[i].reversed);
            increments.push((list_item_name.clone(), if reversed { -1 } else { 1 }));
        }
        for (name, by) in increments {
            let i = self.changed(&name, scope);
            let c = &mut self.stack[i];
            c.value = clamp(c.value.saturating_add(by));
            let id = self.credit(i);
            note(&mut touched, id, by, None);
        }
        let mut sets: Vec<(Arc<str>, i64)> = style
            .counter_set
            .iter()
            .flat_map(|l| l.iter())
            .map(|e| (e.name.clone(), i64::from(e.value.unwrap_or(0))))
            .collect();
        if let Some(v) = html_set
            && !mentions(&style.counter_set, "list-item")
        {
            sets.push((list_item_name, v));
        }
        for (name, v) in sets {
            let i = self.changed(&name, scope);
            self.stack[i].value = clamp(v);
            let id = self.credit(i);
            note(&mut touched, id, 0, Some(v));
        }
        for (id, inc, set) in touched {
            if let Some(events) = self.events.get_mut(&id) {
                events.push((inc, set));
            }
        }
    }

    /// The text of `content` with its counters read.
    fn content_text(&mut self, content: &Content, scope: NodeId) -> String {
        let Content::Items(items) = content else {
            return String::new();
        };
        let mut s = String::new();
        for item in items.iter() {
            match item {
                ContentItem::String(t) | ContentItem::Attr(t) => s.push_str(t),
                ContentItem::OpenQuote => s.push('\u{201C}'),
                ContentItem::CloseQuote => s.push('\u{201D}'),
                ContentItem::Counter(name, style) => {
                    let i = self.get_or_instantiate(name, scope);
                    s.push_str(&counter_text(style, self.stack[i].value));
                }
                ContentItem::Counters(name, sep, style) => {
                    self.get_or_instantiate(name, scope);
                    let values: Vec<String> = self
                        .stack
                        .iter()
                        .filter(|c| c.name == *name)
                        .map(|c| counter_text(style, c.value))
                        .collect();
                    s.push_str(&values.join(sep));
                }
            }
        }
        s
    }

    /// A pseudo-element of `node`: its counters, then its content.
    fn pseudo(&mut self, node: NodeId, slot: u8, style: &ComputedValues) {
        if matches!(style.display, Display::None)
            || matches!(style.content, Content::None)
            || (slot != MARKER && matches!(style.content, Content::Normal))
        {
            return;
        }
        if style_uses_counters(style) {
            self.used = true;
        }
        self.origin = Some(node);
        self.parent = None;
        self.apply(style, node, None, None, false);
        if content_uses_counters(&style.content) {
            let text = self.content_text(&style.content, node);
            self.out.content.entry(node).or_default()[usize::from(slot) - 1] = Some(text);
        }
    }

    /// Element `node`, whose counters stay in scope until `scope` (its
    /// parent, or the parent's scope for a `display: contents` parent)
    /// ends.
    fn element(
        &mut self,
        dom: &Dom,
        styles: &dyn StyleLookup,
        node: NodeId,
        scope: NodeId,
        depth: usize,
    ) {
        let Some(es) = styles.element_styles(node) else {
            return;
        };
        let style = &es.primary;
        if matches!(style.display, Display::None) || depth > crate::box_tree::MAX_DEPTH {
            return;
        }
        if uses_counters(dom, node, es) {
            self.used = true;
        }
        let html_reset = if dom.is_html_element(node, "ol") {
            let start = dom
                .get_attribute(node, "start")
                .and_then(|v| v.trim().parse::<i64>().ok());
            if dom.has_attribute(node, "reversed") {
                Some((true, start.map(|s| s.saturating_add(1))))
            } else {
                Some((false, Some(start.unwrap_or(1).saturating_sub(1))))
            }
        } else if dom.is_html_element(node, "ul") || dom.is_html_element(node, "menu") {
            Some((false, Some(0)))
        } else {
            None
        };
        let list_item = matches!(
            style.display,
            Display::Normal {
                list_item: true,
                ..
            }
        );
        let html_set = if list_item && dom.is_html_element(node, "li") {
            dom.get_attribute(node, "value")
                .and_then(|v| v.trim().parse::<i64>().ok())
        } else {
            None
        };
        let outer_containment = self.contained;
        // (Size and inline-size containers, `contain: style` and the
        // style containment `content-visibility: auto | hidden` implies;
        // the latter two only for an element with a box, csswg-drafts
        // #7392.)
        let boxed = !matches!(style.display, Display::Contents | Display::None);
        if style.container.ty != rustomium_style::container::ContainerType::Normal
            || (boxed
                && (style.contain.has(rustomium_style::ui::Contain::STYLE)
                    || style.content_visibility != rustomium_style::ui::ContentVisibility::Visible))
        {
            self.contained = Some((self.stack.len(), node));
        }
        self.origin = Some(node);
        self.parent = dom.parent(node);
        self.apply(style, scope, html_reset, html_set, list_item);
        if list_item {
            if let Some(i) = self.innermost("list-item") {
                self.out.list_item.insert(node, self.stack[i].value);
            }
            if let Some(marker) = &es.marker {
                self.pseudo(node, MARKER, marker);
            }
        }
        if let Some(before) = &es.before {
            self.pseudo(node, BEFORE, before);
        }
        for c in dom.flat_children(node) {
            if matches!(dom.data(c), NodeData::Element(_)) {
                let child_scope = if matches!(style.display, Display::Contents) {
                    scope
                } else {
                    node
                };
                self.element(dom, styles, c, child_scope, depth + 1);
            }
        }
        if let Some(after) = &es.after {
            self.pseudo(node, AFTER, after);
        }
        // The counters of the children (and pseudo-elements) end here.
        self.stack.retain(|c| c.scope != node);
        self.contained = outer_containment;
    }
}

/// Resolves the counters of the document whose root element is `root`;
/// `None` when it uses none.
pub(crate) fn compute(
    dom: &Dom,
    root: Option<NodeId>,
    styles: &dyn StyleLookup,
) -> Option<CounterValues> {
    let root = root?;
    let mut walk = Walk::default();
    walk.element(dom, styles, root, root, 0);
    if !walk.used {
        return None;
    }
    if !walk.events.is_empty() {
        // Initial values of reversed counters (CSS Lists 3 §4.4.2).
        let initial: HashMap<usize, i64> = walk
            .events
            .iter()
            .map(|(&id, events)| {
                let mut num: i64 = 0;
                let mut last_nonzero: i64 = 0;
                for &(inc, set) in events {
                    let neg = -inc;
                    if neg != 0 {
                        last_nonzero = neg;
                    }
                    if let Some(v) = set {
                        num = num.saturating_add(v);
                        break;
                    }
                    num = num.saturating_add(neg);
                }
                (id, num.saturating_add(last_nonzero))
            })
            .collect();
        walk = Walk {
            initial,
            ..Walk::default()
        };
        walk.element(dom, styles, root, root, 0);
    }
    Some(walk.out)
}
