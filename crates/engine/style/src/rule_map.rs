//! Rule maps: the rules of a resolution bucketed by their subject
//! compound's most selective key (ID, class, attribute name, type,
//! `:root`, else universal), so that an element is only matched against
//! the rules its own ID, classes, attributes and type may satisfy.
//!
//! Bucket keys are hashes of the (case-folded) names, not the names: a
//! collision only puts the rules of two keys in one bucket (each candidate
//! is matched in full), and maps are merged from per-sheet maps without
//! allocating keys (see [`RuleMap::append`]).
//!
//! Each map also keeps the buckets of its *revalidation* rules alone:
//! those whose matching depends on more than the element's type, ID and
//! classes and those of its ancestors (see [`needs_revalidation`]). Two
//! elements that agree on those (and whose ancestors do) match the other
//! rules alike, so the style sharing cache only matches these to tell
//! whether an element may take a previously styled element's blocks.

use std::hash::Hasher;
use std::sync::Arc;

use rustomium_dom::{ElementData, Namespace, NodeId};

use crate::container::ContainerCondition;
use crate::fxhash::{FxHashMap, FxHasher};
use crate::matching::{AncestorFilter, MatchingContext, ancestor_hashes};
use crate::properties::DeclarationBlock;
use crate::selectors::{Combinator, Component, Selector};
use crate::stylesheet::Origin;

/// One rule in a [`RuleMap`].
#[derive(Debug, Clone)]
pub(crate) struct RuleEntry {
    pub(crate) selectors: Arc<[Selector]>,
    pub(crate) index: usize,
    pub(crate) block: Arc<DeclarationBlock>,
    pub(crate) origin: Origin,
    /// Index into the layer registry of its origin.
    pub(crate) layer: usize,
    pub(crate) order: u32,
    /// Enclosing `@container` conditions (all must hold).
    pub(crate) containers: Option<Arc<[Arc<ContainerCondition>]>>,
    /// Enclosing `@scope` rules (outermost first).
    pub(crate) scopes: Option<Arc<[Arc<crate::stylesheet::ScopeRule>]>>,
    /// Whether whether it applies depends on more than what the style
    /// sharing cache compares (see [`needs_revalidation`]; rules inside
    /// `@container` too).
    pub(crate) revalidate: bool,
    /// Whether it needs revalidation between siblings (see
    /// [`needs_sibling_revalidation`]; implies `revalidate`).
    pub(crate) revalidate_siblings: bool,
    /// Whether it is matched with the ancestor memo (see
    /// [`crate::matching::ancestor_memo`]).
    pub(crate) ancestor_memo: bool,
}

impl RuleEntry {
    pub(crate) fn selector(&self) -> &Selector {
        &self.selectors[self.index]
    }
}

/// A rule in a [`RuleMap`] bucket, with (up to four of) the hashes its
/// ancestors must have ([`ancestor_hashes`]; 0: none), so that the
/// ancestor filter rejects most candidates without touching the rule.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Candidate {
    rule: u32,
    hashes: [u32; 4],
}

impl Candidate {
    fn new(rule: usize, hashes: &[u32]) -> Candidate {
        let mut h = [0; 4];
        // A zero hash is dropped (it would read as "none"): one check less.
        for (slot, &v) in h.iter_mut().zip(hashes.iter().filter(|&&v| v != 0)) {
            *slot = v;
        }
        Candidate {
            rule: u32::try_from(rule).unwrap_or(u32::MAX),
            hashes: h,
        }
    }

    /// Whether the ancestors may match (no false negatives).
    #[inline]
    fn may_match(&self, filter: &AncestorFilter) -> bool {
        self.hashes.iter().all(|&h| h == 0 || filter.may_contain(h))
    }
}

/// A bucket key: the hash of a name, ASCII-lowercased when `fold`.
fn key_hash(s: &str, fold: bool) -> u64 {
    key_hash_bytes(s.as_bytes(), fold)
}

/// [`key_hash`] of a name's bytes.
fn key_hash_bytes(bytes: &[u8], fold: bool) -> u64 {
    let mut h = FxHasher::default();
    let (chunks, rest) = bytes.as_chunks::<8>();
    for c in chunks {
        let mut w = *c;
        if fold {
            w.make_ascii_lowercase();
        }
        h.write_u64(u64::from_le_bytes(w));
    }
    for &b in rest {
        h.write_u8(if fold { b.to_ascii_lowercase() } else { b });
    }
    h.write_usize(bytes.len());
    h.finish()
}

