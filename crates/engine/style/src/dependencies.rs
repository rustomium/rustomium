//! What selectors read of the elements other than the one they style, for
//! restyling less after an element's own changes.
//!
//! In `.menu.open .item` the compound `.menu.open` is a *reference* to an
//! ancestor of the styled element: changing the `open` class of an element
//! can change what its descendants match. Changing its `style` attribute,
//! or a class no reference mentions, cannot: the element is restyled
//! alone, and its descendants only if its values (which they inherit)
//! changed. The same goes for references to earlier siblings (`.a + .b`,
//! `.a ~ .b`) and the siblings after an element.
//!
//! [`Dependencies`] collects, from every selector of the rule maps, what
//! classes, IDs and attributes cannot describe in the references, by
//! direction: state pseudo-classes such as `:checked`, positional ones,
//! `:has()`, focus and hover. What a change of a class, ID or attribute
//! reaches is in [`crate::invalidation`].

use std::hash::{Hash, Hasher};

use rustomium_dom::{ElementData, Namespace};

use crate::fxhash::{FxHashSet, FxHasher};
use crate::selectors::{Combinator, Component, NthKind, Selector};

/// What one direction of references reads besides classes, IDs and
/// attributes.
#[derive(Debug, Default, Clone, PartialEq)]
pub(crate) struct RefTokens {
    /// State pseudo-classes (`:checked`, `:disabled`, `:open`, …) in the
    /// references: form controls and the like change without attributes.
    pub(crate) state: bool,
    /// Positions counted from the first sibling in the references, other
    /// than the edges below (`:nth-child(2n)`, `:nth-of-type(3)`): an
    /// insertion changes them for the siblings after it.
    pub(crate) forward: bool,
    /// Positions counted from the last sibling (`:nth-last-child(2)`,
    /// `:last-of-type`): an insertion changes them for those before it.
    pub(crate) backward: bool,
    /// `:empty` in the references.
    pub(crate) empty: bool,
    /// `:first-child`, `:last-child`, `:only-child` in the references: an
    /// insertion or removal changes them for the children at the edges
    /// and next to it only.
    pub(crate) edges: bool,
    /// `:has()` in the references.
    pub(crate) has: bool,
    /// What the reference compounds reading positions require of their
    /// element (`.item:not(:first-child) .x`: class `item`): only siblings
    /// with one of these can be referenced by position.
    positioned: Keys,
}

/// The most selective simple selectors of some compounds (lowercase).
#[derive(Debug, Default, Clone, PartialEq)]
struct Keys {
    /// A compound without an ID, class or type selector.
    any: bool,
    classes: FxHashSet<Box<str>>,
    ids: FxHashSet<Box<str>>,
    tags: FxHashSet<Box<str>>,
}

/// The most selective simple selector of a compound.
#[derive(Debug, Clone, PartialEq)]
enum Key {
    Id(Box<str>),
    Class(Box<str>),
    Tag(Box<str>),
}

impl Key {
    fn of(compound: &[Component]) -> Option<Key> {
        let mut best: Option<Key> = None;
        for c in compound {
            let k = match c {
                Component::Id(s) => Key::Id(s.to_ascii_lowercase().into()),
                Component::Class(s) => Key::Class(s.to_ascii_lowercase().into()),
                Component::LocalName { lower, .. } => Key::Tag(lower.clone()),
                _ => continue,
            };
            let rank = |k: &Key| match k {
                Key::Id(_) => 0,
                Key::Class(_) => 1,
                Key::Tag(_) => 2,
            };
            if best.as_ref().is_none_or(|b| rank(&k) < rank(b)) {
                best = Some(k);
            }
        }
        best
    }
}

impl Keys {
    fn union(&mut self, o: &Keys) {
        self.any |= o.any;
        self.classes.extend(o.classes.iter().cloned());
        self.ids.extend(o.ids.iter().cloned());
        self.tags.extend(o.tags.iter().cloned());
    }

    fn add(&mut self, key: Option<&Key>) {
        match key {
            None => self.any = true,
            Some(Key::Id(s)) => {
                self.ids.insert(s.clone());
            }
            Some(Key::Class(s)) => {
                self.classes.insert(s.clone());
            }
            Some(Key::Tag(s)) => {
                self.tags.insert(s.clone());
            }
        }
    }

