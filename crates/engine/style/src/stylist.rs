//! The [`Stylist`]: collects stylesheets and resolves styles for a document.
//!
//! Resolution builds per-pseudo-element rule maps hashed by the rightmost
//! compound's ID, class or tag (falling back to a universal list), walks
//! the element tree once in document order with an ancestor Bloom filter
//! and runs the cascade for each element. Identical results are shared:
//! elements with the same parent style, the same matched declaration
//! blocks and the same custom properties reuse one `Arc<ComputedValues>`.
//!
//! **Incremental restyle (ENG-022).** [`Stylist::resolve`] restyles the whole
//! document. [`Stylist::resolve_incremental`] restyles only the subtrees the
//! DOM changes since a previous resolve can affect (siblings for sibling
//! combinators, `:has()` subjects, `:empty`, `:dir()`, form validity,
//! shadow hosts whose slot assignment may change), and
//! [`Stylist::restyle_containers`] what is inside size containers whose
//! size changed after a layout.

use std::collections::HashMap;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::sync::Arc;

use rustomium_base::trace::{self, Category};

use rustomium_dom::{DocumentMode, Dom, DomChange, ElementData, Namespace, NodeData, NodeId};

use crate::cascade::{ApplicableBlock, CascadeKey, ComputeInputs, CustomProperties, compute};
use crate::computed::{ComputedValues, Content, Device, Display, ElementStyles, StyleLookup};
use crate::matching::{
    AncestorFilter, ElementStateProvider, MatchingContext, NoElementState, ancestor_hashes,
};
use crate::media::{MediaContext, MediaQueryList};
use crate::properties::DeclarationBlock;
use crate::selectors::{Combinator, Component, PseudoElement, RelativeSelector, Selector};
use crate::stylesheet::{
    CssRule, FontFaceRule, ImportRule, KeyframesRule, LayerName, Origin, Stylesheet,
};

/// The HTML Standard's rendering defaults (`resources/css/ua.css`).
pub const UA_STYLESHEET: &str = include_str!("../../../../resources/css/ua.css");
/// Quirks-mode additions (`resources/css/quirks.css`).
pub const QUIRKS_STYLESHEET: &str = include_str!("../../../../resources/css/quirks.css");

/// Resolved styles of a document.
#[derive(Debug, Default, Clone)]
pub struct ComputedStyles {
    styles: Vec<Option<(u32, ElementStyles)>>,
    /// The custom properties of each styled element (inherited by its
    /// children; kept for incremental restyles).
    custom: Vec<Option<Arc<CustomProperties>>>,
    /// The rule maps the styles were resolved with.
    cascade: Option<Arc<CascadeData>>,
    /// The `:has()` compounds matched when the styles were resolved.
    has_matches: Arc<HasMatches>,
    /// The rule maps of the shadow trees the styles were resolved with.
    shadow: Arc<ShadowCascades>,
    root: Option<NodeId>,
    /// Number of distinct `ComputedValues` allocated for primary styles.
    pub distinct_styles: usize,
    /// Number of styled elements.
    pub styled_elements: usize,
}

impl ComputedStyles {
    /// Replaces the style of an element or one of its pseudo-elements
    /// (animation sampling between resolves). Returns whether the element
    /// had styles.
    pub fn set_style(
        &mut self,
        id: NodeId,
        pseudo: Option<PseudoElement>,
        style: Arc<ComputedValues>,
    ) -> bool {
        let Some(Some((generation, s))) = self.styles.get_mut(id.index() as usize) else {
            return false;
        };
        if *generation != id.generation() {
            return false;
        }
        let slot = match pseudo {
            None => {
                s.primary = style;
                return true;
            }
            Some(PseudoElement::Before) => &mut s.before,
            Some(PseudoElement::After) => &mut s.after,
            Some(PseudoElement::Marker) => &mut s.marker,
            Some(PseudoElement::Backdrop) => &mut s.backdrop,
            _ => return false,
        };
        match slot {
            Some(v) => {
                *v = style;
                true
            }
            None => false,
        }
    }

    fn insert(&mut self, id: NodeId, styles: ElementStyles, custom: Arc<CustomProperties>) {
        let i = id.index() as usize;
        if self.styles.len() <= i {
            self.styles.resize_with(i + 1, || None);
        }
        if self.custom.len() <= i {
            self.custom.resize_with(i + 1, || None);
        }
        self.styles[i] = Some((id.generation(), styles));
        self.custom[i] = Some(custom);
        self.styled_elements += 1;
    }

    /// Forgets the styles of `id`.
    fn remove(&mut self, id: NodeId) {
        let i = id.index() as usize;
        if let Some(slot @ Some(_)) = self.styles.get_mut(i) {
            *slot = None;
            self.styled_elements = self.styled_elements.saturating_sub(1);
        }
        if let Some(c) = self.custom.get_mut(i) {
            *c = None;
        }
    }

    /// The computed custom properties of a styled element as `(name,
    /// serialized value)` pairs, sorted by name (`getComputedStyle()`).
    pub fn custom_properties(&self, id: NodeId) -> Vec<(String, String)> {
        let Some(custom) = self.custom_of(id) else {
            return Vec::new();
        };
        let mut out: Vec<(String, String)> = custom
            .iter()
            .map(|(k, v)| {
                (
                    k.to_string(),
                    rustomium_css_parser::serialize_component_values(v)
                        .trim()
                        .to_owned(),
                )
            })
            .collect();
        out.sort();
        out
    }

    /// The custom properties of a styled element.
    pub(crate) fn custom_of(&self, id: NodeId) -> Option<&Arc<CustomProperties>> {
        self.element_styles(id)?;
        self.custom.get(id.index() as usize)?.as_ref()
    }

    /// The root element's styles.
    pub fn root_styles(&self) -> Option<&ElementStyles> {
        self.root.and_then(|r| self.element_styles(r))
    }
}

impl StyleLookup for ComputedStyles {
    fn element_styles(&self, element: NodeId) -> Option<&ElementStyles> {
        match self.styles.get(element.index() as usize)? {
            Some((generation, s)) if *generation == element.generation() => Some(s),
            _ => None,
        }
    }
}

/// An author stylesheet from a `<link>` element, set by the embedder.
#[derive(Debug, Clone)]
struct ExternalSheet {
    owner: NodeId,
    sheet: Arc<Stylesheet>,
}

/// Collects stylesheets and resolves styles.
#[derive(Debug)]
pub struct Stylist {
    ua: Arc<Stylesheet>,
    quirks: Arc<Stylesheet>,
    user: Vec<Arc<Stylesheet>>,
    external: Vec<ExternalSheet>,
    /// Parsed `<style>` contents by text hash.
    style_cache: HashMap<u64, Arc<Stylesheet>>,
    /// Parsed `style` attributes by text.
    attr_cache: HashMap<String, Arc<DeclarationBlock>>,
    /// Presentational hint blocks by key.
    hint_cache: HashMap<String, Arc<DeclarationBlock>>,
    /// The rule maps of the last document resolve, reused while the same
    /// sheets apply in the same media environment (building them indexes
    /// every rule of every sheet; scripts that force a style flush after
    /// each DOM change would pay that each time).
    cascade_cache: Option<CachedCascade>,
    /// The rule maps of each shadow tree, reused like `cascade_cache`.
    shadow_cache: HashMap<NodeId, CachedCascade>,
}

/// Rule maps of the shadow trees of a document, by shadow root.
type ShadowCascades = HashMap<NodeId, Arc<CascadeData>>;

/// Rule maps built from `sheets` (by identity) for `media` and `quirks`.
#[derive(Debug)]
struct CachedCascade {
    sheets: Vec<Arc<Stylesheet>>,
    media: MediaContext,
    quirks: bool,
    data: Arc<CascadeData>,
}

impl Default for Stylist {
    fn default() -> Self {
        Self::new()
    }
}

/// One rule in a [`RuleMap`].
#[derive(Debug)]
struct RuleEntry {
    selectors: Arc<[Selector]>,
    index: usize,
    hashes: Vec<u32>,
    block: Arc<DeclarationBlock>,
    origin: Origin,
    /// Index into the layer registry of its origin.
    layer: usize,
    order: u32,
    /// Enclosing `@container` conditions (all must hold).
    containers: Option<Arc<[Arc<crate::container::ContainerCondition>]>>,
}

impl RuleEntry {
    fn selector(&self) -> &Selector {
        &self.selectors[self.index]
    }
}

/// Rules bucketed by the rightmost compound's most specific key.
#[derive(Debug, Default)]
struct RuleMap {
    entries: Vec<RuleEntry>,
    by_id: HashMap<Box<str>, Vec<usize>>,
    by_class: HashMap<Box<str>, Vec<usize>>,
    by_tag: HashMap<Box<str>, Vec<usize>>,
    /// Rules keyed on an attribute name (lowercase) of the subject.
    by_attr: HashMap<Box<str>, Vec<usize>>,
    /// `:root` rules.
    root: Vec<usize>,
    universal: Vec<usize>,
}

/// The most selective bucket key of a compound: (rank, name) with rank 0
/// id, 1 class, 2 attribute name, 3 tag, 4 `:root`. Looks inside `:is()` /
/// `:where()` with a single compound argument.
fn bucket_key(compound: &[Component], fold: &dyn Fn(&str) -> Box<str>) -> Option<(u8, Box<str>)> {
    let mut key: Option<(u8, Box<str>)> = None;
    let mut consider = |k: (u8, Box<str>)| {
        if key.as_ref().is_none_or(|old| k.0 < old.0) {
            key = Some(k);
        }
    };
    for c in compound {
        match c {
            Component::Id(id) => consider((0, fold(id))),
            Component::Class(c) => consider((1, fold(c))),
            Component::Attribute(a) => consider((2, a.lower_name.to_ascii_lowercase().into())),
            Component::LocalName { lower, .. } => consider((3, lower.clone())),
            Component::Root => consider((4, "".into())),
            Component::Is(list) | Component::Where(list) if list.len() == 1 => {
                let inner = &list[0];
                if !inner
                    .components
                    .iter()
                    .any(|c| matches!(c, Component::Combinator(_)))
                    && let Some(k) = bucket_key(&inner.components, fold)
                {
                    consider(k);
                }
            }
            _ => {}
        }
    }
    key
}

impl RuleMap {
    fn insert(&mut self, entry: RuleEntry, quirks: bool) {
        let fold = |s: &str| -> Box<str> {
            if quirks {
                s.to_ascii_lowercase().into()
            } else {
                s.into()
            }
        };
        let compound = entry.selector().rightmost_compound();
        let idx = self.entries.len();
        match bucket_key(compound, &fold) {
            Some((0, k)) => self.by_id.entry(k).or_default().push(idx),
            Some((1, k)) => self.by_class.entry(k).or_default().push(idx),
            Some((2, k)) => self.by_attr.entry(k).or_default().push(idx),
            Some((3, k)) => self.by_tag.entry(k).or_default().push(idx),
            Some(_) => self.root.push(idx),
            None => self.universal.push(idx),
        }
        self.entries.push(entry);
    }

    /// Candidate rule indices for an element.
    fn candidates(&self, e: &ElementData, quirks: bool, is_root: bool, out: &mut Vec<usize>) {
        let fold = |s: &str| -> String {
            if quirks {
                s.to_ascii_lowercase()
            } else {
                s.to_owned()
            }
        };
        if let Some(id) = e.attribute_ns(None, "id")
            && let Some(v) = self.by_id.get(fold(id).as_str())
        {
            out.extend_from_slice(v);
        }
        if let Some(class) = e.attribute_ns(None, "class") {
            let mut seen: Vec<&str> = Vec::new();
            for c in class
                .split([' ', '\t', '\n', '\x0C', '\r'])
                .filter(|c| !c.is_empty())
            {
                if seen.contains(&c) {
                    continue;
                }
                seen.push(c);
                if let Some(v) = self.by_class.get(fold(c).as_str()) {
                    out.extend_from_slice(v);
                }
            }
        }
        let tag = if e.namespace == Some(Namespace::Html) {
            std::borrow::Cow::Borrowed(&*e.local_name)
        } else {
            std::borrow::Cow::Owned(e.local_name.to_ascii_lowercase())
        };
        if let Some(v) = self.by_tag.get(&*tag) {
            out.extend_from_slice(v);
        }
        if !self.by_attr.is_empty() {
            let mut seen: Vec<&str> = Vec::new();
            for a in &e.attributes {
                let name = &*a.local_name;
                if seen.contains(&name) {
                    continue;
                }
                seen.push(name);
                let v = if name.bytes().any(|b| b.is_ascii_uppercase()) {
                    self.by_attr.get(name.to_ascii_lowercase().as_str())
                } else {
                    self.by_attr.get(name)
                };
                if let Some(v) = v {
                    out.extend_from_slice(v);
                }
            }
        }
        if is_root {
            out.extend_from_slice(&self.root);
        }
        out.extend_from_slice(&self.universal);
    }
}