/// Bucket kinds, in order of selectivity.
const BY_ID: u8 = 0;
const BY_CLASS: u8 = 1;
const BY_ATTR: u8 = 2;
const BY_TAG: u8 = 3;
const BY_ROOT: u8 = 4;

/// The most selective bucket key of a compound: (kind, name hash), the
/// kinds in order of selectivity. Looks inside `:is()` / `:where()` with a
/// single compound argument. IDs and classes are case-folded in quirks
/// mode, attribute names always.
fn bucket_key(compound: &[Component], quirks: bool) -> Option<(u8, u64)> {
    let mut key: Option<(u8, u64)> = None;
    let mut consider = |k: (u8, u64)| {
        if key.is_none_or(|old| k.0 < old.0) {
            key = Some(k);
        }
    };
    for c in compound {
        match c {
            Component::Id(id) => consider((BY_ID, key_hash(id, quirks))),
            Component::Class(c, _) => consider((BY_CLASS, key_hash(c, quirks))),
            Component::Attribute(a) => consider((BY_ATTR, key_hash(&a.lower_name, true))),
            Component::LocalName { lower, .. } => consider((BY_TAG, key_hash(lower, false))),
            Component::Root => consider((BY_ROOT, 0)),
            Component::Is(list) | Component::Where(list) if list.len() == 1 => {
                let inner = &list[0];
                if !inner
                    .components
                    .iter()
                    .any(|c| matches!(c, Component::Combinator(_)))
                    && let Some(k) = bucket_key(&inner.components, quirks)
                {
                    consider(k);
                }
            }
            _ => {}
        }
    }
    key
}

/// The local names a compound with no better bucket key can match, when a
/// pseudo-class in it limits them (`:heading()`: `h1`–`h6`; `:link`,
/// `:visited`, `:any-link`: `a` and `area`): its rule goes into each of
/// their type buckets instead of the universal one, so other elements
/// never consider it. (An element has one local name: it finds the rule
/// in one bucket at most.)
fn tag_keys(compound: &[Component]) -> Option<Vec<u64>> {
    for c in compound {
        let names: Vec<&str> = match c {
            Component::Heading(levels) => ["h1", "h2", "h3", "h4", "h5", "h6"]
                .into_iter()
                .zip(1..)
                .filter(|(_, l)| levels.is_empty() || levels.contains(l))
                .map(|(n, _)| n)
                .collect(),
            Component::Link | Component::Visited | Component::AnyLink => vec!["a", "area"],
            _ => continue,
        };
        return Some(names.into_iter().map(|n| key_hash(n, false)).collect());
    }
    None
}

/// The key of an ID for [`RuleMap::mentions_id`] (ASCII-lowercased: it
/// only widens the set, whatever the quirks mode).
pub(crate) fn id_key(id: &str) -> u64 {
    key_hash(id, true)
}

/// Adds the [`id_key`]s of the IDs `selector` mentions (in its arguments
/// too) to `out`.
fn selector_ids(selector: &Selector, out: &mut crate::fxhash::FxHashSet<u64>) {
    for c in &selector.components {
        match c {
            Component::Id(id) => {
                out.insert(id_key(id));
            }
            Component::Is(l)
            | Component::Where(l)
            | Component::Not(l)
            | Component::HostContext(l)
            | Component::Slotted(l)
            | Component::Host(Some(l)) => {
                for s in l.iter() {
                    selector_ids(s, out);
                }
            }
            Component::Has(l) => {
                for r in l.iter() {
                    selector_ids(&r.selector, out);
                }
            }
            Component::Nth(n) => {
                for s in n.of.iter().flatten() {
                    selector_ids(s, out);
                }
            }
            _ => {}
        }
    }
}