    /// Whether `e` may match one of the compounds (ASCII case-insensitive,
    /// which only widens it).
    fn may_match(&self, e: &ElementData) -> bool {
        if self.any || self.tags.contains(&*lower(&e.local_name)) {
            return true;
        }
        if !self.ids.is_empty()
            && e.attribute_ns(None, "id")
                .is_some_and(|v| self.ids.contains(&*lower(v)))
        {
            return true;
        }
        !self.classes.is_empty()
            && e.attribute_ns(None, "class").is_some_and(|v| {
                v.split_ascii_whitespace()
                    .any(|c| self.classes.contains(&*lower(c)))
            })
    }

    fn stamp(&self, h: &mut FxHasher) {
        self.any.hash(h);
        for set in [&self.classes, &self.ids, &self.tags] {
            let mut v: Vec<&str> = set.iter().map(|s| &**s).collect();
            v.sort_unstable();
            v.hash(h);
        }
    }
}

impl RefTokens {
    fn union(&mut self, o: &RefTokens) {
        self.state |= o.state;
        self.forward |= o.forward;
        self.backward |= o.backward;
        self.empty |= o.empty;
        self.edges |= o.edges;
        self.has |= o.has;
        self.positioned.union(&o.positioned);
    }

    /// Whether a reference may read the position of `e` among its siblings.
    pub(crate) fn may_read_position_of(&self, e: &ElementData) -> bool {
        self.positions() && self.positioned.may_match(e)
    }

    /// Whether positions among siblings are read (edges included).
    pub(crate) fn positions(&self) -> bool {
        self.forward || self.backward || self.edges
    }

    fn stamp(&self, h: &mut FxHasher) {
        (
            self.state,
            self.forward,
            self.backward,
            self.edges,
            self.empty,
            self.has,
        )
            .hash(h);
        self.positioned.stamp(h);
    }
}

fn lower(s: &str) -> std::borrow::Cow<'_, str> {
    if s.bytes().any(|b| b.is_ascii_uppercase()) {
        std::borrow::Cow::Owned(s.to_ascii_lowercase())
    } else {
        std::borrow::Cow::Borrowed(s)
    }
}

/// Which elements a compound is matched against, relative to the one a
/// rule styles.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Dirs {
    /// The element itself (the subject compound).
    Subject,
    /// Its ancestors (left of ` ` or `>`).
    Ancestor,
    /// Its earlier siblings (left of `+` or `~`).
    Sibling,
    /// Either (a reference inside a reference, counted both ways).
    Both,
}

impl Dirs {
    fn union(self, other: Dirs) -> Dirs {
        match (self, other) {
            (Dirs::Subject, d) | (d, Dirs::Subject) => d,
            (a, b) if a == b => a,
            _ => Dirs::Both,
        }
    }
}

/// The references of all selectors of a set of rule maps.
#[derive(Debug, Default, Clone)]
pub(crate) struct Dependencies {
    /// Compounds matched against ancestors (left of ` `, `>`).
    pub(crate) ancestor: RefTokens,
    /// Compounds matched against earlier siblings (left of `+`, `~`), and
    /// the arguments of `:nth-*(… of S)`.
    pub(crate) sibling: RefTokens,
    /// The subject compounds (positions only: `li:first-child`): an
    /// insertion or removal restyles the siblings whose positions they
    /// read, not all of them.
    pub(crate) subject: RefTokens,
    /// Some selector uses a state pseudo-class anywhere (`:disabled` reads
    /// fieldset ancestors, `:checked` a control's state).
    pub(crate) state_anywhere: bool,
    /// How far a change of the focused element reaches (see
    /// [`FocusReach`]).
    pub(crate) focus: FocusReach,
    /// How far a change of the hovered or active element reaches
    /// (`:hover`, `:active`; see [`FocusReach`]: as these match the
    /// element's ancestors too, `elements` covers every element whose
    /// state changed).
    pub(crate) hover: FocusReach,
    /// What the compounds reading `:hover` / `:active` against ancestors
    /// (`.menu:hover .item`) require of their element: only the subtrees
    /// of the elements that may match one depend on their state.
    hover_ancestors: Keys,
    /// What the compounds matched against earlier siblings (left of `+`,
    /// `~`) require of their element: removing an element that matches
    /// none of them changes nothing for its later siblings.
    sibling_compounds: Keys,
    /// Identifies the token sets (signatures computed with other sets are
    /// not comparable).
    pub(crate) stamp: u64,
}

