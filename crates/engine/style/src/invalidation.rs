//! Invalidation sets (as Blink's `RuleFeatureSet` / `InvalidationSet`):
//! what a change of a class, ID or attribute of an element must restyle
//! besides the element itself.
//!
//! For every class, ID and attribute name that a selector mentions in a
//! compound other than its subject (a *reference*: `.zone` in
//! `.zone .ad`), [`InvalidationMap`] records an [`Invalidation`]:
//!
//! - **descendants**: the features of the subjects below the changed
//!   element (`.zone .ad`: descendants with class `ad`), or the whole
//!   subtree when a subject has none (`.zone *`, `.zone > :hover`);
//! - **siblings**: how far after the changed element (`+`: 1, `+ * +`: 2,
//!   `~`: any) and the features of the subjects there (`.a + .b`);
//! - **sibling descendants**: the same for subjects in the subtrees of
//!   those siblings (`.a ~ div .b`).
//!
//! The features of a subject are its most selective simple selector (an
//! ID, a class, an attribute name, its type; or those of all the
//! alternatives of an `:is()` / `:where()`): an element must have it to
//! match, so testing an element for it is a cheap, safe filter. `:is()`,
//! `:where()` and `:not()` arguments are flattened, their compounds
//! related to the outer subject through the compound they are in.
//! `:has()` compounds are features too (keyed by the compound): when the
//! `:has()` invalidation finds that one changed for an element, its
//! invalidation applies like a class change. `:nth-*(… of S)` features
//! restyle all the siblings and the descendants (positions they count
//! change); `:lang()` / `:dir()` read the ancestors' attributes. Shadow
//! tree references reach across trees (see [`SHADOW_SELF`]): the features
//! in `:host(…)` restyle the host (and its shadow tree, when the host is
//! not the subject), those in `:host-context(…)` the flat-tree subtree of
//! the element that changed, those in `::slotted(…)` the slotted element.
//! With shadow trees, the maps of every tree are merged (an element's
//! change is invalidated with every tree's references: only more is
//! restyled).
//!
//! Each styled element keeps its [`Tokens`]: hashes of its classes, ID
//! and attribute values whose names are features. A change of the element
//! compares them with its current ones; the features of the tokens that
//! differ give the invalidations to apply.

use std::hash::{Hash, Hasher};

use rustomium_dom::ElementData;

use crate::fxhash::{FxHashMap, FxHashSet, FxHasher};
use crate::selectors::{AttrSelector, Combinator, Component, Selector};

/// What subjects an invalidation reaches: elements with one of these
/// features (ASCII-lowercased), or any element.
#[derive(Debug, Default, Clone, PartialEq)]
pub(crate) struct FeatureSet {
    /// Any element.
    pub(crate) whole: bool,
    ids: FxHashSet<Box<str>>,
    classes: FxHashSet<Box<str>>,
    attrs: FxHashSet<Box<str>>,
    tags: FxHashSet<Box<str>>,
    /// Elements whose parent has one of these features (subjects with
    /// none of their own: `.items > :not(:last-child)`).
    parents: Option<Box<FeatureSet>>,
}

/// The most selective simple selector of a subject compound.
#[derive(Debug, Clone, PartialEq)]
enum Feature {
    Id(Box<str>),
    Class(Box<str>),
    Attr(Box<str>),
    Tag(Box<str>),
    /// Its parent has the feature.
    ChildOf(Box<Feature>),
}

fn lower(s: &str) -> std::borrow::Cow<'_, str> {
    if s.bytes().any(|b| b.is_ascii_uppercase()) {
        std::borrow::Cow::Owned(s.to_ascii_lowercase())
    } else {
        std::borrow::Cow::Borrowed(s)
    }
}

impl FeatureSet {
    /// Whether nothing is reached.
    pub(crate) fn is_empty(&self) -> bool {
        !self.whole
            && self.ids.is_empty()
            && self.classes.is_empty()
            && self.attrs.is_empty()
            && self.tags.is_empty()
            && self.parents.is_none()
    }

    /// Adds the subjects with one of `features` (`None`: any element).
    fn add(&mut self, features: Option<&[Feature]>) {
        let Some(features) = features else {
            self.whole = true;
            return;
        };
        for f in features {
            let _ = match f {
                Feature::Id(s) => self.ids.insert(s.clone()),
                Feature::Class(s) => self.classes.insert(s.clone()),
                Feature::Attr(s) => self.attrs.insert(s.clone()),
                Feature::Tag(s) => self.tags.insert(s.clone()),
                Feature::ChildOf(f) => {
                    self.parents
                        .get_or_insert_with(Default::default)
                        .add(Some(std::slice::from_ref(&**f)));
                    true
                }
            };
        }
    }

    fn union(&mut self, o: &FeatureSet) {
        self.whole |= o.whole;
        if self.whole {
            return;
        }
        for (a, b) in [
            (&mut self.ids, &o.ids),
            (&mut self.classes, &o.classes),
            (&mut self.attrs, &o.attrs),
            (&mut self.tags, &o.tags),
        ] {
            a.extend(b.iter().cloned());
        }
        if let Some(p) = &o.parents {
            self.parents.get_or_insert_with(Default::default).union(p);
        }
    }

    /// Whether `e` may be one of the subjects (compared ASCII
    /// case-insensitively, which only widens the set), whatever its
    /// parent.
    pub(crate) fn may_match(&self, e: &ElementData) -> bool {
        self.may_match_in(e, None)
    }

    /// Whether `e`, child of `parent` (`None`: unknown), may be one of the
    /// subjects.
    pub(crate) fn may_match_in(&self, e: &ElementData, parent: Option<&ElementData>) -> bool {
        if self.whole {
            return true;
        }
        if let Some(p) = &self.parents {
            match parent {
                Some(parent) if p.may_match_in(parent, None) => return true,
                None => return true,
                Some(_) => {}
            }
        }
        if !self.tags.is_empty() && self.tags.contains(&*lower(&e.local_name)) {
            return true;
        }
        for a in &e.attributes {
            if !self.attrs.is_empty() && self.attrs.contains(&*lower(&a.local_name)) {
                return true;
            }
            if a.namespace.is_some() {
                continue;
            }
            match &*a.local_name {
                "class" if !self.classes.is_empty() => {
                    if a.value
                        .split_ascii_whitespace()
                        .any(|c| self.classes.contains(&*lower(c)))
                    {
                        return true;
                    }
                }
                "id" if !self.ids.is_empty() && self.ids.contains(&*lower(&a.value)) => {
                    return true;
                }
                _ => {}
            }
        }
        false
    }

    #[cfg(test)]
    fn stamp(&self, h: &mut FxHasher) {
        self.whole.hash(h);
        for set in [&self.ids, &self.classes, &self.attrs, &self.tags] {
            let mut v: Vec<&str> = set.iter().map(|s| &**s).collect();
            v.sort_unstable();
            v.hash(h);
        }
        if let Some(p) = &self.parents {
            p.stamp(h);
        }
    }
}

/// What a change of one feature of an element restyles besides the
/// element itself.
#[derive(Debug, Default, Clone, PartialEq)]
pub(crate) struct Invalidation {
    /// Its descendants with these features.
    pub(crate) descendants: FeatureSet,
    /// Its children with these features (`.a:first-child > *`).
    pub(crate) children: FeatureSet,
    /// Its later element siblings with these features, up to
    /// `sibling_reach` elements after it (`u32::MAX`: all).
    pub(crate) siblings: FeatureSet,
    pub(crate) sibling_reach: u32,
    /// The descendants with these features of its later element siblings
    /// up to `sibling_descendants_reach` after it.
    pub(crate) sibling_descendants: FeatureSet,
    pub(crate) sibling_descendants_reach: u32,
    /// The feature is in a compound of S other than its rightmost one in
    /// `:nth-*(… of S)`: all the element's siblings (with their subtrees)
    /// are restyled.
    pub(crate) nth_of: bool,
    /// The feature is in the rightmost compound of S in `:nth-*(… of S)`:
    /// what the positions its siblings count reach.
    pub(crate) nth: Option<Box<NthInvalidation>>,
    /// Shadow tree references to the element (see [`SHADOW_SELF`],
    /// [`SHADOW_HOST`], [`SHADOW_CONTEXT`]).
    pub(crate) shadow: u8,
}