/// Whether whether `selector` matches an element depends on more than the
/// local names, namespaces, IDs and classes of the element and its
/// ancestors (and how deep they are): attribute selectors, pseudo-classes
/// (state, structure, `:has()`, ...), sibling combinators, shadow tree
/// selectors. Elements that agree on those match the other selectors
/// alike.
pub(crate) fn needs_revalidation(selector: &Selector) -> bool {
    !selector.components.iter().all(|c| match c {
        Component::Combinator(Combinator::Descendant | Combinator::Child) => true,
        Component::LocalName { .. }
        | Component::Namespace(_)
        | Component::Id(_)
        | Component::Class(_, _)
        | Component::Never
        | Component::Always
        // (Reads the local name and namespace only.)
        | Component::Heading(_) => true,
        Component::Is(list) | Component::Where(list) | Component::Not(list) => {
            list.iter().all(|s| !needs_revalidation(s))
        }
        _ => false,
    })
}

/// Whether whether `selector` matches an element depends on more than its
/// local name, namespace, ID and classes and its parent (and what is
/// above): its subject compound needs revalidation (see
/// [`needs_revalidation`]) or the combinator after it is a sibling
/// combinator. Siblings that agree on those match the other selectors
/// alike: everything else is matched on their common parent and above.
pub(crate) fn needs_sibling_revalidation(selector: &Selector) -> bool {
    let c = &selector.components;
    let end = c
        .iter()
        .position(|x| matches!(x, Component::Combinator(_)))
        .unwrap_or(c.len());
    let subject = Selector {
        components: c[..end].to_vec(),
        specificity: 0,
        pseudo_element: None,
    };
    needs_revalidation(&subject)
        || matches!(
            c.get(end),
            Some(Component::Combinator(
                Combinator::NextSibling | Combinator::LaterSibling | Combinator::Slot
            ))
        )
}

/// The rules of some buckets (all of a map's, or its revalidation rules).
#[derive(Debug, Default, Clone)]
pub(crate) struct Buckets {
    by_id: FxHashMap<u64, Vec<Candidate>>,
    by_class: FxHashMap<u64, Vec<Candidate>>,
    by_tag: FxHashMap<u64, Vec<Candidate>>,
    /// Rules keyed on an attribute name (lowercase) of the subject.
    by_attr: FxHashMap<u64, Vec<Candidate>>,
    /// `:root` rules.
    root: Vec<Candidate>,
    universal: Vec<Candidate>,
}

impl Buckets {
    /// Adds `c` under `key`, or under each of `tags` (see [`tag_keys`])
    /// when the key is not better than a type.
    fn push_rule(&mut self, key: Option<(u8, u64)>, tags: Option<&[u64]>, c: Candidate) {
        match (key, tags) {
            (None | Some((BY_ROOT, _)), Some(tags)) => {
                for &t in tags {
                    self.by_tag.entry(t).or_default().push(c);
                }
            }
            _ => self.push(key, c),
        }
    }

    fn push(&mut self, key: Option<(u8, u64)>, c: Candidate) {
        match key {
            Some((BY_ID, k)) => self.by_id.entry(k).or_default().push(c),
            Some((BY_CLASS, k)) => self.by_class.entry(k).or_default().push(c),
            Some((BY_ATTR, k)) => self.by_attr.entry(k).or_default().push(c),
            Some((BY_TAG, k)) => self.by_tag.entry(k).or_default().push(c),
            Some(_) => self.root.push(c),
            None => self.universal.push(c),
        }
    }

    /// Adds the candidates of `o`, whose rules are at `base` on.
    fn append(&mut self, o: &Buckets, base: u32) {
        fn shift(v: &[Candidate], base: u32) -> impl Iterator<Item = Candidate> + '_ {
            v.iter().map(move |c| Candidate {
                rule: c.rule.saturating_add(base),
                hashes: c.hashes,
            })
        }
        for (dst, src) in [
            (&mut self.by_id, &o.by_id),
            (&mut self.by_class, &o.by_class),
            (&mut self.by_tag, &o.by_tag),
            (&mut self.by_attr, &o.by_attr),
        ] {
            dst.reserve(src.len());
            for (k, v) in src {
                dst.entry(*k).or_default().extend(shift(v, base));
            }
        }
        self.root.extend(shift(&o.root, base));
        self.universal.extend(shift(&o.universal, base));
    }

    /// Candidate rule indices for an element (its bucket keys in
    /// `keys`): the rules of its buckets that its ancestors (in `filter`)
    /// may match. Returns how many the filter rejected.
    fn candidates(
        &self,
        keys: &ElementKeys,
        is_root: bool,
        filter: &AncestorFilter,
        out: &mut Vec<usize>,
    ) -> u64 {
        let mut rejected = 0u64;
        let mut take = |v: &[Candidate], out: &mut Vec<usize>| {
            for c in v {
                if c.may_match(filter) {
                    out.push(c.rule as usize);
                } else {
                    rejected += 1;
                }
            }
        };
        if !self.by_id.is_empty()
            && let Some(id) = keys.id
            && let Some(v) = self.by_id.get(&id)
        {
            take(v, out);
        }
        if !self.by_class.is_empty() {
            for k in &keys.classes {
                if let Some(v) = self.by_class.get(k) {
                    take(v, out);
                }
            }
        }
        if !self.by_tag.is_empty()
            && let Some(v) = self.by_tag.get(&keys.tag)
        {
            take(v, out);
        }
        if !self.by_attr.is_empty() {
            for k in &keys.attrs {
                if let Some(v) = self.by_attr.get(k) {
                    take(v, out);
                }
            }
        }
        if is_root {
            take(&self.root, out);
        }
        take(&self.universal, out);
        rejected
    }
}