/// What a change of the focused element (or of whether its focus is
/// visible) can restyle, from the focus pseudo-classes the selectors use.
/// Nothing when all are false.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Hash)]
pub struct FocusReach {
    /// The elements that gain or lose the focus (`:focus`,
    /// `:focus-visible` in subject compounds).
    pub elements: bool,
    /// Their ancestors (`:focus-within` in subject compounds).
    pub ancestors: bool,
    /// Their descendants (`.menu:focus .item`).
    pub subtrees: bool,
    /// Anything (a focus pseudo-class matched against an earlier sibling,
    /// inside `:has()`, or `:focus-within` of an ancestor).
    pub everything: bool,
}

impl FocusReach {
    /// Anything may be restyled.
    pub const EVERYTHING: FocusReach = FocusReach {
        elements: true,
        ancestors: true,
        subtrees: true,
        everything: true,
    };

    /// What either reaches.
    pub fn union(self, o: FocusReach) -> FocusReach {
        FocusReach {
            elements: self.elements || o.elements,
            ancestors: self.ancestors || o.ancestors,
            subtrees: self.subtrees || o.subtrees,
            everything: self.everything || o.everything,
        }
    }
}

/// Whether `components` (or a selector nested in them) use a focus
/// pseudo-class.
fn mentions_focus(components: &[Component]) -> bool {
    mentions(components, &|c| {
        matches!(
            c,
            Component::Focus | Component::FocusVisible | Component::FocusWithin
        )
    })
}

/// Whether `components` (or a selector nested in them) use `:hover` or
/// `:active`.
fn mentions_hover(components: &[Component]) -> bool {
    mentions(components, &|c| {
        matches!(c, Component::Hover | Component::Active)
    })
}

/// Whether `components` (or a selector nested in them) have a component
/// `is`.
fn mentions(components: &[Component], is: &dyn Fn(&Component) -> bool) -> bool {
    components.iter().any(|c| match c {
        c if is(c) => true,
        Component::Is(l)
        | Component::Where(l)
        | Component::Not(l)
        | Component::HostContext(l)
        | Component::Slotted(l)
        | Component::Host(Some(l)) => l.iter().any(|s| mentions(&s.components, is)),
        Component::Has(rels) => rels.iter().any(|r| mentions(&r.selector.components, is)),
        Component::Nth(n) => {
            n.of.as_ref()
                .is_some_and(|l| l.iter().any(|s| mentions(&s.components, is)))
        }
        _ => false,
    })
}

impl Dependencies {
    /// Adds the references of `o` (the selectors of both, as if scanned
    /// together); [`Dependencies::finish`] follows.
    pub(crate) fn union(&mut self, o: &Dependencies) {
        self.ancestor.union(&o.ancestor);
        self.sibling.union(&o.sibling);
        self.subject.union(&o.subject);
        self.state_anywhere |= o.state_anywhere;
        self.focus = self.focus.union(o.focus);
        self.hover = self.hover.union(o.hover);
        self.hover_ancestors.union(&o.hover_ancestors);
        self.sibling_compounds.union(&o.sibling_compounds);
    }

    /// Records the references of a rule's selector.
    pub(crate) fn scan(&mut self, selector: &Selector) {
        self.scan_in(selector, Dirs::Subject, None);
    }

    /// Whether `e` may be the earlier sibling a `+` / `~` reference
    /// matches.
    /// Whether a change of the `:hover` / `:active` state of `e` may
    /// restyle its descendants (see [`Dependencies::hover`]).
    pub(crate) fn hover_reaches_subtree_of(&self, e: &ElementData) -> bool {
        self.hover.subtrees && self.hover_ancestors.may_match(e)
    }