/// The element itself is restyled (`:host(.a)` as the subject of a rule
/// of its shadow tree, `::slotted(.a)`).
pub(crate) const SHADOW_SELF: u8 = 1;
/// The element's flat-tree subtree is restyled if it is a shadow host
/// (`:host(.a) .x`: the host's shadow tree).
pub(crate) const SHADOW_HOST: u8 = 2;
/// The element's flat-tree subtree is restyled (`:host-context(.a)`: the
/// shadow hosts at or below it).
pub(crate) const SHADOW_CONTEXT: u8 = 4;

/// What a change of a feature of S in `:nth-*(… of S)` restyles: a change
/// of whether an element matches S changes the positions its siblings
/// count among those matching S.
#[derive(Debug, Default, Clone, PartialEq)]
pub(crate) struct NthInvalidation {
    /// The siblings (the element included) that may match the compound
    /// holding `:nth-*()`.
    pub(crate) siblings: FeatureSet,
    /// That compound is a subject: those siblings are restyled.
    pub(crate) subjects: bool,
    /// What a change of whether they match it restyles besides them.
    pub(crate) then: Invalidation,
}

impl NthInvalidation {
    fn union(&mut self, o: &NthInvalidation) {
        self.siblings.union(&o.siblings);
        self.subjects |= o.subjects;
        self.then.union(&o.then);
    }
}

impl Invalidation {
    /// Adds what `o` restyles.
    pub(crate) fn union(&mut self, o: &Invalidation) {
        self.descendants.union(&o.descendants);
        self.children.union(&o.children);
        self.siblings.union(&o.siblings);
        self.sibling_reach = self.sibling_reach.max(o.sibling_reach);
        self.sibling_descendants.union(&o.sibling_descendants);
        self.sibling_descendants_reach = self
            .sibling_descendants_reach
            .max(o.sibling_descendants_reach);
        self.nth_of |= o.nth_of;
        self.shadow |= o.shadow;
        match (&mut self.nth, &o.nth) {
            (Some(a), Some(b)) => a.union(b),
            (a @ None, Some(b)) => *a = Some(b.clone()),
            _ => {}
        }
    }

    /// A summary (traces).
    pub(crate) fn describe(&self) -> String {
        let set = |f: &FeatureSet| {
            if f.whole {
                "all".to_owned()
            } else {
                let mut v: Vec<String> = f
                    .ids
                    .iter()
                    .map(|s| format!("#{s}"))
                    .chain(f.classes.iter().map(|s| format!(".{s}")))
                    .chain(f.attrs.iter().map(|s| format!("[{s}]")))
                    .chain(f.tags.iter().map(|s| s.to_string()))
                    .collect();
                v.sort();
                v.truncate(8);
                v.join(" ")
            }
        };
        format!(
            "descendants [{}]; children [{}]; siblings [{}] /{}; sibling descendants [{}] /{}{}",
            set(&self.descendants),
            set(&self.children),
            set(&self.siblings),
            self.sibling_reach,
            set(&self.sibling_descendants),
            self.sibling_descendants_reach,
            if self.nth_of || self.nth.is_some() {
                "; :nth-*(of)"
            } else {
                ""
            }
        )
    }

    /// Restyles everything a change can reach (shadow references).
    fn everything(&mut self) {
        self.descendants.whole = true;
        self.siblings.whole = true;
        self.sibling_reach = u32::MAX;
        self.sibling_descendants.whole = true;
        self.sibling_descendants_reach = u32::MAX;
    }

    fn add(&mut self, rel: Rel, subject: Option<&[Feature]>) {
        match rel {
            Rel::Subject => {}
            Rel::Descendant => self.descendants.add(subject),
            Rel::Child => self.children.add(subject),
            Rel::Sibling(d) => {
                self.siblings.add(subject);
                self.sibling_reach = self.sibling_reach.max(d);
            }
            Rel::SiblingDescendant(d) => {
                self.sibling_descendants.add(subject);
                self.sibling_descendants_reach = self.sibling_descendants_reach.max(d);
            }
            Rel::Everything => self.everything(),
            Rel::Shadow(k) => self.shadow |= k,
        }
    }

    #[cfg(test)]
    fn stamp(&self, h: &mut FxHasher) {
        self.descendants.stamp(h);
        self.children.stamp(h);
        self.siblings.stamp(h);
        self.sibling_descendants.stamp(h);
        (
            self.sibling_reach,
            self.sibling_descendants_reach,
            self.nth_of,
            self.shadow,
        )
            .hash(h);
        if let Some(n) = &self.nth {
            n.siblings.stamp(h);
            n.subjects.hash(h);
            n.then.stamp(h);
        }
    }
}

/// Where the element a compound is matched against is, relative to the
/// subject of the rule.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Rel {
    /// The subject itself.
    Subject,
    /// An ancestor of the subject.
    Descendant,
    /// The parent of the subject (`>` right before it).
    Child,
    /// An earlier sibling, at most this many elements before (`u32::MAX`:
    /// any).
    Sibling(u32),
    /// An earlier sibling (at most this far) of an ancestor of the
    /// subject.
    SiblingDescendant(u32),
    /// Unknown.
    Everything,
    /// A shadow tree reference to the element (`:host()`,
    /// `:host-context()`, `::slotted()` arguments): `SHADOW_*` bits.
    Shadow(u8),
}

impl Rel {
    /// The relation of a compound related by `self` to an element that is
    /// related by `outer` to the subject.
    fn then(self, outer: Rel) -> Rel {
        match (self, outer) {
            (Rel::Everything, _) | (_, Rel::Everything) => Rel::Everything,
            // In a shadow reference's argument: the element itself, or an
            // ancestor of it (its flat-tree subtree holds the host).
            (Rel::Subject, Rel::Shadow(k)) => Rel::Shadow(k),
            (Rel::Descendant | Rel::Child, Rel::Shadow(_)) => Rel::Shadow(SHADOW_CONTEXT),
            (_, Rel::Shadow(_)) | (Rel::Shadow(_), _) => Rel::Everything,
            (Rel::Subject, o) => o,
            (Rel::Child, Rel::Subject) => Rel::Child,
            (Rel::Child, o) => Rel::Descendant.then(o),
            (Rel::Sibling(a), Rel::Child) => Rel::SiblingDescendant(a),
            // The subject is a descendant of the element or a sibling of
            // one of its descendants: a descendant either way.
            (Rel::Descendant, _) => Rel::Descendant,
            (Rel::Sibling(a), Rel::Subject) => Rel::Sibling(a),
            (Rel::Sibling(a), Rel::Sibling(b)) => Rel::Sibling(a.saturating_add(b)),
            (Rel::Sibling(a), Rel::SiblingDescendant(b)) => {
                Rel::SiblingDescendant(a.saturating_add(b))
            }
            (Rel::Sibling(a), Rel::Descendant) => Rel::SiblingDescendant(a),
            (Rel::SiblingDescendant(a), _) => Rel::SiblingDescendant(a),
        }
    }
}

/// The feature key of a class, ID or attribute name (`kind`: `.`, `#`,
/// `@`), lowercased.
fn key(kind: u8, name: &str) -> u64 {
    let mut h = FxHasher::default();
    h.write_u8(kind);
    write_lower(&mut h, name);
    h.finish()
}

/// Hashes `s` ASCII-lowercased (as `str`'s hash of the lowercased text
/// would, in words: no lowercased copy is made; class names such as
/// `spectrum-Button` have capitals).
fn write_lower(h: &mut FxHasher, s: &str) {
    let (chunks, rest) = s.as_bytes().as_chunks::<8>();
    for c in chunks {
        let mut w = *c;
        w.make_ascii_lowercase();
        h.write_u64(u64::from_le_bytes(w));
    }
    for &b in rest {
        h.write_u8(b.to_ascii_lowercase());
    }
    h.write_u8(0xff);
}

/// The token of a class, ID or attribute value as written.
fn token(kind: u8, name: &str, value: &str) -> u64 {
    let mut h = FxHasher::default();
    (kind, name, value, 0xa5u8).hash(&mut h);
    h.finish()
}

/// The token of an attribute by the attribute selectors it matches.
fn token_mask(name: &str, mask: u64) -> u64 {
    let mut h = FxHasher::default();
    h.write_u8(b'@');
    write_lower(&mut h, name);
    (mask, 0x5au8).hash(&mut h);
    h.finish()
}