/// The layer tree of one origin.
#[derive(Debug, Default)]
struct LayerRegistry {
    /// (name, children in order of first declaration); index 0 is the root (unlayered).
    nodes: Vec<(Arc<str>, Vec<usize>)>,
    ranks: Vec<u32>,
}

impl LayerRegistry {
    fn new() -> Self {
        LayerRegistry {
            nodes: vec![(Arc::from(""), Vec::new())],
            ranks: Vec::new(),
        }
    }

    fn child(&mut self, parent: usize, name: &Arc<str>) -> usize {
        if let Some(&c) = self.nodes[parent]
            .1
            .iter()
            .find(|&&c| self.nodes[c].0 == *name)
        {
            return c;
        }
        self.nodes.push((name.clone(), Vec::new()));
        let id = self.nodes.len() - 1;
        self.nodes[parent].1.push(id);
        id
    }

    fn resolve(&mut self, parent: usize, name: &LayerName) -> usize {
        name.iter().fold(parent, |p, part| self.child(p, part))
    }

    /// Ranks: children before their parent's own rules; later siblings higher.
    fn compute_ranks(&mut self) {
        self.ranks = vec![0; self.nodes.len()];
        let mut next = 0u32;
        let mut stack: Vec<(usize, bool)> = vec![(0, false)];
        while let Some((n, done)) = stack.pop() {
            if done {
                self.ranks[n] = next;
                next += 1;
                continue;
            }
            stack.push((n, true));
            for &c in self.nodes[n].1.iter().rev() {
                stack.push((c, false));
            }
        }
    }
}

/// Rule maps for one resolution (of the document, or of one shadow tree).
#[derive(Debug, Default)]
struct CascadeData {
    primary: RuleMap,
    /// Rules whose subject is the shadow host (`:host`, `:host()`).
    host: RuleMap,
    /// `::slotted()` rules.
    slotted: RuleMap,
    before: RuleMap,
    after: RuleMap,
    marker: RuleMap,
    selection: RuleMap,
    backdrop: RuleMap,
    layers: [LayerRegistry; 3],
    font_faces: Vec<FontFaceRule>,
    /// `@keyframes` rules by name (the last one defined wins; author
    /// sheets are collected after user and UA sheets).
    keyframes: HashMap<Arc<str>, Arc<KeyframesRule>>,
    /// Whether any `@container` rule was collected.
    has_container_rules: bool,
    /// What the selectors depend on beyond each element and its ancestors
    /// (for incremental restyles).
    features: SelectorFeatures,
}

/// Selector features that make an element's style depend on more than the
/// element itself and its ancestors.
#[derive(Debug, Default, Clone)]
struct SelectorFeatures {
    /// The compounds with `:has()` (their subjects depend on descendants
    /// or later siblings).
    has: HasSubjects,
    /// Sibling combinators and structural pseudo-classes (`:nth-*`,
    /// `:only-child`, ...): the siblings.
    siblings: bool,
    /// `:empty`: the children (text included).
    empty: bool,
    /// `:dir()`: text content (`dir=auto`).
    dir: bool,
    /// `:valid`, `:invalid`, `:default`: form and fieldset descendants.
    validity: bool,
}

/// What the elements that `:has()` compounds may match have in common: the
/// compounds' most selective simple selector.
#[derive(Debug, Default, Clone)]
struct HasSubjects {
    /// A compound without an ID, class or type selector.
    any: bool,
    /// A relative selector starting with `+` or `~` (the subject is an
    /// earlier sibling).
    siblings: bool,
    ids: std::collections::HashSet<Box<str>>,
    classes: std::collections::HashSet<Box<str>>,
    tags: std::collections::HashSet<Box<str>>,
    /// Each compound with `:has()` (as a selector of its own) and the key
    /// its elements have.
    compounds: Vec<(HasKey, Selector)>,
    /// For each compound, how far below its subject a change can affect
    /// it: `Some(n)` when its relative selectors only look `n` levels
    /// down through child combinators at elements' own names, IDs, classes
    /// and attributes (`:has(> .x)`: 1); `None` when unbounded.
    reach: Vec<Option<usize>>,
}

/// How many levels below the anchor `r` looks (see [`HasSubjects::reach`]).
fn relative_reach(r: &RelativeSelector) -> Option<usize> {
    let mut depth = 0;
    for c in &r.selector.components {
        match c {
            Component::Combinator(Combinator::Child) => depth += 1,
            Component::LocalName { .. }
            | Component::Namespace(_)
            | Component::Id(_)
            | Component::Class(_)
            | Component::Attribute(_)
            | Component::RelativeAnchor => {}
            _ => return None,
        }
    }
    Some(depth)
}

/// The most selective simple selector of a `:has()` compound (ASCII
/// lowercase).
#[derive(Debug, Clone)]
enum HasKey {
    Id(Box<str>),
    Class(Box<str>),
    Tag(Box<str>),
    /// No ID, class or type selector: any element may match.
    Any,
}

impl HasKey {
    fn matches(&self, e: &ElementData) -> bool {
        match self {
            HasKey::Id(id) => e
                .attribute_ns(None, "id")
                .is_some_and(|v| v.eq_ignore_ascii_case(id)),
            HasKey::Class(c) => e.attribute_ns(None, "class").is_some_and(|v| {
                v.split_ascii_whitespace()
                    .any(|x| x.eq_ignore_ascii_case(c))
            }),
            HasKey::Tag(t) => e.local_name.eq_ignore_ascii_case(t),
            HasKey::Any => true,
        }
    }
}

/// Which `:has()` compounds (by index in [`HasSubjects::compounds`]) match
/// which elements, as of a resolve (for incremental restyles).
type HasMatches = crate::fxhash::FxHashSet<(usize, NodeId)>;

impl HasSubjects {
    fn is_empty(&self) -> bool {
        !self.any && self.ids.is_empty() && self.classes.is_empty() && self.tags.is_empty()
    }

    /// Records the compound `has` (simple selectors) holding `:has()`;
    /// `compound` is the one whose simple selectors its elements match
    /// (`has` itself, or the compound it is an argument of).
    fn add(&mut self, compound: &[Component], has: &[Component], relative: &[RelativeSelector]) {
        if relative.iter().any(|r| {
            matches!(
                r.combinator,
                Combinator::NextSibling | Combinator::LaterSibling
            )
        }) {
            self.siblings = true;
        }
        let id = compound.iter().find_map(|c| match c {
            Component::Id(id) => Some(id),
            _ => None,
        });
        let class = compound.iter().find_map(|c| match c {
            Component::Class(c) => Some(c),
            _ => None,
        });
        let tag = compound.iter().find_map(|c| match c {
            Component::LocalName { lower, .. } => Some(lower),
            _ => None,
        });
        let key = match (id, class, tag) {
            (Some(id), _, _) => {
                self.ids.insert(id.to_ascii_lowercase().into());
                HasKey::Id(id.to_ascii_lowercase().into())
            }
            (_, Some(c), _) => {
                self.classes.insert(c.to_ascii_lowercase().into());
                HasKey::Class(c.to_ascii_lowercase().into())
            }
            (_, _, Some(t)) => {
                self.tags.insert(t.clone());
                HasKey::Tag(t.to_ascii_lowercase().into())
            }
            _ => {
                self.any = true;
                HasKey::Any
            }
        };
        let selector = Selector {
            components: has.to_vec(),
            specificity: 0,
            pseudo_element: None,
        };
        let reach = relative
            .iter()
            .map(relative_reach)
            .try_fold(0, |max, r| r.map(|r| max.max(r)));
        self.compounds.push((key, selector));
        self.reach.push(reach);
    }

    /// The `:has()` compounds `element` matches now.
    fn matches_of<'s>(
        &'s self,
        mctx: &'s MatchingContext<'_>,
        element: NodeId,
        e: &'s ElementData,
    ) -> impl Iterator<Item = usize> + 's {
        self.compounds
            .iter()
            .enumerate()
            .filter(move |(_, (key, sel))| key.matches(e) && mctx.matches(sel, element))
            .map(|(i, _)| i)
    }

    /// Every (compound, element) match in the document.
    fn all_matches(&self, mctx: &MatchingContext<'_>, document: NodeId) -> HasMatches {
        let dom = mctx.dom;
        let mut out = HasMatches::default();
        if self.compounds.is_empty() {
            return out;
        }
        for n in dom.descendants(document) {
            if let Some(e) = dom.element(n)
                && self.may_match(e)
            {
                out.extend(self.matches_of(mctx, n, e).map(|i| (i, n)));
            }
        }
        out
    }

    /// Whether `e` may be the subject of a `:has()` compound (compared
    /// ASCII case-insensitively, which only widens the set).
    fn may_match(&self, e: &ElementData) -> bool {
        // Most names are lowercase already: no allocation for them.
        fn lower(s: &str) -> std::borrow::Cow<'_, str> {
            if s.bytes().any(|b| b.is_ascii_uppercase()) {
                std::borrow::Cow::Owned(s.to_ascii_lowercase())
            } else {
                std::borrow::Cow::Borrowed(s)
            }
        }
        if self.any || (!self.tags.is_empty() && self.tags.contains(&*lower(&e.local_name))) {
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
}

impl SelectorFeatures {
    fn scan(&mut self, selector: &Selector) {
        self.scan_in(selector, None);
    }

    /// Scans `selector`; `outer` is the compound it is an argument of
    /// (`:is()`, `:not()`, ...), whose element its subject compound
    /// also matches.
    fn scan_in(&mut self, selector: &Selector, outer: Option<&[Component]>) {
        // Compounds with `:has()` (components are stored right to left,
        // compounds separated by combinators; the subject compound first).
        for (i, compound) in selector
            .components
            .split(|c| matches!(c, Component::Combinator(_)))
            .enumerate()
        {
            for c in compound {
                if let Component::Has(relative) = c {
                    let keyed = compound.iter().any(|c| {
                        matches!(
                            c,
                            Component::Id(_) | Component::Class(_) | Component::LocalName { .. }
                        )
                    });
                    match outer {
                        Some(o) if !keyed && i == 0 => self.has.add(o, compound, relative),
                        _ => self.has.add(compound, compound, relative),
                    }
                    for r in relative.iter() {
                        self.scan(&r.selector);
                    }
                }
            }
        }
        for compound in selector
            .components
            .split(|c| matches!(c, Component::Combinator(_)))
        {
            for c in compound {
                match c {
                    Component::Is(list) | Component::Where(list) | Component::Not(list) => {
                        for s in list.iter() {
                            self.scan_in(s, Some(compound));
                        }
                    }
                    // Other elements than the compound's.
                    Component::HostContext(list)
                    | Component::Slotted(list)
                    | Component::Host(Some(list)) => {
                        for s in list.iter() {
                            self.scan_in(s, None);
                        }
                    }
                    _ => {}
                }
            }
        }
        for c in &selector.components {
            match c {
                Component::Combinator(Combinator::NextSibling | Combinator::LaterSibling)
                | Component::Nth(_)
                | Component::OnlyChild
                | Component::OnlyOfType => self.siblings = true,
                Component::Empty => self.empty = true,
                Component::Dir(_) => self.dir = true,
                Component::Valid | Component::Invalid | Component::Default => {
                    self.validity = true;
                }
                _ => {}
            }
        }
    }

    fn of(data: &CascadeData) -> SelectorFeatures {
        let mut f = SelectorFeatures::default();
        for map in [
            &data.primary,
            &data.host,
            &data.slotted,
            &data.before,
            &data.after,
            &data.marker,
            &data.selection,
            &data.backdrop,
        ] {
            for entry in &map.entries {
                f.scan(entry.selector());
            }
        }
        f
    }
}

fn origin_index(o: Origin) -> usize {
    match o {
        Origin::UserAgent => 0,
        Origin::User => 1,
        Origin::Author => 2,
    }
}

struct Collector<'a> {
    data: CascadeData,
    media: &'a MediaContext,
    quirks: bool,
    order: u32,
    /// The `@container` rules enclosing the rules being added.
    containers: Vec<Arc<crate::container::ContainerCondition>>,
}