/// The bucket keys of an element (see [`bucket_key`]): the hashes of its
/// ID, classes (distinct), type and attribute names (distinct), computed
/// once for all the rule maps it is matched against.
#[derive(Debug, Default, Clone)]
pub(crate) struct ElementKeys {
    id: Option<u64>,
    classes: Vec<u64>,
    tag: u64,
    attrs: Vec<u64>,
}

impl ElementKeys {
    /// Makes these the keys of `e` (reusing the buffers).
    pub(crate) fn fill(&mut self, e: &ElementData, quirks: bool) {
        self.id = e.attribute_ns(None, "id").map(|id| key_hash(id, quirks));
        self.classes.clear();
        if let Some(class) = e.attribute_ns(None, "class") {
            // (ASCII whitespace, by bytes: no UTF-8 decoding.)
            for c in class
                .as_bytes()
                .split(u8::is_ascii_whitespace)
                .filter(|c| !c.is_empty())
            {
                let k = key_hash_bytes(c, quirks);
                if !self.classes.contains(&k) {
                    self.classes.push(k);
                }
            }
        }
        let html = e.namespace == Some(Namespace::Html);
        self.tag = key_hash(&e.local_name, !html);
        self.attrs.clear();
        for a in &e.attributes {
            let k = key_hash(&a.local_name, true);
            if !self.attrs.contains(&k) {
                self.attrs.push(k);
            }
        }
    }
}

/// Rules bucketed by the rightmost compound's most specific key.
#[derive(Debug, Default, Clone)]
pub(crate) struct RuleMap {
    pub(crate) entries: Vec<RuleEntry>,
    all: Buckets,
    /// The rules with [`RuleEntry::revalidate`].
    reval: Buckets,
    /// The rules with [`RuleEntry::revalidate_siblings`].
    reval_siblings: Buckets,
    /// The IDs its selectors mention anywhere ([`id_key`] hashes).
    ids: crate::fxhash::FxHashSet<u64>,
}

impl RuleMap {
    /// A map of `selectors` alone (no declarations), to find the elements
    /// they match ([`RuleMap::matching_elements`]).
    pub(crate) fn of_selectors(selectors: &[Selector], quirks: bool) -> RuleMap {
        let mut map = RuleMap::default();
        let list: Arc<[Selector]> = selectors.iter().cloned().collect();
        let block = Arc::new(DeclarationBlock::default());
        for i in 0..list.len() {
            map.insert(
                RuleEntry {
                    selectors: list.clone(),
                    index: i,
                    block: block.clone(),
                    origin: Origin::Author,
                    layer: 0,
                    order: u32::try_from(i).unwrap_or(u32::MAX),
                    containers: None,
                    scopes: None,
                    revalidate: false,
                    revalidate_siblings: false,
                    ancestor_memo: false,
                },
                quirks,
            );
        }
        map
    }