/// The tokens of an element while [`InvalidationMap::tokens`] collects
/// them: on the stack up to [`TokenBuf::INLINE`], then in a vector.
struct TokenBuf {
    inline: [(u64, u64); TokenBuf::INLINE],
    len: usize,
    spill: Vec<(u64, u64)>,
}

impl Default for TokenBuf {
    fn default() -> Self {
        TokenBuf {
            inline: [(0, 0); TokenBuf::INLINE],
            len: 0,
            spill: Vec::new(),
        }
    }
}

impl TokenBuf {
    const INLINE: usize = 16;

    fn push(&mut self, t: (u64, u64)) {
        if self.len < Self::INLINE {
            self.inline[self.len] = t;
            self.len += 1;
        } else {
            if self.spill.is_empty() {
                self.spill.extend_from_slice(&self.inline);
            }
            self.spill.push(t);
        }
    }

    /// Sorted by token, without repeats.
    fn finish(mut self) -> Tokens {
        let list: &mut [(u64, u64)] = if self.spill.is_empty() {
            &mut self.inline[..self.len]
        } else {
            &mut self.spill
        };
        if list.is_empty() {
            return Box::default();
        }
        list.sort_unstable_by_key(|t| t.1);
        let mut n = 1;
        for i in 1..list.len() {
            if list[i] != list[n - 1] {
                list[n] = list[i];
                n += 1;
            }
        }
        Box::from(&list[..n])
    }
}

/// Most attribute selectors of one attribute name told apart in tokens
/// (beyond, its value is the token).
const MAX_ATTR_SELECTORS: usize = 63;

/// An element's tokens among the features: (feature key, token), sorted
/// by token.
pub(crate) type Tokens = Box<[(u64, u64)]>;

/// The invalidations of all selectors of a set of rule maps.
#[derive(Debug, Default, Clone)]
pub(crate) struct InvalidationMap {
    /// By feature key (see [`key`]).
    by_key: FxHashMap<u64, Invalidation>,
    /// Some attribute name is a feature.
    any_attr: bool,
    /// The keys of the attribute features.
    attr_keys: FxHashSet<u64>,
    /// The invalidations of the `:has()` compounds, by their components.
    has: FxHashMap<String, Invalidation>,
    /// The features by key (traces).
    names: FxHashMap<u64, Box<str>>,
    /// What a change of the position of an element among its siblings
    /// restyles besides it (`:nth-*()`, `:first-child`, ... in references:
    /// `li:last-child > a`), by what the compound reading the position
    /// requires of the element.
    positional: Vec<(FeatureSet, Invalidation)>,
    /// What an element coming or going among its siblings restyles after
    /// it through references to earlier siblings (`.a + .b`, `* ~ .c`), by
    /// what the reference compound requires of the element.
    sibling_refs: Vec<(FeatureSet, Invalidation)>,
    /// Positions read by compounds without features whose subjects have
    /// none either (`:first-child *`: any insertion restyles the subtrees
    /// of the siblings), and the first such selectors (traces).
    costly_positions: usize,
    costly_sources: Vec<String>,
    /// The attribute selectors of each attribute feature: its token says
    /// which of them an element matches (a value change that changes none
    /// changes nothing), unless it is in `by_value`.
    attr_selectors: FxHashMap<u64, Vec<AttrSelector>>,
    /// Attribute features whose value is read otherwise (`:lang()`,
    /// `:dir()`, `:target`, `:any-link`): their value is the token.
    by_value: FxHashSet<u64>,
    /// What an element inserted or removed restyles after it through the
    /// gap it opens or closes in `+` chains (`.a + .c + .b`: an element
    /// coming between `.a` and `.c` changes what the `.b` after `.c`
    /// matches), seen from the element before the gap.
    pub(crate) adjacency: Invalidation,
    /// A `+` in the S of `:nth-*(… of S)`: such a gap changes which
    /// siblings match S, which all siblings count.
    pub(crate) adjacency_nth: bool,
    /// Identifies the attribute features (tokens computed with others do
    /// not compare); 0 until [`InvalidationMap::finish`].
    pub(crate) stamp: u64,
    /// Some selector reads the `style` attribute (anywhere in it, the
    /// subject included): a change of it may change what elements match.
    pub(crate) reads_style: bool,
}

impl InvalidationMap {
    /// Adds the invalidations of `o` (the selectors of both, as if scanned
    /// together); [`InvalidationMap::finish`] follows.
    pub(crate) fn union(&mut self, o: &InvalidationMap) {
        for (k, i) in &o.by_key {
            match self.by_key.get_mut(k) {
                Some(x) => x.union(i),
                None => {
                    self.by_key.insert(*k, i.clone());
                }
            }
        }
        self.any_attr |= o.any_attr;
        self.reads_style |= o.reads_style;
        self.attr_keys.extend(o.attr_keys.iter().copied());
        for (k, i) in &o.has {
            match self.has.get_mut(k) {
                Some(x) => x.union(i),
                None => {
                    self.has.insert(k.clone(), i.clone());
                }
            }
        }
        for (k, n) in &o.names {
            self.names.entry(*k).or_insert_with(|| n.clone());
        }
        for (f, i) in &o.positional {
            match self.positional.iter_mut().find(|(g, _)| g == f) {
                Some((_, x)) => x.union(i),
                None => self.positional.push((f.clone(), i.clone())),
            }
        }
        for (f, i) in &o.sibling_refs {
            match self.sibling_refs.iter_mut().find(|(g, _)| g == f) {
                Some((_, x)) => x.union(i),
                None => self.sibling_refs.push((f.clone(), i.clone())),
            }
        }
        self.costly_positions += o.costly_positions;
        for s in &o.costly_sources {
            if self.costly_sources.len() < 4 {
                self.costly_sources.push(s.clone());
            }
        }
        for (k, list) in &o.attr_selectors {
            let mine = self.attr_selectors.entry(*k).or_default();
            for a in list {
                if mine.len() <= MAX_ATTR_SELECTORS && !mine.contains(a) {
                    mine.push(a.clone());
                }
            }
        }
        self.by_value.extend(o.by_value.iter().copied());
        self.adjacency.union(&o.adjacency);
        self.adjacency_nth |= o.adjacency_nth;
    }

    /// Records the features of the `:host()` and `:host-context()`
    /// arguments anywhere in `components` as reaching the flat-tree subtree
    /// of the element that changes.
    fn shadow_refs_in(&mut self, components: &[Component], subject: Option<&[Feature]>) {
        for c in components {
            match c {
                Component::Host(Some(l)) | Component::HostContext(l) => {
                    for s in l.iter() {
                        self.scan_in(s, Rel::Shadow(SHADOW_CONTEXT), subject);
                    }
                }
                Component::Is(l) | Component::Where(l) | Component::Not(l) => {
                    for s in l.iter() {
                        self.shadow_refs_in(&s.components, subject);
                    }
                }
                Component::Nth(n) => {
                    for s in n.of.iter().flat_map(|l| l.iter()) {
                        self.shadow_refs_in(&s.components, subject);
                    }
                }
                Component::Has(rels) => {
                    for r in rels.iter() {
                        self.shadow_refs_in(&r.selector.components, subject);
                    }
                }
                _ => {}
            }
        }
    }

    /// Records the invalidations of a rule's selector.
    pub(crate) fn scan(&mut self, selector: &Selector) {
        if !self.reads_style {
            let mut keys = Vec::new();
            read_features(&selector.components, &mut keys);
            self.reads_style = keys.contains(&key(b'@', "style"));
        }
        let right = selector.rightmost_compound();
        // A subject without features of its own, child of a compound with
        // some (`.items > :not(:last-child)`): children of elements with
        // them.
        let subject = subject_features(right).or_else(|| {
            let rest = &selector.components[right.len()..];
            let (Some(Component::Combinator(Combinator::Child)), Some(parent)) = (
                rest.first(),
                rest.get(1..).map(|r| {
                    let end = r
                        .iter()
                        .position(|c| matches!(c, Component::Combinator(_)))
                        .unwrap_or(r.len());
                    &r[..end]
                }),
            ) else {
                return None;
            };
            subject_features(parent).map(|fs| {
                fs.into_iter()
                    .map(|f| Feature::ChildOf(Box::new(f)))
                    .collect()
            })
        });
        let before = self.costly_positions;
        self.scan_in(selector, Rel::Subject, subject.as_deref());
        if self.costly_positions != before && self.costly_sources.len() < 4 {
            self.costly_sources.push(selector.describe());
        }
    }