    pub(crate) fn may_be_sibling_reference(&self, e: &ElementData) -> bool {
        self.sibling_compounds.may_match(e)
    }

    /// Computes the stamp once every selector was scanned.
    pub(crate) fn finish(&mut self) {
        let mut h = FxHasher::default();
        self.ancestor.stamp(&mut h);
        self.sibling.stamp(&mut h);
        self.subject.stamp(&mut h);
        self.state_anywhere.hash(&mut h);
        self.focus.hash(&mut h);
        self.hover.hash(&mut h);
        self.hover_ancestors.stamp(&mut h);
        self.sibling_compounds.stamp(&mut h);
        self.stamp = h.finish() | 1;
    }

    /// `selector` as an argument of a compound matched against `outer`
    /// (whose most selective simple selector is `outer_key`).
    fn scan_in(&mut self, selector: &Selector, outer: Dirs, outer_key: Option<&Key>) {
        // Components run right to left; a compound's direction is given by
        // the combinator on its right. Inside a reference every compound is
        // one (counted both ways: an ancestor of an earlier sibling is an
        // ancestor too, and so on).
        let mut dirs = outer;
        // Only the subject compound matches the outer compound's element
        // (`section:not(:last-child > .x)`: `:last-child` is its parent's).
        let mut subject = true;
        for part in selector
            .components
            .split_inclusive(|c| matches!(c, Component::Combinator(_)))
        {
            let (compound, combinator) = match part.split_last() {
                Some((Component::Combinator(c), rest)) => (rest, Some(*c)),
                _ => (part, None),
            };
            let own = Key::of(compound);
            let key = own.as_ref().or(if subject { outer_key } else { None });
            subject = false;
            for c in compound {
                self.simple(c, dirs, key);
            }
            if matches!(dirs, Dirs::Sibling | Dirs::Both) {
                self.sibling_compounds.add(key);
            }
            if let Some(c) = combinator {
                let d = match c {
                    Combinator::NextSibling | Combinator::LaterSibling => Dirs::Sibling,
                    _ => Dirs::Ancestor,
                };
                dirs = if outer == Dirs::Subject {
                    d
                } else {
                    Dirs::Both
                };
            }
        }
        // A leftmost compound without components (`*` in `* + p`) has no
        // part of its own above.
        if matches!(selector.components.last(), Some(Component::Combinator(_)))
            && matches!(dirs, Dirs::Sibling | Dirs::Both)
        {
            // (Not the subject compound: any element.)
            self.sibling_compounds.add(None);
        }
    }