impl Collector<'_> {
    fn add_sheet(&mut self, sheet: &Stylesheet, origin: Origin, layer: usize, depth: u32) {
        self.add_rules(&sheet.rules, sheet, origin, layer, depth);
    }

    fn add_rules(
        &mut self,
        rules: &[CssRule],
        sheet: &Stylesheet,
        origin: Origin,
        layer: usize,
        depth: u32,
    ) {
        for rule in rules {
            match rule {
                CssRule::Style(sr) => {
                    self.order += 1;
                    if !sr.block.declarations.is_empty() {
                        for (index, sel) in sr.selectors.iter().enumerate() {
                            let map = match sel.pseudo_element {
                                None if sel.is_slotted() => &mut self.data.slotted,
                                None if sel.targets_host() => &mut self.data.host,
                                None => &mut self.data.primary,
                                Some(PseudoElement::Before) => &mut self.data.before,
                                Some(PseudoElement::After) => &mut self.data.after,
                                Some(PseudoElement::Marker) => &mut self.data.marker,
                                Some(PseudoElement::Selection) => &mut self.data.selection,
                                Some(PseudoElement::Backdrop) => &mut self.data.backdrop,
                                Some(PseudoElement::Unsupported) => continue,
                            };
                            map.insert(
                                RuleEntry {
                                    selectors: sr.selectors.clone(),
                                    index,
                                    hashes: ancestor_hashes(sel),
                                    block: sr.block.clone(),
                                    origin,
                                    layer,
                                    order: self.order,
                                    containers: (!self.containers.is_empty())
                                        .then(|| self.containers.clone().into()),
                                },
                                self.quirks,
                            );
                        }
                    }
                    self.add_rules(&sr.children, sheet, origin, layer, depth);
                }
                CssRule::Media(mq, rules) => {
                    if mq.evaluate(self.media) {
                        self.add_rules(rules, sheet, origin, layer, depth);
                    }
                }
                CssRule::Container(cond, rules) => {
                    self.data.has_container_rules = true;
                    self.containers.push(cond.clone());
                    self.add_rules(rules, sheet, origin, layer, depth);
                    self.containers.pop();
                }
                CssRule::Supports(ok, rules) => {
                    if *ok {
                        self.add_rules(rules, sheet, origin, layer, depth);
                    }
                }
                CssRule::LayerBlock(name, rules) => {
                    let l = self.data.layers[origin_index(origin)].resolve(layer, name);
                    self.add_rules(rules, sheet, origin, l, depth);
                }
                CssRule::LayerStatement(names) => {
                    for n in names {
                        self.data.layers[origin_index(origin)].resolve(layer, n);
                    }
                }
                CssRule::Import(i) => {
                    let Some(import) = sheet.imports.get(*i) else {
                        continue;
                    };
                    self.add_import(import, origin, layer, depth);
                }
                CssRule::FontFace(i) => {
                    if let Some(f) = sheet.font_faces.get(*i) {
                        self.data.font_faces.push(f.clone());
                    }
                }
                CssRule::Keyframes(k) => {
                    self.data.keyframes.insert(k.name.clone(), k.clone());
                }
            }
        }
    }

    fn add_import(&mut self, import: &ImportRule, origin: Origin, layer: usize, depth: u32) {
        if depth > 16 || !import.supports || !import.media.evaluate(self.media) {
            return;
        }
        let layer = match &import.layer {
            Some(name) => self.data.layers[origin_index(origin)].resolve(layer, name),
            None => layer,
        };
        if let Some(sheet) = &import.stylesheet {
            self.add_sheet(sheet, origin, layer, depth + 1);
        }
    }
}

/// Inputs for one style resolution.
#[derive(Debug, Clone, Copy)]
pub struct ResolveOptions<'a> {
    /// Dynamic element state (`:hover`, `:focus`, …).
    pub state: &'a dyn ElementStateProvider,
    /// Whether scripting is enabled (`@media (scripting)`); defaults to
    /// the document's scripting flag.
    pub scripting: Option<bool>,
    /// The document timeline running CSS animations and transitions. Without
    /// one, finished fill-forwards animations apply their final keyframe.
    pub timeline: Option<&'a std::cell::RefCell<crate::timeline::Timeline>>,
    /// Content-box sizes (width, height) of the size containers from the
    /// last layout, for `@container` queries and `cq*` units.
    pub container_sizes: Option<&'a HashMap<NodeId, (f32, f32)>>,
}

impl Default for ResolveOptions<'_> {
    fn default() -> Self {
        ResolveOptions {
            state: &NoElementState,
            scripting: None,
            timeline: None,
            container_sizes: None,
        }
    }
}

/// A stylesheet in the document, for the embedder (to fetch `@import`s and
/// fonts).
#[derive(Debug, Clone)]
pub struct DocumentStylesheet {
    /// The `<style>` or `<link>` element.
    pub owner: NodeId,
    /// The parsed sheet.
    pub sheet: Arc<Stylesheet>,
}

fn hash_str(s: &str) -> u64 {
    let mut h = DefaultHasher::new();
    s.hash(&mut h);
    h.finish()
}

impl Stylist {
    /// A stylist with the built-in UA stylesheet.
    pub fn new() -> Self {
        Stylist {
            ua: Arc::new(Stylesheet::parse(UA_STYLESHEET, Origin::UserAgent, None)),
            quirks: Arc::new(Stylesheet::parse(
                QUIRKS_STYLESHEET,
                Origin::UserAgent,
                None,
            )),
            user: Vec::new(),
            external: Vec::new(),
            style_cache: HashMap::new(),
            attr_cache: HashMap::new(),
            hint_cache: HashMap::new(),
            cascade_cache: None,
            shadow_cache: HashMap::new(),
        }
    }

    /// The UA stylesheet.
    pub fn ua_stylesheet(&self) -> &Arc<Stylesheet> {
        &self.ua
    }

    /// Adds a user stylesheet.
    pub fn add_user_stylesheet(&mut self, text: &str, base_url: Option<&str>) -> Arc<Stylesheet> {
        let sheet = Arc::new(Stylesheet::parse(text, Origin::User, base_url));
        self.user.push(sheet.clone());
        sheet
    }

    /// Sets (or replaces) the stylesheet loaded for a `<link rel=stylesheet>`
    /// element. It takes effect at the position of `owner` in document
    /// order. Returns the parsed sheet (so its `@import`s can be fetched and
    /// attached with [`Stylist::set_external_stylesheet_parsed`]).
    pub fn set_external_stylesheet(
        &mut self,
        owner: NodeId,
        text: &str,
        base_url: Option<&str>,
    ) -> Arc<Stylesheet> {
        let sheet = Arc::new(Stylesheet::parse(text, Origin::Author, base_url));
        self.set_external_stylesheet_parsed(owner, sheet.clone());
        sheet
    }

    /// Like [`Stylist::set_external_stylesheet`], with an already parsed sheet
    /// (e.g. after attaching its imports with [`Stylesheet::set_import`]).
    pub fn set_external_stylesheet_parsed(&mut self, owner: NodeId, sheet: Arc<Stylesheet>) {
        match self.external.iter_mut().find(|e| e.owner == owner) {
            Some(e) => e.sheet = sheet,
            None => self.external.push(ExternalSheet { owner, sheet }),
        }
    }

    /// Removes the stylesheet of a `<link>` element.
    pub fn remove_external_stylesheet(&mut self, owner: NodeId) {
        self.external.retain(|e| e.owner != owner);
    }

    /// Replaces the parsed sheet of a `<style>` element (e.g. after its
    /// `@import`s were attached). Keyed by the element's text content.
    pub fn set_style_element_sheet(&mut self, text: &str, sheet: Arc<Stylesheet>) {
        self.style_cache.insert(hash_str(text), sheet);
    }

    fn style_sheet_for_text(&mut self, text: &str) -> Arc<Stylesheet> {
        let h = hash_str(text);
        self.style_cache
            .entry(h)
            .or_insert_with(|| Arc::new(Stylesheet::parse(text, Origin::Author, None)))
            .clone()
    }

    /// The document's author stylesheets in order: `<style>` elements and
    /// `<link>` elements whose sheet was set. `<link rel=stylesheet>`
    /// elements without a sheet yet are skipped.
    pub fn document_stylesheets(&mut self, dom: &Dom, document: NodeId) -> Vec<DocumentStylesheet> {
        let mut out = Vec::new();
        for n in dom.descendants(document) {
            let Some(e) = dom.element(n) else { continue };
            if e.namespace == Some(Namespace::Html) || e.namespace == Some(Namespace::Svg) {
                match &*e.local_name {
                    "style" => {
                        if let Some(t) = e.attribute_ns(None, "type")
                            && !t.is_empty()
                            && !t.eq_ignore_ascii_case("text/css")
                        {
                            continue;
                        }
                        let text: String = dom
                            .children(n)
                            .filter_map(|c| {
                                dom.character_data(c)
                                    .filter(|_| matches!(dom.data(c), NodeData::Text(_)))
                            })
                            .collect();
                        // A sheet modified through the CSSOM (`insertRule`).
                        let sheet = match dom.style_cssom_text(n, &text) {
                            Some(cssom) => self.style_sheet_for_text(cssom),
                            None => self.style_sheet_for_text(&text),
                        };
                        out.push(DocumentStylesheet { owner: n, sheet });
                    }
                    "link" => {
                        if let Some(ext) = self.external.iter().find(|x| x.owner == n) {
                            out.push(DocumentStylesheet {
                                owner: n,
                                sheet: ext.sheet.clone(),
                            });
                        }
                    }
                    _ => {}
                }
            }
        }
        out
    }

    /// `@font-face` rules that apply to the document for `device`.
    pub fn font_faces(
        &mut self,
        dom: &Dom,
        document: NodeId,
        device: &Device,
    ) -> Vec<FontFaceRule> {
        let media = MediaContext {
            device: *device,
            scripting: dom.scripting_enabled(document),
        };
        self.collect(dom, document, &media, false)
            .font_faces
            .clone()
    }

    fn collect(
        &mut self,
        dom: &Dom,
        document: NodeId,
        media: &MediaContext,
        quirks: bool,
    ) -> Arc<CascadeData> {
        // The author sheets that apply, in order.
        let mut sheets = Vec::new();
        for ds in self.document_stylesheets(dom, document) {
            // The owner's `media` attribute.
            if let Some(m) = dom
                .element(ds.owner)
                .and_then(|e| e.attribute_ns(None, "media"))
                && !MediaQueryList::parse_str(m).evaluate(media)
            {
                continue;
            }
            if let Some(e) = dom.element(ds.owner)
                && (e.attribute_ns(None, "disabled").is_some() && e.is_html("link"))
            {
                continue;
            }
            sheets.push(ds.sheet);
        }
        for text in dom.adopted_style_sheets(document) {
            sheets.push(self.style_sheet_for_text(text));
        }
        if let Some(c) = &self.cascade_cache
            && c.media == *media
            && c.quirks == quirks
            && c.sheets.len() == sheets.len()
            && c.sheets.iter().zip(&sheets).all(|(a, b)| Arc::ptr_eq(a, b))
        {
            return c.data.clone();
        }
        let data = Arc::new(self.build_cascade(&sheets, media, quirks));
        self.cascade_cache = Some(CachedCascade {
            sheets,
            media: *media,
            quirks,
            data: data.clone(),
        });
        data
    }

    /// Builds the rule maps of the UA, user and `author` sheets.
    fn build_cascade(
        &self,
        author: &[Arc<Stylesheet>],
        media: &MediaContext,
        quirks: bool,
    ) -> CascadeData {
        let mut c = Collector {
            data: CascadeData {
                layers: [
                    LayerRegistry::new(),
                    LayerRegistry::new(),
                    LayerRegistry::new(),
                ],
                ..Default::default()
            },
            media,
            quirks,
            order: 0,
            containers: Vec::new(),
        };
        let ua = self.ua.clone();
        c.add_sheet(&ua, Origin::UserAgent, 0, 0);
        if quirks {
            let q = self.quirks.clone();
            c.add_sheet(&q, Origin::UserAgent, 0, 0);
        }
        for u in self.user.clone() {
            c.add_sheet(&u, Origin::User, 0, 0);
        }
        for sheet in author {
            c.add_sheet(sheet, Origin::Author, 0, 0);
        }
        for l in &mut c.data.layers {
            l.compute_ranks();
        }
        c.data.features = SelectorFeatures::of(&c.data);
        c.data
    }