    /// Computes the stamp once every selector was scanned: the tokens of
    /// classes and IDs do not depend on the features, those of attributes
    /// do.
    pub(crate) fn finish(&mut self) {
        let mut keys: Vec<u64> = self.attr_keys.iter().copied().collect();
        keys.sort_unstable();
        let mut h = FxHasher::default();
        keys.hash(&mut h);
        // (Attribute tokens depend on these.)
        for k in &keys {
            if self.by_value.contains(k) {
                k.hash(&mut h);
            }
            if let Some(list) = self.attr_selectors.get(k) {
                format!("{list:?}").hash(&mut h);
            }
        }
        self.stamp = h.finish() | 1;
    }

    /// Records a compound reading positions among siblings (see
    /// `positional`).
    fn position(&mut self, compound: &[Component], rel: Rel, subject: Option<&[Feature]>) {
        if rel == Rel::Subject {
            return;
        }
        let mut filter = FeatureSet::default();
        filter.add(subject_features(compound).as_deref());
        let mut i = Invalidation::default();
        i.add(rel, subject);
        if filter.whole && i.descendants.whole {
            self.costly_positions += 1;
        }
        match self.positional.iter_mut().find(|(f, _)| *f == filter) {
            Some((_, x)) => x.union(&i),
            None => self.positional.push((filter, i)),
        }
    }

    /// Records a compound matched against earlier siblings (see
    /// `sibling_refs`).
    fn sibling_ref(&mut self, compound: &[Component], rel: Rel, subject: Option<&[Feature]>) {
        let mut filter = FeatureSet::default();
        filter.add(subject_features(compound).as_deref());
        let mut i = Invalidation::default();
        i.add(rel, subject);
        match self.sibling_refs.iter_mut().find(|(f, _)| *f == filter) {
            Some((_, x)) => x.union(&i),
            None => self.sibling_refs.push((filter, i)),
        }
    }

    /// What `e` (`None`: an element no longer known) coming or going among
    /// its siblings restyles after it through references to earlier
    /// siblings (not the gap it opens or closes: see `adjacency`).
    pub(crate) fn sibling_structure(&self, e: Option<&ElementData>) -> Option<Invalidation> {
        let mut out: Option<Invalidation> = None;
        for (f, i) in &self.sibling_refs {
            if e.is_none_or(|e| f.may_match(e)) {
                out.get_or_insert_with(Invalidation::default).union(i);
            }
        }
        out
    }

    /// What a change of the position of `e` among its siblings restyles
    /// besides it (`None`: nothing).
    pub(crate) fn position_changed(&self, e: &ElementData) -> Option<Invalidation> {
        let mut out: Option<Invalidation> = None;
        for (f, i) in &self.positional {
            if f.may_match(e) {
                out.get_or_insert_with(Invalidation::default).union(i);
            }
        }
        out
    }

    /// Records attribute selector `a` (see `attr_selectors`).
    fn attr_selector(&mut self, a: &AttrSelector) {
        let list = self
            .attr_selectors
            .entry(key(b'@', &a.lower_name))
            .or_default();
        if list.len() <= MAX_ATTR_SELECTORS && !list.contains(a) {
            list.push(a.clone());
        }
    }

    /// Records that the value of attribute `name` is read (see
    /// `by_value`).
    fn value_attr(&mut self, name: &str) {
        self.by_value.insert(key(b'@', name));
    }

    /// A summary (traces).
    pub(crate) fn describe(&self) -> String {
        let count =
            |f: &dyn Fn(&Invalidation) -> bool| self.by_key.values().filter(|i| f(i)).count();
        let whole_refs: Vec<String> = self
            .sibling_refs
            .iter()
            .filter(|(f, i)| f.whole && (i.sibling_descendants.whole || i.siblings.whole))
            .map(|(_, i)| {
                format!(
                    "siblings {}/{}, sibling subtrees {}/{}",
                    if i.siblings.whole { "all" } else { "some" },
                    i.sibling_reach,
                    if i.sibling_descendants.whole {
                        "all"
                    } else {
                        "some"
                    },
                    i.sibling_descendants_reach
                )
            })
            .collect();
        format!(
            "{} features ({} descendants, {} whole subtree, {} siblings, {} :nth-of), {} :has() compounds, adjacency reach {}/{}, {} sibling references ({} of any element reaching whole siblings: {})",
            self.by_key.len(),
            count(&|i| !i.descendants.is_empty()),
            count(&|i| i.descendants.whole),
            count(&|i| !i.siblings.is_empty() || !i.sibling_descendants.is_empty()),
            count(&|i| i.nth_of),
            self.has.len(),
            self.adjacency.sibling_reach,
            self.adjacency.sibling_descendants_reach,
            self.sibling_refs.len(),
            whole_refs.len(),
            whole_refs.join("; "),
        ) + &if self.costly_sources.is_empty() {
            String::new()
        } else {
            format!(
                "; positions reaching whole subtrees ({}): {}",
                self.costly_positions,
                self.costly_sources.join(", ")
            )
        }
    }

    /// A stamp of the whole map (tests).
    #[cfg(test)]
    pub(crate) fn content_stamp(&self) -> u64 {
        let mut v: Vec<(&u64, &Invalidation)> = self.by_key.iter().collect();
        v.sort_by_key(|a| *a.0);
        let mut h = FxHasher::default();
        for (k, i) in v {
            k.hash(&mut h);
            i.stamp(&mut h);
        }
        h.finish()
    }

    fn entry(&mut self, kind: u8, name: &str) -> &mut Invalidation {
        match kind {
            // (Pseudo-class features have no tokens.)
            b'.' | b'#' | b':' => {}
            _ => self.any_attr = true,
        }
        let k = key(kind, name);
        if kind == b'@' {
            self.attr_keys.insert(k);
        }
        self.names
            .entry(k)
            .or_insert_with(|| format!("{}{}", kind as char, lower(name)).into());
        self.by_key.entry(k).or_default()
    }

    fn feature(&mut self, kind: u8, name: &str, rel: Rel, subject: Option<&[Feature]>) {
        if rel == Rel::Subject {
            return;
        }
        self.entry(kind, name).add(rel, subject);
    }

    fn scan_in(&mut self, selector: &Selector, outer: Rel, subject: Option<&[Feature]>) {
        // Components run right to left: compounds separated by the
        // combinators between them, the rightmost first.
        let mut compounds: Vec<&[Component]> = Vec::new();
        let mut combinators: Vec<Combinator> = Vec::new();
        for part in selector
            .components
            .split_inclusive(|c| matches!(c, Component::Combinator(_)))
        {
            match part.split_last() {
                Some((Component::Combinator(c), rest)) => {
                    compounds.push(rest);
                    combinators.push(*c);
                }
                _ => compounds.push(part),
            }
        }
        // A leftmost compound without components (`*` in `* + p`).
        if compounds.len() == combinators.len() {
            compounds.push(&[]);
        }
        for (j, compound) in compounds.iter().enumerate() {
            // How the compound's element relates to the rightmost one's:
            // through sibling combinators up to the first descendant or
            // child combinator.
            let mut distance = 0u32;
            let mut rel = None;
            for &c in combinators[..j].iter().rev() {
                match c {
                    Combinator::NextSibling => distance = distance.saturating_add(1),
                    Combinator::LaterSibling => distance = u32::MAX,
                    Combinator::Descendant | Combinator::Child => {
                        rel = Some(if distance == 0 && j == 1 && c == Combinator::Child {
                            Rel::Child
                        } else if distance == 0 {
                            Rel::Descendant
                        } else {
                            Rel::SiblingDescendant(distance)
                        });
                        break;
                    }
                    Combinator::Slot => {
                        rel = Some(Rel::Everything);
                        break;
                    }
                }
            }
            let rel = match rel {
                Some(r) => r,
                None if j == 0 => Rel::Subject,
                None => Rel::Sibling(distance),
            }
            .then(outer);
            if matches!(
                rel,
                Rel::Sibling(_) | Rel::SiblingDescendant(_) | Rel::Everything
            ) {
                self.sibling_ref(compound, rel, subject);
            }
            // A compound right of a `+`: an element inserted or removed
            // just before its element changes what precedes it, which
            // reaches what the compound's element reaches (seen from the
            // gap, that element is the first after it).
            if combinators.get(j) == Some(&Combinator::NextSibling) {
                let from_gap = match rel {
                    Rel::Subject => Rel::Sibling(1),
                    Rel::Sibling(d) => Rel::Sibling(d.saturating_add(1)),
                    Rel::Descendant | Rel::Child => Rel::SiblingDescendant(1),
                    Rel::SiblingDescendant(d) => Rel::SiblingDescendant(d.saturating_add(1)),
                    Rel::Everything | Rel::Shadow(_) => Rel::Everything,
                };
                self.adjacency.add(from_gap, subject);
            }
            for c in *compound {
                self.simple(c, compound, rel, subject);
            }
        }
    }