    fn simple(&mut self, c: &Component, dirs: Dirs, key: Option<&Key>) {
        let none = FocusReach::default();
        let reach = match (c, dirs) {
            // `:is()`, `:not()`, `:where()` are scanned as nested selectors
            // (with the same direction).
            (Component::Is(_) | Component::Where(_) | Component::Not(_), _) => none,
            (Component::Focus | Component::FocusVisible, Dirs::Subject) => FocusReach {
                elements: true,
                ..none
            },
            (Component::FocusWithin, Dirs::Subject) => FocusReach {
                ancestors: true,
                ..none
            },
            (Component::Focus | Component::FocusVisible, Dirs::Ancestor) => FocusReach {
                subtrees: true,
                ..none
            },
            // Earlier siblings, `:focus-within` of ancestors, `:has()`
            // and `:nth-*(of S)` arguments, shadow references.
            _ if mentions_focus(std::slice::from_ref(c)) => FocusReach::EVERYTHING,
            _ => none,
        };
        self.focus = self.focus.union(reach);
        let hover = match (c, dirs) {
            (Component::Is(_) | Component::Where(_) | Component::Not(_), _) => none,
            (Component::Hover | Component::Active, Dirs::Subject) => FocusReach {
                elements: true,
                ..none
            },
            (Component::Hover | Component::Active, Dirs::Ancestor) => {
                self.hover_ancestors.add(key);
                FocusReach {
                    subtrees: true,
                    ..none
                }
            }
            // `:has()` arguments: the elements whose state changed are
            // enough, the restyle's `:has()` invalidation checks the
            // compounds of their ancestors and earlier siblings.
            (Component::Has(_), _) if mentions_hover(std::slice::from_ref(c)) => FocusReach {
                elements: true,
                ..none
            },
            // Earlier siblings, `:nth-*(of S)` arguments, shadow
            // references.
            _ if mentions_hover(std::slice::from_ref(c)) => FocusReach::EVERYTHING,
            _ => none,
        };
        self.hover = self.hover.union(hover);
        match c {
            Component::Checked
            | Component::Indeterminate
            | Component::Disabled
            | Component::Enabled
            | Component::Required
            | Component::Optional
            | Component::ReadOnly
            | Component::ReadWrite
            | Component::PlaceholderShown
            | Component::Valid
            | Component::Invalid
            | Component::Default
            | Component::Defined
            | Component::Modal
            | Component::PopoverOpen
            | Component::Fullscreen
            | Component::Open => self.state_anywhere = true,
            _ => {}
        }
        let targets: &[bool; 3] = match dirs {
            Dirs::Subject => &[false, false, true],
            Dirs::Ancestor => &[true, false, false],
            Dirs::Sibling => &[false, true, false],
            Dirs::Both => &[true, true, false],
        };
        for (i, &on) in targets.iter().enumerate() {
            if !on {
                continue;
            }
            let t = match i {
                0 => &mut self.ancestor,
                1 => &mut self.sibling,
                _ => &mut self.subject,
            };
            match c {
                Component::Checked
                | Component::Indeterminate
                | Component::Disabled
                | Component::Enabled
                | Component::Required
                | Component::Optional
                | Component::ReadOnly
                | Component::ReadWrite
                | Component::PlaceholderShown
                | Component::Valid
                | Component::Invalid
                | Component::Default
                | Component::Defined
                | Component::Modal
                | Component::PopoverOpen
                | Component::Fullscreen
                | Component::Open => t.state = true,
                Component::Nth(n)
                    if n.of.is_none()
                        && n.a == 0
                        && n.b == 1
                        && matches!(n.kind, NthKind::Child | NthKind::LastChild) =>
                {
                    t.edges = true;
                    t.positioned.add(key);
                }
                Component::OnlyChild => {
                    t.edges = true;
                    t.positioned.add(key);
                }
                Component::Empty => t.empty = true,
                Component::Nth(n) => {
                    match n.kind {
                        NthKind::Child | NthKind::OfType => t.forward = true,
                        NthKind::LastChild | NthKind::LastOfType => t.backward = true,
                    }
                    t.positioned.add(key);
                }
                Component::OnlyOfType => {
                    t.forward = true;
                    t.backward = true;
                    t.positioned.add(key);
                }
                Component::Has(_) => t.has = true,
                _ => {}
            }
        }
        // Nested selectors: for the subject, their own non-rightmost
        // compounds are references; inside a reference, all of them.
        match c {
            Component::Is(list) | Component::Where(list) | Component::Not(list) => {
                for s in list.iter() {
                    self.scan_in(s, dirs, key);
                }
            }
            // `of S` counts the siblings matching S.
            Component::Nth(n) => {
                if let Some(list) = &n.of {
                    for s in list.iter() {
                        self.scan_in(s, dirs.union(Dirs::Sibling), key);
                    }
                }
            }
            // Host and slot references (shadow trees): both directions.
            Component::Host(Some(list))
            | Component::HostContext(list)
            | Component::Slotted(list) => {
                for s in list.iter() {
                    self.scan_in(s, Dirs::Both, None);
                }
            }
            // `:has()` arguments read the subject's descendants and later
            // siblings, which `:has()` invalidation covers.
            _ => {}
        }
    }

    /// A summary of the flags (traces).
    pub(crate) fn describe(&self) -> String {
        let f = |t: &RefTokens| {
            format!(
                "{}{}{}{}{}",
                if t.state { ", state" } else { "" },
                match (t.forward, t.backward) {
                    (true, true) => ", positions",
                    (true, false) => ", forward positions",
                    (false, true) => ", backward positions",
                    _ => "",
                },
                if t.edges { ", edges" } else { "" },
                if t.empty { ", empty" } else { "" },
                if t.has { ", :has()" } else { "" },
            )
            .trim_start_matches(", ")
            .to_owned()
        };
        format!(
            "ancestors: {}; siblings: {}{}",
            f(&self.ancestor),
            f(&self.sibling),
            if self.state_anywhere { "; state" } else { "" }
        )
    }