    /// The author rules of shadow tree `root`: its `<style>` elements (and
    /// `<link>` sheets set by the embedder), in tree order, then its
    /// adopted sheets. Cached per shadow root while the same sheets apply.
    fn collect_shadow(
        &mut self,
        dom: &Dom,
        root: NodeId,
        media: &MediaContext,
        quirks: bool,
    ) -> Arc<CascadeData> {
        let mut sheets = Vec::new();
        for ds in self.document_stylesheets(dom, root) {
            if let Some(m) = dom
                .element(ds.owner)
                .and_then(|e| e.attribute_ns(None, "media"))
                && !MediaQueryList::parse_str(m).evaluate(media)
            {
                continue;
            }
            sheets.push(ds.sheet);
        }
        for text in dom.adopted_style_sheets(root) {
            sheets.push(self.style_sheet_for_text(text));
        }
        if let Some(c) = self.shadow_cache.get(&root)
            && c.media == *media
            && c.quirks == quirks
            && c.sheets.len() == sheets.len()
            && c.sheets.iter().zip(&sheets).all(|(a, b)| Arc::ptr_eq(a, b))
        {
            return c.data.clone();
        }
        let mut c = Collector {
            data: CascadeData {
                layers: [
                    LayerRegistry::new(),
                    LayerRegistry::new(),
                    LayerRegistry::new(),
                ],
                ..Default::default()
            },
            media,
            quirks,
            order: 0,
            containers: Vec::new(),
        };
        for sheet in &sheets {
            c.add_sheet(sheet, Origin::Author, 0, 0);
        }
        for l in &mut c.data.layers {
            l.compute_ranks();
        }
        c.data.features = SelectorFeatures::of(&c.data);
        let data = Arc::new(c.data);
        self.shadow_cache.insert(
            root,
            CachedCascade {
                sheets,
                media: *media,
                quirks,
                data: data.clone(),
            },
        );
        data
    }

    /// The rule maps of every shadow tree in `document`.
    fn shadow_cascades(
        &mut self,
        dom: &Dom,
        document: NodeId,
        media: &MediaContext,
        quirks: bool,
    ) -> Arc<ShadowCascades> {
        let mut shadow = ShadowCascades::new();
        if dom.has_shadow_roots() {
            for n in dom.shadow_including_descendants(document) {
                if dom.is_shadow_root(n) {
                    let d = self.collect_shadow(dom, n, media, quirks);
                    shadow.insert(n, d);
                }
            }
        }
        if self.shadow_cache.len() > shadow.len() {
            // Shadow trees of other documents may share the stylist (frames
            // do not), so only drop roots that no longer exist.
            self.shadow_cache
                .retain(|r, _| dom.contains(*r) && dom.is_shadow_root(*r));
        }
        Arc::new(shadow)
    }

    /// Resolves styles for the whole document with no dynamic state.
    pub fn resolve(&mut self, dom: &Dom, document: NodeId, device: &Device) -> ComputedStyles {
        self.resolve_with(dom, document, device, ResolveOptions::default())
    }

    /// Incremental restyle hook (ENG-022): restyles `dirty` elements (and
    /// whatever depends on them) given the previous result. Currently a
    /// full resolve.
    pub fn restyle(
        &mut self,
        dom: &Dom,
        document: NodeId,
        device: &Device,
        _previous: ComputedStyles,
        _dirty: &[NodeId],
        options: ResolveOptions<'_>,
    ) -> ComputedStyles {
        self.resolve_with(dom, document, device, options)
    }

    /// Resolves styles for the whole document.
    pub fn resolve_with(
        &mut self,
        dom: &Dom,
        document: NodeId,
        device: &Device,
        options: ResolveOptions<'_>,
    ) -> ComputedStyles {
        let quirks = dom.contains(document)
            && matches!(dom.data(document), NodeData::Document(_))
            && dom.document_mode(document) == DocumentMode::Quirks;
        let scripting = options.scripting.unwrap_or_else(|| {
            dom.contains(document)
                && matches!(dom.data(document), NodeData::Document(_))
                && dom.scripting_enabled(document)
        });
        let media = MediaContext {
            device: *device,
            scripting,
        };
        let collect_span = trace::span(Category::Style, "Collect rules");
        let data = self.collect(dom, document, &media, quirks);
        drop(collect_span);
        let mut out = ComputedStyles {
            cascade: Some(data.clone()),
            ..ComputedStyles::default()
        };
        let Some(root) = (if matches!(dom.data(document), NodeData::Document(_)) {
            dom.document_element(document)
        } else {
            dom.element(document).map(|_| document)
        }) else {
            return out;
        };
        out.root = Some(root);
        // Shadow trees in the document get their own rule maps.
        let shadow_span = trace::span(Category::Style, "Shadow tree rule maps");
        let shadow = self.shadow_cascades(dom, document, &media, quirks);
        drop(shadow_span);
        out.shadow = shadow.clone();
        let mctx = MatchingContext::new(dom, quirks, options.state);
        let mut resolver = Resolver {
            stylist: self,
            shadow: &shadow,
            data: &data,
            mctx: &mctx,
            device,
            filter: AncestorFilter::new(),
            share: HashMap::new(),
            candidates: Vec::new(),
            timeline: options.timeline,
            container_sizes: options.container_sizes,
            containers: Vec::new(),
        };
        if let Some(t) = options.timeline {
            t.borrow_mut().begin_resolve();
        }
        let span = MatchSpan::start("Match and cascade (all elements)");
        resolver.run(root, &mut out);
        span.end(resolver.share.len());
        out.distinct_styles = resolver.share.len();
        if matches!(dom.data(document), NodeData::Document(_)) {
            let _span = trace::span(Category::Style, ":has() matches (all elements)");
            out.has_matches = Arc::new(data.features.has.all_matches(&mctx, document));
        }
        if let Some(t) = options.timeline {
            t.borrow_mut().end_resolve();
        }
        out
    }
}

/// `RUSTOMIUM_TRACE_STYLE=1`: report why an incremental restyle falls back
/// to a full one.
fn fallback<T>(reason: &str) -> Option<T> {
    static TRACE: std::sync::LazyLock<bool> =
        std::sync::LazyLock::new(|| std::env::var_os("RUSTOMIUM_TRACE_STYLE").is_some());
    if *TRACE {
        eprintln!("rustomium-style: full restyle: {reason}");
    }
    if trace::enabled() {
        trace::instant(
            Category::Style,
            "Incremental restyle not possible",
            rustomium_base::trace_args![("reason", reason.to_owned())],
        );
    }
    None
}