    fn simple(
        &mut self,
        c: &Component,
        compound: &[Component],
        rel: Rel,
        subject: Option<&[Feature]>,
    ) {
        match c {
            Component::Class(s, _) => self.feature(b'.', s, rel, subject),
            Component::Id(s) => self.feature(b'#', s, rel, subject),
            Component::Attribute(a) => {
                self.attr_selector(a);
                self.feature(b'@', &a.lower_name, rel, subject);
            }
            Component::AnyLink | Component::Link | Component::Visited => {
                self.value_attr("href");
                self.feature(b'@', "href", rel, subject);
            }
            Component::Target => {
                for n in ["id", "name"] {
                    self.value_attr(n);
                    self.feature(b'@', n, rel, subject);
                }
            }
            // The language and direction come from the nearest ancestor
            // (or the element) with the attribute.
            Component::Lang(_) | Component::Dir(_) => {
                let names: &[&str] = if matches!(c, Component::Lang(_)) {
                    &["lang", "xml:lang"]
                } else {
                    &["dir"]
                };
                for n in names {
                    self.value_attr(n);
                    self.feature(b'@', n, rel, subject);
                    self.feature(b'@', n, Rel::Descendant.then(rel), subject);
                }
            }
            Component::Is(list) | Component::Where(list) | Component::Not(list) => {
                for s in list.iter() {
                    self.scan_in(s, rel, subject);
                }
            }
            // Whether an element is empty: a pseudo-feature (see
            // `empty_changed`).
            Component::Empty => self.feature(b':', "empty", rel, subject),
            // State pseudo-classes: one pseudo-feature for all (see
            // `state_changed`).
            c if crate::dependencies::is_state(c) => self.feature(b':', "state", rel, subject),
            Component::OnlyChild | Component::OnlyOfType => self.position(compound, rel, subject),
            Component::Nth(n) => {
                self.position(compound, rel, subject);
                if let Some(list) = &n.of {
                    // A change of whether an element matches S changes the
                    // positions its siblings count: those that may match
                    // this compound are invalidated like a change of it.
                    let mut then = Invalidation::default();
                    then.add(rel, subject);
                    let nth = NthInvalidation {
                        siblings: {
                            let mut f = FeatureSet::default();
                            f.add(subject_features(compound).as_deref());
                            f
                        },
                        subjects: rel == Rel::Subject,
                        then,
                    };
                    let mut features = Vec::new();
                    let mut rest = Vec::new();
                    // (Which siblings match S with `+` depends on gaps.)
                    if list.iter().any(|s| {
                        s.components
                            .iter()
                            .any(|c| matches!(c, Component::Combinator(Combinator::NextSibling)))
                    }) {
                        self.adjacency_nth = true;
                    }
                    for s in list.iter() {
                        let right = s.rightmost_compound();
                        for c in right {
                            match c {
                                Component::Class(x, _) => features.push((b'.', x.clone())),
                                Component::Id(x) => features.push((b'#', x.clone())),
                                Component::Attribute(a) => {
                                    self.attr_selector(a);
                                    features.push((b'@', a.lower_name.clone()));
                                }
                                Component::Empty => features.push((b':', "empty".into())),
                                c if crate::dependencies::is_state(c) => {
                                    features.push((b':', "state".into()));
                                }
                                // A change of whether a sibling matches it.
                                Component::Has(_) => {
                                    let e = self.has.entry(compound_key(right)).or_default();
                                    e.union(&Invalidation {
                                        nth: Some(Box::new(nth.clone())),
                                        ..Invalidation::default()
                                    });
                                }
                                c => self.collect_features(std::slice::from_ref(c), &mut rest),
                            }
                        }
                        // The compounds to the left read other elements
                        // (and for S with combinators, a change of an
                        // ancestor changes which of its descendants'
                        // siblings match).
                        self.collect_features(&s.components[right.len()..], &mut rest);
                    }
                    for (kind, name) in features {
                        let e = self.entry(kind, &name);
                        match &mut e.nth {
                            Some(x) => x.union(&nth),
                            None => e.nth = Some(Box::new(nth.clone())),
                        }
                    }
                    for (kind, name) in rest {
                        let e = self.entry(kind, &name);
                        e.nth_of = true;
                        e.descendants.whole = true;
                    }
                }
            }
            Component::Has(rels) => {
                // The `:has()` invalidation tells when the compound's
                // match changes for an element.
                if rel != Rel::Subject {
                    let e = self.has.entry(compound_key(compound)).or_default();
                    e.add(rel, subject);
                }
                // The attributes its arguments read have tokens: the
                // `:has()` invalidation evaluates only the compounds whose
                // arguments read a feature that changed (see
                // [`read_features`]).
                let mut v = Vec::new();
                for r in rels.iter() {
                    self.collect_features(&r.selector.components, &mut v);
                }
                for (kind, name) in v {
                    if kind == b'@' {
                        self.entry(b'@', &name);
                    }
                }
                // Shadow references inside the arguments (`:has(:host-context(.a)
                // .x)`): the host's ancestors or the host; their flat-tree
                // subtrees hold the subject.
                for r in rels.iter() {
                    self.shadow_refs_in(&r.selector.components, subject);
                }
            }
            // The host (`:host(.a)` styles the host itself as a subject,
            // its shadow tree otherwise), its ancestors (`:host-context()`)
            // or the slotted element (`::slotted()`, always the subject).
            Component::Host(Some(list)) => {
                let k = match rel {
                    Rel::Subject => SHADOW_SELF,
                    Rel::Descendant | Rel::Child => SHADOW_HOST,
                    _ => SHADOW_HOST | SHADOW_CONTEXT,
                };
                for s in list.iter() {
                    self.scan_in(s, Rel::Shadow(k), subject);
                }
            }
            Component::HostContext(list) => {
                for s in list.iter() {
                    self.scan_in(s, Rel::Shadow(SHADOW_CONTEXT), subject);
                }
            }
            Component::Slotted(list) => {
                let k = if rel == Rel::Subject {
                    SHADOW_SELF
                } else {
                    SHADOW_CONTEXT
                };
                for s in list.iter() {
                    self.scan_in(s, Rel::Shadow(k), subject);
                }
            }
            _ => {}
        }
    }

    /// The tokens of `e`: its classes and ID (all of them, so tokens of
    /// rule maps with other features compare), and its attributes among
    /// the features.
    pub(crate) fn tokens(&self, e: &ElementData) -> Tokens {
        // (On the stack while few: one allocation, the result's.)
        let mut out = TokenBuf::default();
        for a in &e.attributes {
            if self.any_attr {
                let k = key(b'@', &a.local_name);
                if self.by_key.contains_key(&k) {
                    let selectors = self
                        .attr_selectors
                        .get(&k)
                        .filter(|l| l.len() <= MAX_ATTR_SELECTORS && !self.by_value.contains(&k));
                    out.push((
                        k,
                        match selectors {
                            // Which of them it matches (and that it has the
                            // attribute).
                            Some(list) => {
                                let mut mask = 1u64;
                                for (i, s) in list.iter().enumerate() {
                                    if crate::matching::attribute_matches(s, e) {
                                        mask |= 2 << i;
                                    }
                                }
                                token_mask(&a.local_name, mask)
                            }
                            None => token(b'@', &a.local_name, &a.value),
                        },
                    ));
                }
            }
            if a.namespace.is_some() {
                continue;
            }
            match &*a.local_name {
                "class" => {
                    for c in a.value.split_ascii_whitespace() {
                        out.push((key(b'.', c), token(b'.', c, "")));
                    }
                }
                "id" => out.push((key(b'#', &a.value), token(b'#', &a.value, ""))),
                // What decides slot assignment, whatever the features (see
                // [`attr_changed`]).
                "slot" => out.push((key(b'$', "slot"), token(b'$', "slot", &a.value))),
                "name" if &*e.local_name == "slot" => {
                    out.push((key(b'$', "name"), token(b'$', "name", &a.value)));
                }
                _ => {}
            }
        }
        if crate::dependencies::hint_attributes(e) == crate::dependencies::Hints::Attributes {
            out.push((key(b'$', "hints"), hints_token(e)));
        }
        out.finish()
    }