    /// Whether a change of `e` must restyle its whole subtree whatever its
    /// signature: elements whose state is not in attributes when state
    /// pseudo-classes are used, and elements whose attributes reach their
    /// descendants through presentational hints (`<table cellpadding>`).
    ///
    /// `old` are the element's tokens before the change: for elements
    /// whose attributes only reach their descendants through hints (tables
    /// and lists, SVG presentation attributes), only a change of those
    /// attributes counts (see [`hint_attributes`]; a class change of an
    /// `<li>` does not restyle its subtree whole and its later siblings).
    pub(crate) fn reaches_descendants_anyway(&self, e: &ElementData, old: &[(u64, u64)]) -> bool {
        match hint_attributes(e) {
            Hints::Always => return true,
            Hints::Attributes => {
                if crate::invalidation::hints_changed(old, e) {
                    return true;
                }
            }
            Hints::None => {}
        }
        self.state_anywhere && stateful(e)
    }
}

/// How the attributes of an element may reach its descendants other than
/// by inherited values (see [`Dependencies::reaches_descendants_anyway`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Hints {
    /// They do not.
    None,
    /// Through hints of attributes other than `class`, `id`, `style`,
    /// `data-*` and `aria-*` (recorded in tokens, see
    /// [`crate::invalidation::hints_token`]).
    Attributes,
    /// Whatever changed (slots, `<select>`, framesets, SVG `<use>` and
    /// MathML).
    Always,
}

/// See [`Hints`].
pub(crate) fn hint_attributes(e: &ElementData) -> Hints {
    match &e.namespace {
        Some(Namespace::Html) => match &*e.local_name {
            "table" | "thead" | "tbody" | "tfoot" | "tr" | "colgroup" | "col" | "ol" | "ul"
            | "menu" | "dir" | "li" => Hints::Attributes,
            "frameset" | "select" | "slot" => Hints::Always,
            _ => Hints::None,
        },
        Some(Namespace::Svg) if &*e.local_name != "use" => Hints::Attributes,
        _ => Hints::Always,
    }
}