    /// The elements of `document` (not of its shadow trees) that one of
    /// the selectors matches.
    pub(crate) fn matching_elements(
        &self,
        mctx: &MatchingContext<'_>,
        document: NodeId,
        quirks: bool,
    ) -> Vec<NodeId> {
        let dom = mctx.dom;
        let mut out = Vec::new();
        if self.entries.is_empty() {
            return out;
        }
        let mut filter = AncestorFilter::new();
        // The elements pushed to the filter: the ancestors of the node.
        let mut stack: Vec<NodeId> = Vec::new();
        let mut candidates = Vec::new();
        let mut keys = ElementKeys::default();
        for n in dom.descendants(document) {
            while let Some(&top) = stack.last() {
                if dom.parent(n) == Some(top) {
                    break;
                }
                if let Some(e) = dom.element(top) {
                    filter.pop(e);
                }
                stack.pop();
            }
            let Some(e) = dom.element(n) else { continue };
            candidates.clear();
            let is_root = dom.parent_element(n).is_none();
            keys.fill(e, quirks);
            self.candidates(&keys, is_root, &filter, &mut candidates);
            if candidates
                .iter()
                .any(|&i| mctx.matches(self.entries[i].selector(), n))
            {
                out.push(n);
            }
            filter.push(e);
            stack.push(n);
        }
        out
    }

    /// Adds a rule (its `revalidate` and `ancestor_memo` flags are
    /// computed here).
    pub(crate) fn insert(&mut self, mut entry: RuleEntry, quirks: bool) {
        // (Whether a scoped rule matches depends on the element's
        // ancestors and the element itself as roots and limits.)
        let scoped = entry.scopes.is_some();
        entry.revalidate =
            scoped || entry.containers.is_some() || needs_revalidation(entry.selector());
        entry.revalidate_siblings =
            entry.revalidate && (scoped || needs_sibling_revalidation(entry.selector()));
        entry.ancestor_memo = !scoped && crate::matching::ancestor_memo(entry.selector());
        selector_ids(entry.selector(), &mut self.ids);
        for s in entry.scopes.iter().flat_map(|s| s.iter()) {
            for sel in s.start.iter().chain(&s.end).flat_map(|l| l.iter()) {
                selector_ids(sel, &mut self.ids);
            }
        }
        let compound = entry.selector().rightmost_compound();
        let key = bucket_key(compound, quirks);
        let tags = tag_keys(compound);
        let tags = tags.as_deref();
        let c = Candidate::new(self.entries.len(), &ancestor_hashes(entry.selector()));
        self.all.push_rule(key, tags, c);
        if entry.revalidate {
            self.reval.push_rule(key, tags, c);
        }
        if entry.revalidate_siblings {
            self.reval_siblings.push_rule(key, tags, c);
        }
        self.entries.push(entry);
    }

    /// Adds the rules of `o` after these, their orders shifted by `order`
    /// and their layers mapped through `layers` (by index).
    pub(crate) fn append(&mut self, o: &RuleMap, order: u32, layers: &[usize]) {
        let base = u32::try_from(self.entries.len()).unwrap_or(u32::MAX);
        self.entries.reserve(o.entries.len());
        self.entries.extend(o.entries.iter().map(|e| RuleEntry {
            order: e.order.saturating_add(order),
            layer: layers.get(e.layer).copied().unwrap_or(e.layer),
            ..e.clone()
        }));
        self.all.append(&o.all, base);
        self.reval.append(&o.reval, base);
        self.reval_siblings.append(&o.reval_siblings, base);
        self.ids.extend(o.ids.iter().copied());
    }

    /// Whether a selector of the map mentions the ID whose [`id_key`] is
    /// `id` (if none does, the elements' IDs do not change what they
    /// match: `[id]` and `:target` are revalidated).
    pub(crate) fn mentions_id(&self, id: u64) -> bool {
        !self.ids.is_empty() && self.ids.contains(&id)
    }

    /// Candidate rule indices for an element: the rules of its buckets
    /// that its ancestors (in `filter`) may match. Returns how many the
    /// filter rejected.
    pub(crate) fn candidates(
        &self,
        keys: &ElementKeys,
        is_root: bool,
        filter: &AncestorFilter,
        out: &mut Vec<usize>,
    ) -> u64 {
        self.all.candidates(keys, is_root, filter, out)
    }