    /// Whether tokens of attribute feature `k` computed with `self` and
    /// with `other` compare (the same attribute selectors tell them).
    fn same_attr_tokens(&self, other: &InvalidationMap, k: u64) -> bool {
        other.by_key.contains_key(&k)
            && self.by_value.contains(&k) == other.by_value.contains(&k)
            && self.attr_selectors.get(&k) == other.attr_selectors.get(&k)
    }

    /// What changes of attribute features of `self` whose tokens do not
    /// compare with those computed with `old` restyle (see
    /// [`InvalidationMap::changed_across`]).
    pub(crate) fn attrs_across(&self, old: &InvalidationMap) -> Option<Invalidation> {
        let mut out: Option<Invalidation> = None;
        for &k in &self.attr_keys {
            if !self.same_attr_tokens(old, k)
                && let Some(i) = self.by_key.get(&k)
            {
                out.get_or_insert_with(Invalidation::default).union(i);
            }
        }
        out
    }

    /// What a change of element `e` restyles besides it, with `self` the
    /// rule maps now and `old` those its tokens `before` were computed
    /// with (other features): what either reaches through the features
    /// that changed, and `attrs` (from [`InvalidationMap::attrs_across`]:
    /// the attribute features of `self` whose tokens do not compare, as if
    /// they changed).
    pub(crate) fn changed_across(
        &self,
        old: &InvalidationMap,
        before: &[(u64, u64)],
        e: &ElementData,
        attrs: Option<&Invalidation>,
    ) -> Option<Invalidation> {
        let now = old.tokens(e);
        let mut out = old.changed(before, &now);
        for k in changed_keys(before, &now) {
            // (Attribute features whose tokens compare; the others are in
            // `attrs`.)
            if self.attr_keys.contains(&k) && !self.same_attr_tokens(old, k) {
                continue;
            }
            if let Some(i) = self.by_key.get(&k) {
                out.get_or_insert_with(Invalidation::default).union(i);
            }
        }
        if let Some(a) = attrs {
            out.get_or_insert_with(Invalidation::default).union(a);
        }
        out
    }

    /// The features that differ between tokens `old` and `new`, with what
    /// each restyles (traces).
    pub(crate) fn describe_change(&self, old: &[(u64, u64)], new: &[(u64, u64)]) -> String {
        let mut out = Vec::new();
        for k in changed_keys(old, new) {
            let Some(i) = self.by_key.get(&k) else {
                continue;
            };
            let set = |f: &FeatureSet| {
                if f.whole {
                    "all".to_owned()
                } else {
                    format!(
                        "{}",
                        f.ids.len() + f.classes.len() + f.attrs.len() + f.tags.len()
                    )
                }
            };
            out.push(format!(
                "{} (descendants {}, siblings {}/{}, sibling descendants {}/{}{})",
                self.names.get(&k).map_or("?", |n| &**n),
                set(&i.descendants),
                set(&i.siblings),
                i.sibling_reach,
                set(&i.sibling_descendants),
                i.sibling_descendants_reach,
                match (i.nth_of, i.nth.is_some()) {
                    (true, _) => ", :nth-*(of) all",
                    (_, true) => ", :nth-*(of)",
                    _ => "",
                },
            ));
        }
        out.join("; ")
    }

    /// What a change from tokens `old` to `new` restyles besides the
    /// element (`None`: nothing).
    pub(crate) fn changed(&self, old: &[(u64, u64)], new: &[(u64, u64)]) -> Option<Invalidation> {
        let mut out: Option<Invalidation> = None;
        for k in changed_keys(old, new) {
            if let Some(inv) = self.by_key.get(&k) {
                out.get_or_insert_with(Invalidation::default).union(inv);
            }
        }
        out
    }
}

/// Whether attribute `name` of `e` (`slot`, or `name` of a `<slot>`: the
/// attributes deciding slot assignment, which [`InvalidationMap::tokens`]
/// always records) differs from what tokens `old` recorded.
pub(crate) fn attr_changed(old: &[(u64, u64)], e: &ElementData, name: &str) -> bool {
    let k = key(b'$', name);
    let before = old.iter().find(|t| t.0 == k).map(|t| t.1);
    let now = e.attribute_ns(None, name).map(|v| token(b'$', name, v));
    before != now
}

/// The attributes of `e` that may reach its descendants through hints
/// (all but `class`, `id`, `style`, `data-*` and `aria-*`), as one token.
pub(crate) fn hints_token(e: &ElementData) -> u64 {
    let mut h = FxHasher::default();
    b'$'.hash(&mut h);
    for a in &e.attributes {
        let n = &*a.local_name;
        if a.namespace.is_none()
            && (matches!(n, "class" | "id" | "style")
                || n.starts_with("data-")
                || n.starts_with("aria-"))
        {
            continue;
        }
        (n, &*a.value).hash(&mut h);
    }
    h.finish()
}

/// Whether the hint attributes of `e` (see [`hints_token`]) differ from
/// what tokens `old` recorded.
pub(crate) fn hints_changed(old: &[(u64, u64)], e: &ElementData) -> bool {
    let k = key(b'$', "hints");
    old.iter().find(|t| t.0 == k).map(|t| t.1) != Some(hints_token(e))
}

/// The feature key of a class (`kind` `.`), ID (`#`), attribute name
/// (`@`) or type (`t`), as tokens record them.
pub(crate) fn feature_key(kind: u8, name: &str) -> u64 {
    key(kind, name)
}

/// Adds to `keys` the feature keys of what `components` read of the
/// elements they are matched against that a change of an element's
/// attributes can change (its classes, ID and attributes, as in its
/// tokens); answers whether they also read state that changes without
/// its attributes (`:checked`, `:defined`, `:focus`, …). Types, positions
/// and `:empty` change only with insertions and removals.
pub(crate) fn read_features(components: &[Component], keys: &mut Vec<u64>) -> bool {
    let mut state = false;
    for c in components {
        match c {
            Component::Combinator(_)
            | Component::LocalName { .. }
            | Component::Namespace(_)
            | Component::Root
            | Component::Empty
            | Component::OnlyChild
            | Component::OnlyOfType
            | Component::Never
            | Component::Always
            | Component::RelativeAnchor
            | Component::Scope
            | Component::Heading(_)
            | Component::Host(None) => {}
            Component::Id(s) => keys.push(key(b'#', s)),
            Component::Class(s, _) => keys.push(key(b'.', s)),
            Component::Attribute(a) => keys.push(key(b'@', &a.lower_name)),
            Component::AnyLink | Component::Link | Component::Visited => {
                keys.push(key(b'@', "href"));
            }
            // (The ID's token is keyed by its value: any ID change.)
            Component::Target => state = true,
            Component::Lang(_) => {
                keys.push(key(b'@', "lang"));
                keys.push(key(b'@', "xml:lang"));
            }
            Component::Dir(_) => keys.push(key(b'@', "dir")),
            Component::Nth(n) => {
                for s in n.of.iter().flat_map(|l| l.iter()) {
                    state |= read_features(&s.components, keys);
                }
            }
            Component::Is(l)
            | Component::Where(l)
            | Component::Not(l)
            | Component::HostContext(l)
            | Component::Slotted(l)
            | Component::Host(Some(l)) => {
                for s in l.iter() {
                    state |= read_features(&s.components, keys);
                }
            }
            Component::Has(rels) => {
                for r in rels.iter() {
                    state |= read_features(&r.selector.components, keys);
                }
            }
            _ => state = true,
        }
    }
    state
}

/// The feature keys whose tokens differ between `old` and `new` (sorted).
pub(crate) fn changed_feature_keys(old: &[(u64, u64)], new: &[(u64, u64)]) -> Vec<u64> {
    changed_keys(old, new)
}