/// Elements with state outside their attributes that pseudo-classes read
/// (form controls, `<details>`, `<dialog>`, popovers, custom elements).
fn stateful(e: &ElementData) -> bool {
    matches!(
        &*e.local_name,
        "input"
            | "select"
            | "textarea"
            | "option"
            | "optgroup"
            | "button"
            | "fieldset"
            | "form"
            | "details"
            | "dialog"
            | "output"
            | "meter"
            | "progress"
            | "label"
            | "datalist"
            | "video"
            | "audio"
    ) || e.local_name.contains('-')
        || e.attribute_ns(None, "is").is_some()
        || e.attribute_ns(None, "popover").is_some()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::selectors::parse_selector_str;

    fn deps(selectors: &[&str]) -> Dependencies {
        let mut d = Dependencies::default();
        for s in selectors {
            for sel in parse_selector_str(s).expect("valid").iter() {
                d.scan(sel);
            }
        }
        d.finish();
        d
    }

    #[test]
    fn references_by_direction() {
        let d = deps(&[
            ".menu.open > .item",
            ".a + .b",
            "p:is(.x .y)",
            "li:nth-child(odd of .z)",
            "[data-on] .q",
            "div:not(.n) .m:hover",
            ".s ~ .t .u",
        ]);
        assert!(!d.state_anywhere);
        assert!(deps(&["input:checked"]).state_anywhere);
        let focus = |s: &[&str]| {
            let f = deps(s).focus;
            (f.elements, f.ancestors, f.subtrees, f.everything)
        };
        assert_eq!(focus(&["a.b"]), (false, false, false, false));
        assert_eq!(
            focus(&["input:focus", ":focus-visible"]),
            (true, false, false, false)
        );
        assert_eq!(focus(&["a:not(:focus)"]), (true, false, false, false));
        assert_eq!(focus(&["form:focus-within"]), (false, true, false, false));
        assert_eq!(focus(&[".menu:focus .item"]), (false, false, true, false));
        assert_eq!(focus(&[":is(.a:focus .b)"]), (false, false, true, false));
        for s in [":focus + label", ":focus-within .x", "a:has(:focus)"] {
            assert!(focus(&[s]).3, "{s}");
        }
        let hover = |s: &[&str]| {
            let f = deps(s).hover;
            (f.elements, f.ancestors, f.subtrees, f.everything)
        };
        assert_eq!(hover(&["a.b", "input:focus"]), (false, false, false, false));
        assert_eq!(
            hover(&["a:hover", "button:active", "a:not(:hover)"]),
            (true, false, false, false)
        );
        assert_eq!(hover(&[".menu:hover .item"]), (false, false, true, false));
        assert_eq!(hover(&[":is(.a:active > .b)"]), (false, false, true, false));
        assert_eq!(
            hover(&[".card:has(a:hover)", "a:not(:has(:active))"]),
            (true, false, false, false)
        );
        for s in [
            ":hover + label",
            "li:nth-child(1 of :hover)",
            ":host(:hover)",
        ] {
            assert!(hover(&[s]).3, "{s}");
        }
        let d = deps(&[".menu:hover .item", "nav#top:active a"]);
        let el = |html: &str| {
            let mut dom = rustomium_dom::Dom::new();
            let doc = rustomium_dom::parse_document(&mut dom, html, Default::default());
            let n = dom.descendants(doc).find(|&n| {
                dom.element(n)
                    .is_some_and(|e| e.attribute("data-t").is_some())
            });
            dom.element(n.expect("element")).expect("element").clone()
        };
        assert!(d.hover_reaches_subtree_of(&el("<ul data-t class=menu>")));
        assert!(d.hover_reaches_subtree_of(&el("<nav data-t id=top>")));
        assert!(!d.hover_reaches_subtree_of(&el("<div data-t class=item>")));
        assert!(!deps(&["a:hover"]).hover_reaches_subtree_of(&el("<ul data-t class=menu>")));
        let d = deps(&[".toggle + label", "h1 ~ p"]);
        let e = |html: &str| {
            let mut dom = rustomium_dom::Dom::new();
            let doc = rustomium_dom::parse_document(&mut dom, html, Default::default());
            let n = dom.descendants(doc).find(|&n| {
                dom.element(n)
                    .is_some_and(|e| e.attribute("id") == Some("t"))
            });
            dom.element(n.expect("element")).expect("element").clone()
        };
        assert!(d.may_be_sibling_reference(&e("<input id=t class=toggle>")));
        assert!(d.may_be_sibling_reference(&e("<h1 id=t>")));
        assert!(!d.may_be_sibling_reference(&e("<li id=t>")));
        assert!(deps(&["li:first-child a"]).ancestor.edges);
        assert!(!deps(&["li:first-child a"]).ancestor.forward);
        assert!(deps(&["li:nth-child(2n) a"]).ancestor.forward);
        assert!(deps(&["li:last-of-type a"]).ancestor.backward);
        // Positions are read of the elements the compound can match.
        let d = deps(&[".item:not(:first-child) .x", "li:nth-child(2) a"]);
        let el = |html: &str| {
            let mut dom = rustomium_dom::Dom::new();
            let doc = rustomium_dom::parse_document(&mut dom, html, Default::default());
            let n = dom
                .descendants(doc)
                .find(|&n| dom.element(n).and_then(|e| e.attribute("id")) == Some("t"))
                .unwrap();
            dom.element(n).unwrap().clone()
        };
        assert!(
            d.ancestor
                .may_read_position_of(&el("<div id=t class='a item'></div>"))
        );
        assert!(
            d.ancestor
                .may_read_position_of(&el("<ul><li id=t></li></ul>"))
        );
        assert!(
            !d.ancestor
                .may_read_position_of(&el("<div id=t class=other></div>"))
        );
        assert!(!deps(&["li:last-of-type a"]).ancestor.forward);
        assert!(deps(&[".c:has(.d) .e"]).ancestor.has);
        assert!(!deps(&[".c:has(.d)"]).ancestor.has);
    }
}