    /// The largest buckets (for traces): kind, rules, and the selector of
    /// their first rule.
    pub(crate) fn largest_buckets(&self, n: usize) -> Vec<String> {
        let mut all: Vec<(&str, &[Candidate])> = Vec::new();
        for (kind, m) in [
            ("id", &self.all.by_id),
            ("class", &self.all.by_class),
            ("tag", &self.all.by_tag),
            ("attr", &self.all.by_attr),
        ] {
            all.extend(m.values().map(|v| (kind, v.as_slice())));
        }
        all.push(("root", &self.all.root));
        all.push(("universal", &self.all.universal));
        all.sort_by_key(|(_, v)| std::cmp::Reverse(v.len()));
        all.iter()
            .take(n)
            .map(|(kind, v)| {
                let first = v
                    .first()
                    .map(|c| self.entries[c.rule as usize].selector().describe())
                    .unwrap_or_default();
                format!("{kind} {} ({first})", v.len())
            })
            .collect()
    }

    /// Like [`RuleMap::candidates`], of the revalidation rules alone (of
    /// those between siblings with `siblings`).
    pub(crate) fn revalidation_candidates(
        &self,
        siblings: bool,
        keys: &ElementKeys,
        is_root: bool,
        filter: &AncestorFilter,
        out: &mut Vec<usize>,
    ) -> u64 {
        let b = if siblings {
            &self.reval_siblings
        } else {
            &self.reval
        };
        b.candidates(keys, is_root, filter, out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn reval(s: &str) -> bool {
        let list = crate::selectors::parse_selector_str(s).expect("parses");
        needs_revalidation(&list[0])
    }

    #[test]
    fn plain_selectors_need_no_revalidation() {
        for s in [
            "div",
            ".a",
            "#x",
            "div.a > p .b",
            ":is(.a, .b) span",
            ":not(.a)",
            ":where(.a .b) > i",
            ":heading",
            ":heading(2, 3) b",
        ] {
            assert!(!reval(s), "{s}");
        }
        for s in [
            "[href]",
            "a:hover",
            "li:first-child",
            ".a + .b",
            ".a ~ .b .c",
            ":not([x])",
            ".a:has(.b)",
            ":root .a",
            ":is(.a:focus) .b",
            "p:empty",
            ":lang(en)",
        ] {
            assert!(reval(s), "{s}");
        }
    }

    #[test]
    fn sibling_revalidation_looks_at_the_subject() {
        let sib = |s: &str| {
            let list = crate::selectors::parse_selector_str(s).expect("parses");
            needs_sibling_revalidation(&list[0])
        };
        for s in [
            ".a:hover .b",
            "[x] > p",
            "li:first-child span",
            ".a + .b .c",
            ":has(.x) p",
        ] {
            assert!(!sib(s), "{s}");
        }
        for s in [
            "p:hover",
            "li:first-child",
            ".a + .b",
            ".a ~ p",
            "p[x]",
            "p:has(.x)",
        ] {
            assert!(sib(s), "{s}");
        }
    }

    #[test]
    fn pseudo_classes_of_some_types_go_to_their_type_buckets() {
        let tags = |s: &str| {
            let list = crate::selectors::parse_selector_str(s).expect("parses");
            tag_keys(list[0].rightmost_compound())
        };
        let keys = |names: &[&str]| Some(names.iter().map(|n| key_hash(n, false)).collect());
        assert_eq!(tags(":link"), keys(&["a", "area"]));
        assert_eq!(tags(":visited:active"), keys(&["a", "area"]));
        assert_eq!(tags(".x :any-link"), keys(&["a", "area"]));
        assert_eq!(
            tags(":heading"),
            keys(&["h1", "h2", "h3", "h4", "h5", "h6"])
        );
        assert_eq!(tags(":heading(1, 4)"), keys(&["h1", "h4"]));
        assert_eq!(tags(":heading(7)"), keys(&[]));
        assert_eq!(tags(":link .x"), None);
        assert_eq!(tags(":hover"), None);
        // A better key wins.
        let mut b = Buckets::default();
        let list = crate::selectors::parse_selector_str(".c:link").expect("parses");
        let compound = list[0].rightmost_compound();
        b.push_rule(
            bucket_key(compound, false),
            tag_keys(compound).as_deref(),
            Candidate::new(0, &[]),
        );
        assert!(b.by_tag.is_empty() && b.by_class.len() == 1);
    }

    #[test]
    fn key_hashes_fold() {
        assert_eq!(key_hash("ABCdefGHIjk", true), key_hash("abcdefghijk", true));
        assert_ne!(
            key_hash("ABCdefGHIjk", false),
            key_hash("abcdefghijk", false)
        );
        assert_ne!(key_hash("ab", false), key_hash("abc", false));
    }
}