/// The feature keys of the tokens in one of `old` and `new` only.
fn changed_keys(old: &[(u64, u64)], new: &[(u64, u64)]) -> Vec<u64> {
    {
        let (mut i, mut j) = (0, 0);
        let mut keys: Vec<u64> = Vec::new();
        while i < old.len() || j < new.len() {
            match (old.get(i), new.get(j)) {
                (Some(a), Some(b)) if a.1 == b.1 => {
                    i += 1;
                    j += 1;
                }
                (Some(a), Some(b)) if a.1 < b.1 => {
                    keys.push(a.0);
                    i += 1;
                }
                (Some(_), Some(b)) => {
                    keys.push(b.0);
                    j += 1;
                }
                (Some(a), None) => {
                    keys.push(a.0);
                    i += 1;
                }
                (None, Some(b)) => {
                    keys.push(b.0);
                    j += 1;
                }
                (None, None) => break,
            }
        }
        keys.sort_unstable();
        keys.dedup();
        keys
    }
}

impl InvalidationMap {
    /// The classes, IDs and attribute names anywhere in `components`.
    fn collect_features(&mut self, components: &[Component], out: &mut Vec<(u8, Box<str>)>) {
        for c in components {
            match c {
                Component::Class(s, _) => out.push((b'.', s.clone())),
                Component::Id(s) => out.push((b'#', s.clone())),
                Component::Attribute(a) => {
                    self.attr_selector(a);
                    out.push((b'@', a.lower_name.clone()));
                }
                Component::Empty => out.push((b':', "empty".into())),
                c if crate::dependencies::is_state(c) => out.push((b':', "state".into())),
                Component::AnyLink
                | Component::Link
                | Component::Visited
                | Component::Target
                | Component::Lang(_)
                | Component::Dir(_) => {
                    let names: &[&str] = match c {
                        Component::AnyLink | Component::Link | Component::Visited => &["href"],
                        Component::Target => &["id", "name"],
                        Component::Lang(_) => &["lang", "xml:lang"],
                        _ => &["dir"],
                    };
                    for n in names {
                        self.value_attr(n);
                        out.push((b'@', (*n).into()));
                    }
                }
                Component::Is(l)
                | Component::Where(l)
                | Component::Not(l)
                | Component::HostContext(l)
                | Component::Slotted(l)
                | Component::Host(Some(l)) => {
                    for s in l.iter() {
                        self.collect_features(&s.components, out);
                    }
                }
                Component::Has(rels) => {
                    for r in rels.iter() {
                        self.collect_features(&r.selector.components, out);
                    }
                }
                Component::Nth(n) => {
                    if let Some(l) = &n.of {
                        for s in l.iter() {
                            self.collect_features(&s.components, out);
                        }
                    }
                }
                _ => {}
            }
        }
    }

    /// What a change of whether an element is `:empty` restyles besides
    /// it, through references (`:empty + p`, `:nth-child(1 of :empty)`).
    pub(crate) fn empty_changed(&self) -> Option<&Invalidation> {
        self.by_key.get(&key(b':', "empty"))
    }

    /// What a change of the state of an element that state pseudo-classes
    /// read (`:checked`, `:open`, ...; see
    /// [`crate::dependencies::is_state`]) restyles besides it, through
    /// references (`:checked ~ label span`, `:nth-child(1 of :checked)`).
    pub(crate) fn state_changed(&self) -> Option<&Invalidation> {
        self.by_key.get(&key(b':', "state"))
    }

    /// The invalidation of a `:has()` compound (its simple selectors, as
    /// in [`crate::stylist`]'s `HasSubjects`), if it is a reference.
    pub(crate) fn of_has_compound(&self, compound: &[Component]) -> Option<&Invalidation> {
        self.has.get(&compound_key(compound))
    }
}

/// Identifies a compound with `:has()` among those of the rule maps.
fn compound_key(compound: &[Component]) -> String {
    format!("{compound:?}")
}