thread_local! {
    /// `:has()` compounds evaluated by incremental restyles on this thread
    /// (tests check that invalidation stays near the changes).
    static HAS_EVALUATIONS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

/// `:has()` compounds evaluated by incremental restyles on this thread.
#[cfg(test)]
pub(crate) fn has_evaluations() -> u64 {
    HAS_EVALUATIONS.get()
}

/// Time spent matching selectors and computing values in one style pass,
/// for traces (counted only while tracing).
#[derive(Debug, Default, Clone, Copy)]
struct MatchCounters {
    elements: u64,
    shared: u64,
    match_ns: u64,
    cascade_ns: u64,
}

thread_local! {
    static COUNTERS: std::cell::Cell<MatchCounters> = const {
        std::cell::Cell::new(MatchCounters { elements: 0, shared: 0, match_ns: 0, cascade_ns: 0 })
    };
}

/// A traced matching and cascade pass: its span carries the counters.
struct MatchSpan(trace::Span);

impl MatchSpan {
    fn start(name: &'static str) -> MatchSpan {
        let span = trace::span(Category::Style, name);
        if span.is_recording() {
            COUNTERS.set(MatchCounters::default());
        }
        MatchSpan(span)
    }

    fn end(mut self, distinct: usize) {
        if self.0.is_recording() {
            let c = COUNTERS.get();
            self.0
                .arg("elements", c.elements)
                .arg("shared", c.shared)
                .arg("distinct_styles", distinct)
                .arg("matching_ms", c.match_ns as f64 / 1e6)
                .arg("cascade_ms", c.cascade_ns as f64 / 1e6);
        }
    }
}

/// Most logged DOM changes an incremental restyle takes on.
const MAX_INCREMENTAL_CHANGES: usize = 20_000;

impl Stylist {
    /// Restyles the document incrementally: `previous` are its styles at
    /// DOM version `since` (with the same device, stylesheets and options),
    /// and only the elements the DOM changes since then can affect are
    /// restyled. Answers `None` when that cannot be done exactly (the
    /// change log does not reach back, the root element changed, `:has()`
    /// in a shadow tree, ...): the caller then resolves everything with
    /// [`Stylist::resolve_with`].
    ///
    /// Shadow trees: a change inside one restyles that subtree (in the
    /// flat tree, so slotted elements inherit from their slots); changes
    /// that can move light-DOM children between slots (a host's children
    /// or their `slot` attributes, slots coming, going or renamed) and
    /// changed rule maps of a shadow tree restyle the whole host.
    /// Container queries: elements are restyled with the size containers
    /// of their ancestors (sizes of the last layout); when sizes change
    /// after a layout, [`Stylist::restyle_containers`] restyles what is
    /// inside the containers that changed.
    pub fn resolve_incremental(
        &mut self,
        dom: &Dom,
        document: NodeId,
        device: &Device,
        options: ResolveOptions<'_>,
        previous: &ComputedStyles,
        since: u64,
    ) -> Option<ComputedStyles> {
        let mut invalidation = trace::span(Category::Style, "Invalidation");
        let Some(changes) = dom.changes_since(since) else {
            return fallback("the change log does not reach back");
        };
        invalidation.arg("dom_changes", changes.len());
        if changes.len() > MAX_INCREMENTAL_CHANGES {
            return fallback("too many changes or not a document");
        }
        let env = self.incremental_env(dom, document, device, &options, previous)?;
        let IncrementalEnv {
            root,
            data,
            shadow,
            features,
            has_hosts,
            ..
        } = &env;
        let in_document =
            |n: NodeId| dom.contains(n) && dom.node_document(n) == document && dom.is_connected(n);
        // A host whose light-DOM children may be distributed differently.
        let host_of_slottable = |n: NodeId| dom.parent(n).filter(|&p| dom.shadow_root(p).is_some());
        // The host of the shadow tree of slot `n`.
        let host_of_slot = |n: NodeId| {
            if dom.is_slot(n) {
                dom.containing_shadow_root(n)
                    .and_then(|r| dom.shadow_host(r))
            } else {
                None
            }
        };
        // The elements whose subtrees are restyled.
        let mut roots: Vec<NodeId> = Vec::new();
        let add_children = |p: NodeId, roots: &mut Vec<NodeId>| {
            roots.extend(dom.children(p).filter(|&c| dom.element(c).is_some()));
        };
        for &(_, change) in changes {
            match change {
                DomChange::Data(n) | DomChange::Inserted(n) => {
                    if !in_document(n) {
                        continue;
                    }
                    if let Some(h) = host_of_slottable(n).or_else(|| host_of_slot(n)) {
                        roots.push(h);
                    }
                    if dom.element(n).is_some() {
                        roots.push(n);
                        if features.siblings
                            && let Some(p) = dom.parent_element(n)
                        {
                            add_children(p, &mut roots);
                        }
                    } else if features.empty
                        && let Some(p) = dom.parent_element(n)
                    {
                        roots.push(p);
                        // `:empty` of `p` may change what its siblings match.
                        if features.siblings
                            && let Some(g) = dom.parent_element(p)
                        {
                            add_children(g, &mut roots);
                        }
                    }
                }
                DomChange::Children(p) => {
                    if !in_document(p) {
                        continue;
                    }
                    if dom.shadow_root(p).is_some() {
                        // Light-DOM children came or went.
                        roots.push(p);
                    } else if let Some(sr) = dom.containing_shadow_root(p)
                        && let Some(h) = dom.shadow_host(sr)
                        && dom.first_child(h).is_some()
                    {
                        // A slot may have been removed from the shadow tree.
                        roots.push(h);
                    } else if dom.is_shadow_root(p)
                        && let Some(h) = dom.shadow_host(p)
                    {
                        // The shadow root's own children changed.
                        roots.push(h);
                    }
                    if dom.element(p).is_none() {
                        continue;
                    }
                    if features.siblings {
                        add_children(p, &mut roots);
                    }
                    if features.empty {
                        roots.push(p);
                        // `:empty` of `p` may change what its siblings match.
                        if features.siblings
                            && let Some(g) = dom.parent_element(p)
                        {
                            add_children(g, &mut roots);
                        }
                    }
                }
            }
        }
        if features.dir {
            // `:dir()` of an element with `dir=auto` (or a `<bdi>`) comes
            // from the text inside it.
            let auto = |e: &ElementData| match e.attribute_ns(None, "dir") {
                Some(d) => d.eq_ignore_ascii_case("auto"),
                None => e.is_html("bdi"),
            };
            let mut extra = Vec::new();
            for &(_, change) in changes {
                let (DomChange::Data(n) | DomChange::Inserted(n) | DomChange::Children(n)) = change;
                if !in_document(n) {
                    continue;
                }
                let mut at = if dom.element(n).is_some() {
                    Some(n)
                } else {
                    dom.parent_element(n)
                };
                while let Some(a) = at {
                    if dom.element(a).is_some_and(auto) {
                        extra.push(a);
                    }
                    at = dom.parent_element(a);
                }
            }
            roots.extend(extra);
        }
        let quirks = dom.document_mode(document) == DocumentMode::Quirks;
        let mctx = MatchingContext::new(dom, quirks, options.state);
        let mut has_matches = previous.has_matches.clone();
        if !data.features.has.is_empty() {
            let mut span = trace::span(Category::Style, ":has() invalidation");
            // The elements a `:has()` compound may match whose descendants
            // (or later siblings) changed: restyled where a compound's
            // match changed.
            let has = &data.features.has;
            let mut candidates = Vec::new();
            // Candidates with their distance above the nearest change
            // (compounds that only look a few levels down skip the farther
            // ones). Ancestors already walked at that distance or closer
            // (with their ancestors and previous siblings) end the walk.
            let mut walked: crate::fxhash::FxHashMap<NodeId, usize> = Default::default();
            for &(_, change) in changes {
                let (DomChange::Data(n) | DomChange::Inserted(n) | DomChange::Children(n)) = change;
                if !in_document(n) {
                    continue;
                }
                let mut at = if dom.element(n).is_some() {
                    Some(n)
                } else {
                    dom.parent_element(n)
                };
                let mut distance = 0;
                while let Some(a) = at {
                    if walked.get(&a).is_some_and(|&d| d <= distance) {
                        break;
                    }
                    walked.insert(a, distance);
                    if dom.element(a).is_some_and(|e| has.may_match(e)) {
                        candidates.push((a, distance));
                    }
                    if has.siblings {
                        let mut prev = dom.previous_sibling(a);
                        while let Some(p) = prev {
                            if dom.element(p).is_some_and(|e| has.may_match(e)) {
                                candidates.push((p, distance));
                            }
                            prev = dom.previous_sibling(p);
                        }
                    }
                    at = dom.parent_element(a);
                    distance += 1;
                }
            }
            // Nearest distance first, so each candidate is checked once at
            // its smallest distance.
            candidates.sort_by_key(|&(_, d)| d);
            span.arg("walked", walked.len())
                .arg("candidates", candidates.len());
            let mut checked = crate::fxhash::FxHashSet::default();
            let updated = Arc::make_mut(&mut has_matches);
            let mut evaluated = 0u64;
            for (a, distance) in candidates {
                if !checked.insert(a) {
                    continue;
                }
                let Some(e) = dom.element(a) else { continue };
                let mut changed = false;
                for (i, (key, sel)) in has.compounds.iter().enumerate() {
                    if !key.matches(e) || has.reach[i].is_some_and(|r| r < distance) {
                        continue;
                    }
                    evaluated += 1;
                    let matched = mctx.matches(sel, a);
                    if matched != updated.contains(&(i, a)) {
                        changed = true;
                        if matched {
                            updated.insert((i, a));
                        } else {
                            updated.remove(&(i, a));
                        }
                    }
                }
                if changed {
                    roots.push(a);
                    // `a:has(…) + b` / `a:has(…) ~ b`: later siblings too.
                    if features.siblings
                        && let Some(g) = dom.parent_element(a)
                    {
                        add_children(g, &mut roots);
                    }
                }
            }
            HAS_EVALUATIONS.set(HAS_EVALUATIONS.get() + evaluated);
            span.arg("checked", checked.len())
                .arg("evaluated", evaluated)
                .arg("compounds", has.compounds.len())
                .arg("any", has.any);
        }
        if features.validity {
            // A form or fieldset matches `:valid` / `:invalid` from its
            // descendants.
            let extra: Vec<NodeId> = roots
                .iter()
                .flat_map(|&r| dom.ancestors(r))
                .filter(|&a| {
                    dom.element(a)
                        .is_some_and(|e| e.is_html("form") || e.is_html("fieldset"))
                })
                .collect();
            roots.extend(extra);
        }
        // Shadow trees whose rule maps changed (or that are new: attaching
        // a shadow root is not in the change log).
        for (sr, d) in shadow.iter() {
            if previous.shadow.get(sr).is_none_or(|p| !Arc::ptr_eq(p, d))
                && let Some(h) = dom.shadow_host(*sr)
                && in_document(h)
            {
                roots.push(h);
            }
        }
        if !has_hosts.is_empty() {
            // `:has()` in shadow trees: the hosts around each change.
            for &(_, change) in changes {
                let (DomChange::Data(n) | DomChange::Inserted(n) | DomChange::Children(n)) = change;
                if !in_document(n) {
                    continue;
                }
                let mut at = Some(n);
                for _ in 0..100_000 {
                    let Some(a) = at else { break };
                    if has_hosts.contains(&a) {
                        roots.push(a);
                    }
                    at = dom.parent(a).or_else(|| dom.shadow_host(a));
                }
            }
        }
        if roots.contains(root) {
            return fallback("the root element changed");
        }
        invalidation.arg("roots", roots.len());
        drop(invalidation);
        self.restyle_roots(dom, device, options, previous, env, has_matches, roots)
    }

    /// Restyles what is inside the size containers `containers` (whose
    /// sizes changed since `previous` was resolved; `options` carry the new
    /// sizes): their flat-tree descendants, whose `@container` rules and
    /// `cq*` units may now resolve differently. `None` when this cannot be
    /// done exactly (the caller resolves everything).
    pub fn restyle_containers(
        &mut self,
        dom: &Dom,
        document: NodeId,
        device: &Device,
        options: ResolveOptions<'_>,
        previous: &ComputedStyles,
        containers: &[NodeId],
    ) -> Option<ComputedStyles> {
        let env = self.incremental_env(dom, document, device, &options, previous)?;
        if env.shadow.len() != previous.shadow.len()
            || env
                .shadow
                .iter()
                .any(|(r, d)| previous.shadow.get(r).is_none_or(|p| !Arc::ptr_eq(p, d)))
        {
            return fallback("shadow rule maps changed");
        }
        // (A container's own style does not depend on its size.)
        let mut roots = Vec::new();
        for &c in containers {
            if !dom.contains(c) || !dom.is_connected(c) || previous.element_styles(c).is_none() {
                continue;
            }
            roots.extend(
                dom.flat_tree_children(c)
                    .into_iter()
                    .filter(|&k| dom.element(k).is_some()),
            );
        }
        let has_matches = previous.has_matches.clone();
        self.restyle_roots(dom, device, options, previous, env, has_matches, roots)
    }

    /// The checks and rule maps of an incremental restyle.
    fn incremental_env(
        &mut self,
        dom: &Dom,
        document: NodeId,
        device: &Device,
        options: &ResolveOptions<'_>,
        previous: &ComputedStyles,
    ) -> Option<IncrementalEnv> {
        if !dom.contains(document) || !matches!(dom.data(document), NodeData::Document(_)) {
            return fallback("too many changes or not a document");
        }
        let root = dom.document_element(document)?;
        if previous.root != Some(root) {
            return fallback("new root element");
        }
        let quirks = dom.document_mode(document) == DocumentMode::Quirks;
        let scripting = options
            .scripting
            .unwrap_or_else(|| dom.scripting_enabled(document));
        let media = MediaContext {
            device: *device,
            scripting,
        };
        let collect_span = trace::span(Category::Style, "Collect rules");
        let data = self.collect(dom, document, &media, quirks);
        drop(collect_span);
        if !previous
            .cascade
            .as_ref()
            .is_some_and(|c| Arc::ptr_eq(c, &data))
        {
            return fallback("rule maps changed");
        }
        let shadow_span = trace::span(Category::Style, "Shadow tree rule maps");
        let shadow = self.shadow_cascades(dom, document, &media, quirks);
        drop(shadow_span);
        let mut features = data.features.clone();
        let mut has_hosts = std::collections::HashSet::new();
        for (r, d) in shadow.iter() {
            if !d.features.has.is_empty()
                && let Some(h) = dom.shadow_host(*r)
            {
                has_hosts.insert(h);
            }
            features.siblings |= d.features.siblings;
            features.empty |= d.features.empty;
            features.dir |= d.features.dir;
            features.validity |= d.features.validity;
        }
        Some(IncrementalEnv {
            root,
            quirks,
            data,
            shadow,
            features,
            has_hosts,
        })
    }

    /// Restyles the subtrees (in the flat tree) of `roots`, starting from
    /// `previous`.
    #[allow(clippy::too_many_arguments)]
    fn restyle_roots(
        &mut self,
        dom: &Dom,
        device: &Device,
        options: ResolveOptions<'_>,
        previous: &ComputedStyles,
        env: IncrementalEnv,
        has_matches: Arc<HasMatches>,
        mut roots: Vec<NodeId>,
    ) -> Option<ComputedStyles> {
        let IncrementalEnv {
            root,
            quirks,
            data,
            shadow,
            ..
        } = env;
        if dom.has_shadow_roots() {
            // A subtree of a shadow tree with slots of that tree: elements
            // assigned to them are outside the subtree in the DOM, and must
            // lose their styles if they leave it. Restyle the host instead.
            for r in &mut roots {
                for _ in 0..64 {
                    let Some(h) = dom
                        .containing_shadow_root(*r)
                        .and_then(|sr| dom.shadow_host(sr))
                    else {
                        break;
                    };
                    if dom.descendants(*r).any(|d| dom.is_slot(d)) || dom.is_slot(*r) {
                        *r = h;
                    } else {
                        break;
                    }
                }
            }
        }
        if roots.contains(&root) {
            return fallback("the root element changed");
        }
        // Flat-tree ancestors (`None`: not in the flat tree).
        let mut seen = std::collections::HashSet::new();
        roots.retain(|&r| seen.insert(r));
        let ancestry: Vec<(NodeId, Option<Vec<NodeId>>)> =
            roots.iter().map(|&r| (r, flat_ancestors(dom, r))).collect();
        // Outermost roots only.
        let set: std::collections::HashSet<NodeId> = roots.iter().copied().collect();
        let ancestry: Vec<(NodeId, Option<Vec<NodeId>>)> = ancestry
            .into_iter()
            .filter(|(_, a)| {
                a.as_ref()
                    .is_none_or(|a| !a.iter().any(|x| set.contains(x)))
            })
            .collect();

        let mctx = MatchingContext::new(dom, quirks, options.state);
        let mut out = previous.clone();
        out.cascade = Some(data.clone());
        out.has_matches = has_matches;
        out.shadow = shadow.clone();
        let root_style = out.element_styles(root)?.primary.clone();
        let root_font = root_style.font.size;
        let ctx_root = (root_font, root_style.line_height_px(root_font * 1.2));
        let mut resolver = Resolver {
            stylist: self,
            shadow: &shadow,
            data: &data,
            mctx: &mctx,
            device,
            filter: AncestorFilter::new(),
            share: HashMap::new(),
            candidates: Vec::new(),
            timeline: options.timeline,
            container_sizes: options.container_sizes,
            containers: Vec::new(),
        };
        let remove_subtree = |out: &mut ComputedStyles, r: NodeId| {
            if dom.has_shadow_roots() {
                for d in dom.shadow_including_descendants(r) {
                    out.remove(d);
                }
            } else {
                for d in dom.descendants(r) {
                    out.remove(d);
                }
                out.remove(r);
            }
        };
        // Check every root before changing anything.
        let mut work: Vec<(NodeId, Vec<NodeId>)> = Vec::new();
        for (r, ancestors) in ancestry {
            let Some(ancestors) = ancestors else {
                // Not in the flat tree (an unassigned light-DOM child): no
                // styles.
                remove_subtree(&mut out, r);
                continue;
            };
            // Ancestors inside a `display: none` subtree have no styles:
            // only a missing style above every hidden ancestor is unexpected.
            let mut hidden = false;
            let mut missing = false;
            for &a in &ancestors {
                match out.element_styles(a) {
                    None => missing = true,
                    Some(styles) => hidden |= styles.primary.display == Display::None,
                }
            }
            if missing && !hidden {
                if trace::enabled() {
                    let describe = |n: NodeId| {
                        dom.element(n).map_or_else(
                            || format!("{n:?}"),
                            |e| {
                                format!(
                                    "<{} class={:?}>",
                                    e.local_name,
                                    e.attribute_ns(None, "class").unwrap_or("")
                                )
                            },
                        )
                    };
                    let first = ancestors
                        .iter()
                        .position(|&a| out.element_styles(a).is_none());
                    trace::instant(
                        Category::Style,
                        "Ancestor without styles",
                        rustomium_base::trace_args![
                            ("root", describe(r)),
                            (
                                "ancestor",
                                first.map(|i| describe(ancestors[i])).unwrap_or_default()
                            ),
                            ("depth", first.unwrap_or(0)),
                            ("ancestors", ancestors.len()),
                            ("root_had_styles", previous.element_styles(r).is_some()),
                        ],
                    );
                }
                return fallback("an ancestor without styles");
            }
            if hidden {
                // Unrendered subtrees keep no styles, except where SVG
                // elements can still be used (see `Resolver::run`).
                let svg =
                    |n: NodeId| dom.element(n).map(|e| &e.namespace) == Some(&Some(Namespace::Svg));
                // A full restyle also styles everything under `display:
                // none` ancestors whose subtrees all contain SVG.
                let styled_anyway = ancestors
                    .iter()
                    .filter(|&&a| {
                        out.element_styles(a)
                            .is_some_and(|s| s.primary.display == Display::None)
                    })
                    .all(|&a| dom.descendants(a).any(svg));
                if svg(r) || dom.descendants(r).any(svg) || styled_anyway {
                    return fallback("SVG in a hidden subtree");
                }
                remove_subtree(&mut out, r);
                continue;
            }
            work.push((r, ancestors));
        }
        if let Some(t) = options.timeline {
            t.borrow_mut().begin_resolve();
        }
        let span = MatchSpan::start("Match and cascade (restyled subtrees)");
        let subtrees = work.len();
        for (r, ancestors) in work {
            // The size containers around the subtree, outermost first.
            resolver.containers.clear();
            for &a in ancestors.iter().rev() {
                if let Some(s) = out.element_styles(a) {
                    let style = s.primary.clone();
                    resolver.enter_container(a, &style);
                }
            }
            resolver.restyle_subtree(r, &ancestors, &mut out, ctx_root);
        }
        if span.0.is_recording() {
            let mut span = span;
            span.0.arg("subtrees", subtrees);
            span.end(resolver.share.len());
        }
        out.distinct_styles = out.distinct_styles.max(resolver.share.len());
        if let Some(t) = options.timeline {
            // Elements outside the restyled subtrees keep their animations.
            t.borrow_mut().end_partial_resolve(&|n: NodeId| {
                out.element_styles(n).is_some() && dom.contains(n) && dom.is_connected(n)
            });
        }
        Some(out)
    }
}

/// What [`Stylist::incremental_env`] found.
struct IncrementalEnv {
    root: NodeId,
    quirks: bool,
    data: Arc<CascadeData>,
    shadow: Arc<ShadowCascades>,
    /// The document's and the shadow trees' selector features together
    /// (`has` is the document's; see `has_hosts`).
    features: SelectorFeatures,
    /// Hosts whose shadow tree has `:has()` rules: any change inside them
    /// (shadow tree or light DOM) restyles the whole host.
    has_hosts: std::collections::HashSet<NodeId>,
}

/// The flat-tree ancestor elements of `n`, nearest first (the parents its
/// styles inherit from), or `None` if `n` is not in the flat tree of its
/// document (an unassigned light-DOM child, fallback content of a slot
/// with assigned nodes, or a disconnected node).
fn flat_ancestors(dom: &Dom, n: NodeId) -> Option<Vec<NodeId>> {
    let mut out = Vec::new();
    let mut cur = n;
    for _ in 0..100_000 {
        match dom.flat_tree_parent(cur) {
            Some(p) => {
                if dom.element(p).is_some() {
                    out.push(p);
                }
                cur = p;
            }
            None => return matches!(dom.data(cur), NodeData::Document(_)).then_some(out),
        }
    }
    None
}

/// Sharing key: parent style, root flag, custom properties and matched blocks.
type ShareKey = (usize, usize, bool, usize, Vec<(usize, bool, CascadeKey)>);

struct Resolver<'a, 'd> {
    stylist: &'a mut Stylist,
    data: &'a CascadeData,
    /// Rule maps of the shadow trees, by shadow root.
    shadow: &'a ShadowCascades,
    mctx: &'a MatchingContext<'d>,
    device: &'a Device,
    filter: AncestorFilter,
    share: HashMap<ShareKey, (Arc<ComputedValues>, Arc<CustomProperties>)>,
    candidates: Vec<usize>,
    timeline: Option<&'a std::cell::RefCell<crate::timeline::Timeline>>,
    container_sizes: Option<&'a HashMap<NodeId, (f32, f32)>>,
    /// The size containers enclosing the element being styled, outermost
    /// first.
    containers: Vec<crate::container::ContainerInfo>,
}

/// Per-element traversal frame.
struct Frame {
    element: NodeId,
    style: Arc<ComputedValues>,
    custom: Arc<CustomProperties>,
}

/// The remaining flat-tree children of a traversal frame: DOM siblings, or
/// an explicit list for shadow hosts and slots with assigned nodes.
enum Kids {
    Siblings(Option<NodeId>),
    List(Vec<NodeId>, usize),
}

impl Kids {
    fn of(dom: &Dom, element: NodeId) -> Kids {
        if dom.has_shadow_roots() && dom.has_flat_tree_override(element) {
            Kids::List(dom.flat_tree_children(element), 0)
        } else {
            Kids::Siblings(dom.first_child(element))
        }
    }

    fn next(&mut self, dom: &Dom) -> Option<NodeId> {
        match self {
            Kids::Siblings(next) => {
                let c = (*next)?;
                *next = dom.next_sibling(c);
                Some(c)
            }
            Kids::List(list, i) => {
                let c = list.get(*i).copied()?;
                *i += 1;
                Some(c)
            }
        }
    }
}

impl<'a> Resolver<'a, '_> {
    fn run(&mut self, root: NodeId, out: &mut ComputedStyles) {
        let dom = self.mctx.dom;
        let initial = Arc::new(ComputedValues::initial());
        let empty_custom: Arc<CustomProperties> = Arc::new(CustomProperties::default());
        let root_styles = self.style_element(root, &initial, &empty_custom, true, None, 16.0, 19.2);
        let root_font = root_styles.0.primary.font.size;
        let root_lh = root_styles.0.primary.line_height_px(root_font * 1.2);
        let ctx_root = (root_font, root_lh);
        // Iterative DFS over the flat tree: (frame, children to visit).
        let mut stack: Vec<(Frame, Kids)> = Vec::new();
        let push = |stack: &mut Vec<(Frame, Kids)>,
                    filter: &mut AncestorFilter,
                    element: NodeId,
                    styles: &ElementStyles,
                    custom: Arc<CustomProperties>| {
            // Subtrees under `display: none` that contain SVG are still
            // styled: SVG elements can be rendered through `<use>`, or used
            // as paint servers, clip paths and masks (hidden icon sprites).
            if styles.primary.display == Display::None
                && !dom
                    .descendants(element)
                    .any(|d| dom.element(d).map(|e| &e.namespace) == Some(&Some(Namespace::Svg)))
            {
                return false;
            }
            if let Some(e) = dom.element(element) {
                filter.push(e);
            }
            stack.push((
                Frame {
                    element,
                    style: styles.primary.clone(),
                    custom,
                },
                Kids::of(dom, element),
            ));
            true
        };
        let (rs, rc) = root_styles;
        let custom_of_root = rc.clone();
        if push(&mut stack, &mut self.filter, root, &rs, rc) {
            self.enter_container(root, &rs.primary);
        }
        out.insert(root, rs, custom_of_root);
        while let Some((frame, kids)) = stack.last_mut() {
            let Some(child) = kids.next(dom) else {
                let (frame, _) = stack.pop().expect("non-empty");
                if let Some(e) = dom.element(frame.element) {
                    self.filter.pop(e);
                }
                if self
                    .containers
                    .last()
                    .is_some_and(|c| c.element == frame.element)
                {
                    self.containers.pop();
                }
                continue;
            };
            if dom.element(child).is_none() {
                continue;
            }
            let parent_style = frame.style.clone();
            let parent_custom = frame.custom.clone();
            // Blockification of flex/grid items looks through
            // `display: contents` ancestors to the parent box.
            let parent_display = Some(
                stack
                    .iter()
                    .rev()
                    .map(|(f, _)| f.style.display)
                    .find(|d| *d != Display::Contents)
                    .unwrap_or(parent_style.display),
            );
            let (styles, custom) = self.style_element(
                child,
                &parent_style,
                &parent_custom,
                false,
                parent_display,
                ctx_root.0,
                ctx_root.1,
            );
            if push(&mut stack, &mut self.filter, child, &styles, custom.clone()) {
                self.enter_container(child, &styles.primary);
            }
            out.insert(child, styles, custom);
        }
    }

    /// Restyles the subtree of `start` (an element whose ancestors keep
    /// their styles in `out`): an incremental restyle. `ancestors` are its
    /// ancestor elements, nearest first; the caller checked that they are
    /// all styled, rendered (no `display: none`) and no size containers.
    fn restyle_subtree(
        &mut self,
        start: NodeId,
        ancestors: &[NodeId],
        out: &mut ComputedStyles,
        ctx_root: (f32, f32),
    ) {
        let dom = self.mctx.dom;
        let Some(&parent) = ancestors.first() else {
            return;
        };
        let (Some(parent_styles), Some(parent_custom)) =
            (out.element_styles(parent), out.custom_of(parent))
        else {
            return;
        };
        let parent_style = parent_styles.primary.clone();
        let parent_custom = parent_custom.clone();
        // Displays of the ancestors, outermost first (blockification looks
        // through `display: contents`).
        let mut displays: Vec<Display> = ancestors
            .iter()
            .rev()
            .filter_map(|&a| out.element_styles(a).map(|s| s.primary.display))
            .collect();
        for &a in ancestors.iter().rev() {
            if let Some(e) = dom.element(a) {
                self.filter.push(e);
            }
        }
        // The old styles of the subtree go: elements that are no longer
        // rendered must not keep them.
        if dom.has_shadow_roots() {
            for d in dom.shadow_including_descendants(start) {
                out.remove(d);
            }
        } else {
            for d in dom.descendants(start) {
                out.remove(d);
            }
            out.remove(start);
        }
        let mut stack: Vec<(NodeId, Arc<ComputedValues>, Arc<CustomProperties>, Kids)> = Vec::new();
        let mut pending = Some((start, parent_style, parent_custom));
        loop {
            let (child, parent_style, parent_custom) = match pending.take() {
                Some(p) => p,
                None => {
                    let Some((_, style, custom, kids)) = stack.last_mut() else {
                        break;
                    };
                    let Some(c) = kids.next(dom) else {
                        let (element, ..) = stack.pop().expect("non-empty");
                        displays.pop();
                        if let Some(e) = dom.element(element) {
                            self.filter.pop(e);
                        }
                        if self.containers.last().is_some_and(|c| c.element == element) {
                            self.containers.pop();
                        }
                        continue;
                    };
                    if dom.element(c).is_none() {
                        continue;
                    }
                    (c, style.clone(), custom.clone())
                }
            };
            let parent_display = displays
                .iter()
                .rev()
                .copied()
                .find(|d| *d != Display::Contents)
                .or(Some(parent_style.display));
            let (styles, custom) = self.style_element(
                child,
                &parent_style,
                &parent_custom,
                false,
                parent_display,
                ctx_root.0,
                ctx_root.1,
            );
            let descend = styles.primary.display != Display::None
                || dom
                    .descendants(child)
                    .any(|d| dom.element(d).map(|e| &e.namespace) == Some(&Some(Namespace::Svg)));
            if descend {
                if let Some(e) = dom.element(child) {
                    self.filter.push(e);
                }
                displays.push(styles.primary.display);
                stack.push((
                    child,
                    styles.primary.clone(),
                    custom.clone(),
                    Kids::of(dom, child),
                ));
                self.enter_container(child, &styles.primary);
            }
            out.insert(child, styles, custom);
        }
        for &a in ancestors {
            if let Some(e) = dom.element(a) {
                self.filter.pop(e);
            }
        }
    }

    /// Records `element` as a query container for its descendants.
    fn enter_container(&mut self, element: NodeId, style: &ComputedValues) {
        if !style.container.ty.is_container() {
            return;
        }
        let size = self.container_sizes.and_then(|m| m.get(&element).copied());
        self.containers.push(crate::container::ContainerInfo {
            element,
            names: style.container.names.clone(),
            ty: style.container.ty,
            size,
        });
    }

    /// Sizes for `cq*` units: the nearest inline-size and block-size
    /// containers' content boxes.
    fn container_units(&self) -> (Option<f32>, Option<f32>) {
        let w = self
            .containers
            .iter()
            .rev()
            .find_map(|c| c.size.map(|s| s.0));
        let h = self
            .containers
            .iter()
            .rev()
            .filter(|c| c.ty == crate::container::ContainerType::Size)
            .find_map(|c| c.size.map(|s| s.1));
        (w, h)
    }

    /// Collects matching blocks from `map` (rules of a tree `depth` levels
    /// inside the element's own tree; author rules skipped with
    /// `ua_user_only`).
    fn collect_scoped<'m>(
        &mut self,
        map: &'m RuleMap,
        element: NodeId,
        e: &ElementData,
        out: &mut Vec<ApplicableBlock<'m>>,
        ua_user_only: bool,
        depth: u8,
    ) {
        self.candidates.clear();
        let is_root = self.mctx.dom.parent_element(element).is_none();
        map.candidates(e, self.mctx.quirks, is_root, &mut self.candidates);
        for &i in &self.candidates {
            let entry = &map.entries[i];
            if ua_user_only && entry.origin == Origin::Author {
                continue;
            }
            if !entry.hashes.iter().all(|&h| self.filter.may_contain(h)) {
                continue;
            }
            if !self.mctx.matches(entry.selector(), element) {
                continue;
            }
            if let Some(cs) = &entry.containers
                && !cs.iter().all(|c| c.matches(&self.containers))
            {
                continue;
            }
            let layers = &self.data.layers[origin_index(entry.origin)];
            let rank = layers.ranks.get(entry.layer).copied().unwrap_or(0);
            let (normal, important) = match entry.origin {
                Origin::UserAgent => (0, 5),
                Origin::User => (1, 4),
                Origin::Author => (2, 3),
            };
            let spec = entry.selector().specificity;
            out.push(ApplicableBlock {
                key: CascadeKey {
                    level: normal,
                    context: 255 - depth,
                    attached: false,
                    layer: rank,
                    specificity: spec,
                    order: entry.order,
                },
                block: &entry.block,
                important: false,
            });
            if entry.block.has_important() {
                out.push(ApplicableBlock {
                    key: CascadeKey {
                        level: important,
                        context: depth,
                        attached: false,
                        layer: u32::MAX - rank,
                        specificity: spec,
                        order: entry.order,
                    },
                    block: &entry.block,
                    important: true,
                });
            }
        }
    }

    /// Matching blocks of the primary style of `element`, respecting
    /// shadow tree scoping: the rules of its own tree (UA and user rules
    /// everywhere, author rules of the document or of its shadow tree),
    /// `:host` rules of its own shadow root and `::slotted()` rules of the
    /// slots it is assigned to.
    fn collect_tree_blocks<'m>(
        &mut self,
        element: NodeId,
        e: &ElementData,
        out: &mut Vec<ApplicableBlock<'m>>,
    ) where
        'a: 'm,
    {
        let data: &'a CascadeData = self.data;
        let shadow: &'a ShadowCascades = self.shadow;
        let dom = self.mctx.dom;
        if shadow.is_empty() {
            self.collect_scoped(&data.primary, element, e, out, false, 0);
            return;
        }
        let own = dom.containing_shadow_root(element);
        match own {
            None => self.collect_scoped(&data.primary, element, e, out, false, 0),
            Some(root) => {
                self.collect_scoped(&data.primary, element, e, out, true, 0);
                if let Some(sd) = shadow.get(&root) {
                    let saved = self.mctx.set_scope(Some(root));
                    self.collect_scoped(&sd.primary, element, e, out, false, 0);
                    self.mctx.set_scope(saved);
                }
            }
        }
        if let Some(root) = dom.shadow_root(element)
            && let Some(sd) = shadow.get(&root)
            && !sd.host.entries.is_empty()
        {
            let saved = self.mctx.set_scope(Some(root));
            self.collect_scoped(&sd.host, element, e, out, false, 1);
            self.mctx.set_scope(saved);
        }
        let mut cur = element;
        let mut depth = 1u8;
        while let Some(slot) = dom.assigned_slot(cur) {
            if let Some(root) = dom.containing_shadow_root(slot)
                && let Some(sd) = shadow.get(&root)
                && !sd.slotted.entries.is_empty()
            {
                let saved = self.mctx.set_scope(Some(root));
                self.collect_scoped(&sd.slotted, element, e, out, false, depth);
                self.mctx.set_scope(saved);
            }
            cur = slot;
            depth = depth.saturating_add(1);
            if depth > 32 {
                break;
            }
        }
    }

    /// Like [`Resolver::collect_tree_blocks`] for a pseudo-element
    /// (`doc_map` is the document's map for it).
    fn collect_pseudo_blocks<'m>(
        &mut self,
        doc_map: &'a RuleMap,
        kind: PseudoElement,
        element: NodeId,
        e: &ElementData,
        out: &mut Vec<ApplicableBlock<'m>>,
    ) where
        'a: 'm,
    {
        let shadow: &'a ShadowCascades = self.shadow;
        if shadow.is_empty() {
            self.collect_scoped(doc_map, element, e, out, false, 0);
            return;
        }
        let pick = |d: &'a CascadeData| -> &'a RuleMap {
            match kind {
                PseudoElement::Before => &d.before,
                PseudoElement::After => &d.after,
                PseudoElement::Selection => &d.selection,
                PseudoElement::Backdrop => &d.backdrop,
                _ => &d.marker,
            }
        };
        let dom = self.mctx.dom;
        match dom.containing_shadow_root(element) {
            None => self.collect_scoped(doc_map, element, e, out, false, 0),
            Some(root) => {
                self.collect_scoped(doc_map, element, e, out, true, 0);
                if let Some(sd) = shadow.get(&root) {
                    let saved = self.mctx.set_scope(Some(root));
                    self.collect_scoped(pick(sd), element, e, out, false, 0);
                    self.mctx.set_scope(saved);
                }
            }
        }
        if let Some(root) = dom.shadow_root(element)
            && let Some(sd) = shadow.get(&root)
        {
            let saved = self.mctx.set_scope(Some(root));
            self.collect_scoped(pick(sd), element, e, out, false, 1);
            self.mctx.set_scope(saved);
        }
    }

    /// The `@keyframes` rule `name` as seen from `element` (its shadow
    /// tree's rules first).
    fn keyframes_rule(&self, element: NodeId, name: &str) -> Option<Arc<KeyframesRule>> {
        let data: &CascadeData = self.data;
        self.mctx
            .dom
            .containing_shadow_root(element)
            .and_then(|r| self.shadow.get(&r))
            .and_then(|d| d.keyframes.get(name))
            .or_else(|| data.keyframes.get(name))
            .cloned()
    }

    /// Runs the element's animations on the timeline: `blocks` and
    /// `inputs` are its cascade (for computing keyframes).
    fn animate(
        &self,
        key: crate::timeline::AnimKey,
        base: Arc<ComputedValues>,
        blocks: &[ApplicableBlock<'_>],
        inputs: &ComputeInputs<'_>,
    ) -> Arc<ComputedValues> {
        let Some(tl) = self.timeline else {
            return base;
        };
        let mut tl = tl.borrow_mut();
        if !tl.wants(key, &base) {
            return base;
        }
        let lookup = |name: &str| self.keyframes_rule(key.0, name);
        let mut compute_kf = |extra: &[&DeclarationBlock]| -> Arc<ComputedValues> {
            let mut b: Vec<ApplicableBlock<'_>> = blocks.to_vec();
            let n = extra.len() as u32;
            for (i, x) in extra.iter().enumerate() {
                b.push(ApplicableBlock {
                    key: CascadeKey {
                        level: 2,
                        context: 255,
                        attached: true,
                        layer: u32::MAX,
                        specificity: u32::MAX,
                        order: u32::MAX - n + i as u32,
                    },
                    block: x,
                    important: false,
                });
            }
            b.sort_by_key(|b| b.key);
            Arc::new(compute(&b, inputs).0)
        };
        tl.resolve_element(key, &base, &lookup, &mut compute_kf)
    }

    /// The keyframe blocks that the element's finished animations leave
    /// applied (see [`crate::animation::Animation::final_offset`]), in
    /// increasing priority.
    fn animation_end_blocks(
        &self,
        element: NodeId,
        style: &ComputedValues,
    ) -> Vec<&'a DeclarationBlock> {
        let mut out = Vec::new();
        let data: &'a CascadeData = self.data;
        let shadow: &'a ShadowCascades = self.shadow;
        let shadow_root = self.mctx.dom.containing_shadow_root(element);
        for anim in style.animations.animations() {
            let Some(offset) = anim.final_offset() else {
                continue;
            };
            let rule = shadow_root
                .and_then(|r| shadow.get(&r))
                .and_then(|d| d.keyframes.get(&anim.name))
                .or_else(|| data.keyframes.get(&anim.name));
            if let Some(rule) = rule {
                out.extend(rule.blocks_at(offset).map(|b| &**b));
            }
        }
        out
    }

    #[allow(clippy::too_many_arguments)]
    fn style_element(
        &mut self,
        element: NodeId,
        parent: &Arc<ComputedValues>,
        parent_custom: &Arc<CustomProperties>,
        is_root: bool,
        parent_display: Option<Display>,
        root_font: f32,
        root_lh: f32,
    ) -> (ElementStyles, Arc<CustomProperties>) {
        let dom = self.mctx.dom;
        let Some(e) = dom.element(element) else {
            let primary = Arc::new(ComputedValues::inherited_from(parent));
            return (
                ElementStyles {
                    primary,
                    before: None,
                    after: None,
                    marker: None,
                    selection: None,
                    backdrop: None,
                },
                parent_custom.clone(),
            );
        };
        let data = self.data;
        let timed = trace::enabled().then(std::time::Instant::now);
        let mut blocks: Vec<ApplicableBlock<'_>> = Vec::new();
        self.collect_tree_blocks(element, e, &mut blocks);
        // Presentational hints (author level, below all author rules).
        let hints = self.presentational_hints(element, e);
        if let Some(h) = &hints {
            blocks.push(ApplicableBlock {
                key: CascadeKey {
                    level: 2,
                    context: 255,
                    attached: false,
                    layer: 0,
                    specificity: 0,
                    order: 0,
                },
                block: h,
                important: false,
            });
        }
        // The style attribute.
        let attr_block = e
            .attribute_ns(None, "style")
            .filter(|_| {
                matches!(
                    e.namespace,
                    Some(Namespace::Html | Namespace::Svg | Namespace::MathMl)
                )
            })
            .map(|text| {
                self.stylist
                    .attr_cache
                    .entry(text.to_owned())
                    .or_insert_with(|| Arc::new(DeclarationBlock::parse_style_attribute(text)))
                    .clone()
            });
        if let Some(b) = &attr_block {
            blocks.push(ApplicableBlock {
                key: CascadeKey {
                    level: 2,
                    context: 255,
                    attached: true,
                    layer: u32::MAX,
                    specificity: 0,
                    order: u32::MAX,
                },
                block: b,
                important: false,
            });
            if b.has_important() {
                blocks.push(ApplicableBlock {
                    key: CascadeKey {
                        level: 3,
                        context: 0,
                        attached: true,
                        layer: u32::MAX,
                        specificity: 0,
                        order: u32::MAX,
                    },
                    block: b,
                    important: true,
                });
            }
        }
        blocks.sort_by_key(|b| b.key);
        let key: ShareKey = (
            Arc::as_ptr(parent) as usize,
            self.containers
                .last()
                .map_or(0, |c| c.element.index() as usize + 1),
            is_root,
            Arc::as_ptr(parent_custom) as *const () as usize,
            blocks
                .iter()
                .map(|b| {
                    (
                        b.block as *const DeclarationBlock as usize,
                        b.important,
                        b.key,
                    )
                })
                .collect(),
        );
        let inputs = ComputeInputs {
            parent,
            parent_custom,
            root_font_size: if is_root { 16.0 } else { root_font },
            root_line_height: if is_root { 19.2 } else { root_lh },
            device: self.device,
            is_root,
            parent_display,
            dom,
            element,
            pseudo: None,
            container: self.container_units(),
        };
        let matched = timed.map(|t| (t, std::time::Instant::now()));
        let shared = matched.is_some() && self.share.contains_key(&key);
        let (mut primary, mut custom) = if let Some(hit) = self.share.get(&key) {
            hit.clone()
        } else {
            let (cv, custom) = compute(&blocks, &inputs);
            let v = (Arc::new(cv), custom);
            self.share.insert(key, v.clone());
            v
        };
        if let Some((start, matched)) = matched {
            let mut c = COUNTERS.get();
            c.elements += 1;
            c.shared += u64::from(shared);
            c.match_ns += (matched - start).as_nanos() as u64;
            c.cascade_ns += matched.elapsed().as_nanos() as u64;
            COUNTERS.set(c);
        }
        // CSS Animations and Transitions on the document timeline.
        if self.timeline.is_some() {
            primary = self.animate((element, None), primary, &blocks, &inputs);
        } else if primary.animations.has_names() {
            // Without a timeline, keyframes that persist after their
            // animation ends apply in the animation origin (above all
            // normal declarations).
            let extra = self.animation_end_blocks(element, &primary);
            if !extra.is_empty() {
                let n = extra.len() as u32;
                for (i, b) in extra.iter().enumerate() {
                    blocks.push(ApplicableBlock {
                        key: CascadeKey {
                            level: 2,
                            context: 255,
                            attached: true,
                            layer: u32::MAX,
                            specificity: u32::MAX,
                            order: u32::MAX - n + i as u32,
                        },
                        block: b,
                        important: false,
                    });
                }
                blocks.sort_by_key(|b| b.key);
                let (cv, c) = compute(&blocks, &inputs);
                primary = Arc::new(cv);
                custom = c;
            }
        }
        drop(blocks);

        // Pseudo-elements.
        let pseudo = |me: &mut Self, map: &'a RuleMap, kind: PseudoElement| {
            if (map.entries.is_empty() && me.shadow.is_empty()) || primary.display == Display::None
            {
                return None;
            }
            let mut pb: Vec<ApplicableBlock<'_>> = Vec::new();
            me.collect_pseudo_blocks(map, kind, element, e, &mut pb);
            if pb.is_empty() && kind != PseudoElement::Marker {
                return None;
            }
            pb.sort_by_key(|b| b.key);
            let inputs = ComputeInputs {
                parent: &primary,
                parent_custom: &custom,
                pseudo: Some(kind),
                is_root: false,
                parent_display: Some(primary.display),
                ..inputs
            };
            let (cv, _) = compute(&pb, &inputs);
            let cv = Arc::new(cv);
            if me.timeline.is_some() && matches!(kind, PseudoElement::Before | PseudoElement::After)
            {
                return Some(me.animate((element, Some(kind)), cv, &pb, &inputs));
            }
            Some(cv)
        };
        let gen_box = |s: Option<Arc<ComputedValues>>| {
            s.filter(|s| {
                !matches!(s.content, Content::Normal | Content::None) && s.display != Display::None
            })
        };
        let before = gen_box(pseudo(self, &data.before, PseudoElement::Before));
        let after = gen_box(pseudo(self, &data.after, PseudoElement::After));
        let is_list_item = matches!(
            primary.display,
            Display::Normal {
                list_item: true,
                ..
            }
        );
        let marker = if is_list_item {
            pseudo(self, &data.marker, PseudoElement::Marker)
                .or_else(|| Some(Arc::new(ComputedValues::inherited_from(&primary))))
        } else {
            None
        };
        let selection = pseudo(self, &data.selection, PseudoElement::Selection);
        let backdrop = if dom.in_top_layer(element) {
            pseudo(self, &data.backdrop, PseudoElement::Backdrop)
                .filter(|s| s.display != Display::None)
        } else {
            None
        };
        (
            ElementStyles {
                primary,
                before,
                after,
                marker,
                selection,
                backdrop,
            },
            custom,
        )
    }

    /// Presentational hints for common legacy attributes.
    ///
    /// <https://html.spec.whatwg.org/multipage/rendering.html#presentational-hints>
    fn presentational_hints(
        &mut self,
        element: NodeId,
        e: &ElementData,
    ) -> Option<Arc<DeclarationBlock>> {
        if e.namespace == Some(Namespace::Svg) {
            let dom = self.mctx.dom;
            let parent = dom.parent_element(element);
            let outermost = &*e.local_name == "svg"
                && parent.is_none_or(|p| {
                    dom.element(p).map(|pe| &pe.namespace) != Some(&Some(Namespace::Svg))
                });
            let css = crate::svg::presentation_hints(e, outermost, parent.is_none());
            if css.is_empty() {
                return None;
            }
            return Some(
                self.stylist
                    .hint_cache
                    .entry(css.clone())
                    .or_insert_with(|| Arc::new(DeclarationBlock::parse_style_attribute(&css)))
                    .clone(),
            );
        }
        if e.namespace != Some(Namespace::Html)
            || (e.attributes.is_empty()
                && !matches!(&*e.local_name, "body" | "center" | "td" | "th"))
        {
            return None;
        }
        let name = &*e.local_name;
        let mut css = String::new();
        let attr = |n: &str| e.attribute_ns(None, n);
        if name == "center" {
            css.push_str("text-align:-webkit-center;");
        }
        if name == "body" {
            // The body's 8px default margin is a presentational hint, overridden
            // by `marginheight`/`topmargin`/… attributes.
            // <https://html.spec.whatwg.org/multipage/rendering.html#the-page>
            let px = |names: &[&str]| -> String {
                names
                    .iter()
                    .find_map(|n| attr(n).and_then(|v| v.trim().parse::<u32>().ok()))
                    .map_or("8px".to_owned(), |v| format!("{v}px"))
            };
            css.push_str(&format!(
                "margin-top:{};margin-bottom:{};margin-left:{};margin-right:{};",
                px(&["marginheight", "topmargin"]),
                px(&["marginheight", "bottommargin"]),
                px(&["marginwidth", "leftmargin"]),
                px(&["marginwidth", "rightmargin"]),
            ));
        }
        let dimension = |v: &str| -> Option<String> {
            // "rules for parsing dimension values": digits [. digits] [%].
            let v = v.trim_start_matches([' ', '\t', '\n', '\x0C', '\r']);
            let digits: String = v
                .chars()
                .take_while(|c| c.is_ascii_digit() || *c == '.')
                .collect();
            let n: f64 = digits.trim_end_matches('.').parse().ok()?;
            let rest = &v[digits.len()..];
            Some(if rest.starts_with('%') {
                format!("{n}%")
            } else {
                format!("{n}px")
            })
        };
        let legacy_color = |v: &str| -> Option<String> {
            // Simplified "rules for parsing a legacy colour value".
            let v = v.trim();
            if v.is_empty() || v.eq_ignore_ascii_case("transparent") {
                return None;
            }
            if v.starts_with('#') || v.chars().all(|c| c.is_ascii_alphabetic()) {
                return Some(v.to_owned());
            }
            if v.len() == 6 && v.chars().all(|c| c.is_ascii_hexdigit()) {
                return Some(format!("#{v}"));
            }
            None
        };
        if matches!(
            name,
            // Not `canvas`: its width and height give the bitmap (natural)
            // size, not CSS dimensions (HTML §15.4.3).
            "img"
                | "video"
                | "iframe"
                | "embed"
                | "object"
                | "table"
                | "td"
                | "th"
                | "col"
                | "hr"
                | "input"
                | "marquee"
                | "applet"
        ) {
            // `table`, `td`, `th` and `col` widths ignore zero.
            let ignore_zero = matches!(name, "table" | "td" | "th" | "col");
            if let Some(w) = attr("width").and_then(dimension)
                && !(ignore_zero && matches!(w.as_str(), "0px" | "0%"))
            {
                css.push_str(&format!("width:{w};"));
            }
            if !matches!(name, "hr" | "col")
                && let Some(h) = attr("height").and_then(dimension)
            {
                css.push_str(&format!("height:{h};"));
            }
        }
        if matches!(name, "tr" | "td" | "th")
            && let Some(h) = attr("height").and_then(dimension)
        {
            css.push_str(&format!("height:{h};"));
        }
        if matches!(
            name,
            "body" | "table" | "tr" | "td" | "th" | "thead" | "tbody" | "tfoot" | "marquee"
        ) && let Some(c) = attr("bgcolor").and_then(legacy_color)
        {
            css.push_str(&format!("background-color:{c};"));
        }
        if name == "body"
            && let Some(c) = attr("text").and_then(legacy_color)
        {
            css.push_str(&format!("color:{c};"));
        }
        if name == "font" {
            if let Some(c) = attr("color").and_then(legacy_color) {
                css.push_str(&format!("color:{c};"));
            }
            if let Some(face) = attr("face") {
                css.push_str(&format!(
                    "font-family:{};",
                    face.replace([';', '{', '}'], "")
                ));
            }
            if let Some(size) = attr("size") {
                let s = size.trim();
                let (rel, digits) = match s.as_bytes().first() {
                    Some(b'+') => (1, &s[1..]),
                    Some(b'-') => (-1, &s[1..]),
                    _ => (0, s),
                };
                if let Ok(n) = digits.parse::<i32>() {
                    let v = if rel == 0 { n } else { 3 + rel * n }.clamp(1, 7);
                    let kw = [
                        "x-small",
                        "small",
                        "medium",
                        "large",
                        "x-large",
                        "xx-large",
                        "xxx-large",
                    ][(v - 1) as usize];
                    css.push_str(&format!("font-size:{kw};"));
                }
            }
        }
        if matches!(
            name,
            "div"
                | "p"
                | "h1"
                | "h2"
                | "h3"
                | "h4"
                | "h5"
                | "h6"
                | "td"
                | "th"
                | "tr"
                | "caption"
                | "thead"
                | "tbody"
                | "tfoot"
        ) && let Some(a) = attr("align")
        {
            let a = a.to_ascii_lowercase();
            let v = match a.as_str() {
                "left" => Some("-webkit-left"),
                "right" => Some("-webkit-right"),
                "center" | "middle" => Some("-webkit-center"),
                "justify" => Some("justify"),
                _ => None,
            };
            if let Some(v) = v {
                css.push_str(&format!("text-align:{v};"));
            }
        }
        if matches!(name, "td" | "th" | "tr" | "thead" | "tbody" | "tfoot")
            && let Some(v) = attr("valign")
        {
            let v = v.to_ascii_lowercase();
            if matches!(v.as_str(), "top" | "middle" | "bottom" | "baseline") {
                css.push_str(&format!("vertical-align:{v};"));
            }
        }
        if matches!(name, "td" | "th") && attr("nowrap").is_some() {
            css.push_str("white-space:nowrap;");
        }
        if name == "table" {
            if let Some(b) = attr("border") {
                let w = b.trim().parse::<u32>().unwrap_or(1);
                css.push_str(&format!("border-width:{w}px;"));
            }
            // `cellspacing` maps to `border-spacing` (rules for parsing
            // non-negative integers; a percentage is not a valid length here).
            if let Some(cs) = attr("cellspacing").and_then(dimension)
                && !cs.ends_with('%')
            {
                css.push_str(&format!("border-spacing:{cs};"));
            }
        }
        // `cellpadding` on the nearest table ancestor maps to the cell's padding.
        // <https://html.spec.whatwg.org/multipage/rendering.html#tables-2>
        if matches!(name, "td" | "th") {
            let dom = self.mctx.dom;
            let table = dom
                .ancestors(element)
                .find(|&a| dom.is_html_element(a, "table"));
            if let Some(t) = table
                && let Some(p) = dom.get_attribute(t, "cellpadding").and_then(dimension)
                && !p.ends_with('%')
            {
                css.push_str(&format!("padding:{p};"));
            }
        }
        if css.is_empty() {
            return None;
        }
        Some(
            self.stylist
                .hint_cache
                .entry(css.clone())
                .or_insert_with(|| Arc::new(DeclarationBlock::parse_style_attribute(&css)))
                .clone(),
        )
    }
}