/// What every element a subject compound matches has: one of the
/// returned features (`None`: nothing in particular).
fn subject_features(compound: &[Component]) -> Option<Vec<Feature>> {
    let l = |s: &str| -> Box<str> { s.to_ascii_lowercase().into() };
    let mut best: Option<(u8, Feature)> = None;
    for c in compound {
        let f = match c {
            Component::Id(s) => (0, Feature::Id(l(s))),
            Component::Class(s, _) => (1, Feature::Class(l(s))),
            Component::Attribute(a) => (2, Feature::Attr(l(&a.lower_name))),
            Component::LocalName { lower, .. } => (3, Feature::Tag(lower.clone())),
            _ => continue,
        };
        if best.as_ref().is_none_or(|b| f.0 < b.0) {
            best = Some(f);
        }
    }
    if let Some((_, f)) = best {
        return Some(vec![f]);
    }
    // An `:is()` / `:where()` whose alternatives all have features.
    for c in compound {
        if let Component::Is(list) | Component::Where(list) = c {
            let mut all = Vec::new();
            let ok = list
                .iter()
                .all(|s| match subject_features(s.rightmost_compound()) {
                    Some(f) => {
                        all.extend(f);
                        true
                    }
                    None => false,
                });
            if ok && !all.is_empty() {
                return Some(all);
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::selectors::parse_selector_str;

    fn map(selectors: &[&str]) -> InvalidationMap {
        let mut m = InvalidationMap::default();
        for s in selectors {
            for sel in parse_selector_str(s).expect("valid").iter() {
                m.scan(sel);
            }
        }
        m.finish();
        m
    }

    fn of<'a>(m: &'a InvalidationMap, kind: u8, name: &str) -> Option<&'a Invalidation> {
        m.by_key.get(&key(kind, name))
    }

    fn element(html: &str) -> ElementData {
        let mut dom = rustomium_dom::Dom::new();
        let doc = rustomium_dom::parse_document(&mut dom, html, Default::default());
        let n = dom
            .descendants(doc)
            .find(|&n| {
                dom.element(n)
                    .is_some_and(|e| e.attribute("data-t").is_some())
            })
            .expect("element");
        dom.element(n).expect("element").clone()
    }

    #[test]
    fn descendant_sets() {
        let m = map(&[".zone .ad", ".zone > p", ".zone *", "#main [data-x]"]);
        let z = of(&m, b'.', "zone").unwrap();
        assert!(z.descendants.whole);
        assert!(z.siblings.is_empty() && z.sibling_descendants.is_empty());
        let m = map(&[".zone .ad", ".zone > p", "#main [data-x]", ".Zone .b.c"]);
        let z = of(&m, b'.', "zone").unwrap();
        assert!(!z.descendants.whole);
        assert!(z.descendants.classes.contains("ad"));
        assert!(z.descendants.classes.contains("b"));
        // (`>`: its children only.)
        assert!(z.children.tags.contains("p") && !z.descendants.tags.contains("p"));
        assert!(
            of(&m, b'#', "main")
                .unwrap()
                .descendants
                .attrs
                .contains("data-x")
        );
        // Subject compounds are not features.
        assert!(of(&m, b'.', "ad").is_none() && of(&m, b'@', "data-x").is_none());
        // Testing descendants.
        assert!(z.descendants.may_match(&element("<i data-t class='x AD'>")));
        assert!(z.children.may_match(&element("<p data-t>")));
        assert!(!z.descendants.may_match(&element("<div data-t class=a>")));
        // A subject without features: the children of its parent compound's.
        let m = map(&[".zone .items > :not(:last-child)"]);
        let z = of(&m, b'.', "zone").unwrap();
        assert!(!z.descendants.whole);
        let items = element("<div data-t class=items>");
        let other = element("<div data-t class=x>");
        let child = element("<p data-t>");
        assert!(z.descendants.may_match_in(&child, Some(&items)));
        assert!(!z.descendants.may_match_in(&child, Some(&other)));
        assert!(z.descendants.may_match(&child));
        // Compounds in the middle invalidate the subject below them.
        let m = map(&[".a .b .c"]);
        for k in ["a", "b"] {
            let i = of(&m, b'.', k).unwrap();
            assert!(
                i.descendants.classes.contains("c") && !i.descendants.whole,
                "{k}"
            );
        }
        // Pseudo-elements: their originating element's features.
        let m = map(&[".a p::before", ".b ::after"]);
        assert!(of(&m, b'.', "a").unwrap().descendants.tags.contains("p"));
        assert!(of(&m, b'.', "b").unwrap().descendants.whole);
        // Attribute values and presence are keyed by the name.
        let m = map(&["[data-state=open] .x", "[hidden] .y"]);
        assert!(
            of(&m, b'@', "data-state")
                .unwrap()
                .descendants
                .classes
                .contains("x")
        );
        assert!(
            of(&m, b'@', "hidden")
                .unwrap()
                .descendants
                .classes
                .contains("y")
        );
    }

    #[test]
    fn sibling_sets() {
        let m = map(&[
            ".a + .b",
            ".c ~ .d",
            ".e + * + .f",
            ".g + .h .i",
            ".j ~ div > .k",
        ]);
        let a = of(&m, b'.', "a").unwrap();
        assert_eq!(a.sibling_reach, 1);
        assert!(a.siblings.classes.contains("b") && a.descendants.is_empty());
        let c = of(&m, b'.', "c").unwrap();
        assert_eq!(c.sibling_reach, u32::MAX);
        assert_eq!(of(&m, b'.', "e").unwrap().sibling_reach, 2);
        let g = of(&m, b'.', "g").unwrap();
        assert!(g.siblings.is_empty());
        assert_eq!(g.sibling_descendants_reach, 1);
        assert!(g.sibling_descendants.classes.contains("i"));
        // `.h` is an ancestor of the subject.
        assert!(of(&m, b'.', "h").unwrap().descendants.classes.contains("i"));
        let j = of(&m, b'.', "j").unwrap();
        assert_eq!(j.sibling_descendants_reach, u32::MAX);
        assert!(j.sibling_descendants.classes.contains("k"));
        // Siblings of an ancestor's.
        let m = map(&[".a + .b ~ .c"]);
        assert_eq!(of(&m, b'.', "a").unwrap().sibling_reach, u32::MAX);
        assert_eq!(of(&m, b'.', "b").unwrap().sibling_reach, u32::MAX);
    }

    #[test]
    fn nested_selectors() {
        // `:is()` / `:where()` / `:not()` are flattened.
        let m = map(&[
            "p:is(.x .y)",
            "div:not(.n) .m",
            ":where(.w + .v) .u",
            ":is(.q, .r) .s",
        ]);
        let x = of(&m, b'.', "x").unwrap();
        assert!(x.descendants.tags.contains("p"));
        assert!(of(&m, b'.', "y").is_none());
        assert!(of(&m, b'.', "n").unwrap().descendants.classes.contains("m"));
        let w = of(&m, b'.', "w").unwrap();
        assert_eq!(w.sibling_descendants_reach, 1);
        assert!(w.sibling_descendants.classes.contains("u"));
        assert!(of(&m, b'.', "v").unwrap().descendants.classes.contains("u"));
        assert!(of(&m, b'.', "q").unwrap().descendants.classes.contains("s"));
        // An `:is()` in a reference with a sibling inside.
        let m = map(&[":is(.a + .b) .c", ".d :is(.e, .f)", ".g :is(.h, *)"]);
        let a = of(&m, b'.', "a").unwrap();
        assert!(a.sibling_descendants.classes.contains("c"));
        assert!(of(&m, b'.', "b").unwrap().descendants.classes.contains("c"));
        let d = &of(&m, b'.', "d").unwrap().descendants;
        assert!(d.classes.contains("e") && d.classes.contains("f") && !d.whole);
        assert!(of(&m, b'.', "g").unwrap().descendants.whole);
        // `:nth-*(of S)`: the siblings that may match the compound.
        let m = map(&["li:nth-child(2 of .sel)", ".x:nth-child(1 of .a .b) .y"]);
        let s = of(&m, b'.', "sel").unwrap();
        assert!(!s.nth_of && s.descendants.is_empty());
        let nth = s.nth.as_ref().unwrap();
        assert!(nth.subjects && nth.siblings.tags.contains("li"));
        let b = of(&m, b'.', "b").unwrap().nth.as_ref().unwrap();
        assert!(!b.subjects && b.siblings.classes.contains("x"));
        assert!(b.then.descendants.classes.contains("y"));
        // A feature of S to the left: everything.
        let a = of(&m, b'.', "a").unwrap();
        assert!(a.nth_of && a.descendants.whole);
        // `:lang()`.
        let m = map(&["p:lang(en)"]);
        assert!(of(&m, b'@', "lang").unwrap().descendants.tags.contains("p"));
        // `:has()` compounds: keyed by the compound.
        let m = map(&["body:has(.full) .hero", ".card:has(img)"]);
        assert!(of(&m, b'.', "full").is_none());
        assert_eq!(m.has.len(), 1);
        let inv = m.has.values().next().unwrap();
        assert!(inv.descendants.classes.contains("hero"));
        // Shadow references: the element's flat-tree subtree (the hosts at
        // or below it), the host's, the host or the slotted element alone.
        let m = map(&[
            ":host-context(.dark) .x",
            ":host(.open) .y",
            ":host([disabled])",
            "::slotted(.sel)",
        ]);
        let d = of(&m, b'.', "dark").unwrap();
        assert!(d.shadow == SHADOW_CONTEXT && !d.descendants.whole && !d.siblings.whole);
        assert_eq!(of(&m, b'.', "open").unwrap().shadow, SHADOW_HOST);
        assert_eq!(of(&m, b'@', "disabled").unwrap().shadow, SHADOW_SELF);
        assert_eq!(of(&m, b'.', "sel").unwrap().shadow, SHADOW_SELF);
    }

    #[test]
    fn changed_tokens() {
        let m = map(&[".zone .ad", "[data-x] .y", "#top .z"]);
        let e = |h: &str| m.tokens(&element(h));
        let a = e("<div data-t class='zone other'>");
        let b = e("<div data-t class='other'>");
        // (All classes.)
        assert_eq!(a.len(), 2);
        assert_eq!(b.len(), 1);
        let c = m.changed(&a, &b).unwrap();
        assert!(c.descendants.classes.contains("ad"));
        assert!(m.changed(&a, &a).is_none());
        assert!(
            m.changed(&b, &e("<div data-t class='other more'>"))
                .is_none()
        );
        // Attributes: what the attribute selectors match.
        let x1 = e("<div data-t data-x=1>");
        let x2 = e("<div data-t data-x=2>");
        assert!(m.changed(&x1, &x2).is_none());
        assert!(
            m.changed(&x1, &e("<div data-t>"))
                .unwrap()
                .descendants
                .classes
                .contains("y")
        );
        let m = map(&["[class^=card] .y", "[data-v=a] .z", ":lang(en) .w"]);
        let e = |h: &str| m.tokens(&element(h));
        assert!(
            m.changed(
                &e("<i data-t class='card x'>"),
                &e("<i data-t class='card y'>")
            )
            .is_none()
        );
        assert!(
            m.changed(
                &e("<i data-t class='card x'>"),
                &e("<i data-t class='x card'>")
            )
            .is_some()
        );
        assert!(
            m.changed(&e("<i data-t data-v=b>"), &e("<i data-t data-v=c>"))
                .is_none()
        );
        assert!(
            m.changed(&e("<i data-t data-v=b>"), &e("<i data-t data-v=a>"))
                .is_some()
        );
        // Values read otherwise.
        assert!(
            m.changed(&e("<i data-t lang=fr>"), &e("<i data-t lang=de>"))
                .is_some()
        );
        let m = map(&[".zone .ad", "[data-x] .y", "#top .z"]);
        let e = |h: &str| m.tokens(&element(h));
        let i = m
            .changed(&e("<div data-t id=top>"), &e("<div data-t id=bottom>"))
            .unwrap();
        assert!(i.descendants.classes.contains("z"));
        // The stamp depends on the attribute features only.
        assert_eq!(map(&[".a .b"]).stamp, map(&[".a .c"]).stamp);
        assert_eq!(map(&[".a .b"]).stamp, map(&[".x .b"]).stamp);
        assert_ne!(map(&["[x] .b"]).stamp, map(&["[y] .b"]).stamp);
        assert_ne!(map(&["[x] .b"]).stamp, map(&["[x=a] .b"]).stamp);
        assert_ne!(
            map(&[".a .b"]).content_stamp(),
            map(&[".a .c"]).content_stamp()
        );
    }
}
