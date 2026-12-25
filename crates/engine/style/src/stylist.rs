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
use std::rc::Rc;
use std::sync::Arc;

use rustomium_base::trace::{self, Category};

use rustomium_dom::{DocumentMode, Dom, DomChange, ElementData, Namespace, NodeData, NodeId};

use crate::cascade::{ApplicableBlock, CascadeKey, ComputeInputs, CustomProperties, compute};
use crate::computed::{
    ComputedValues, Content, ContentItem, Device, Display, ElementStyles, StyleLookup,
};
use crate::dependencies::Dependencies;
use crate::invalidation::{FeatureSet, Invalidation, InvalidationMap, Tokens};
use crate::matching::{AncestorFilter, ElementStateProvider, MatchingContext, NoElementState};
use crate::media::{MediaContext, MediaQueryList};
use crate::properties::{DeclarationBlock, LonghandId};
use crate::rule_map::{ElementKeys, RuleEntry, RuleMap};
use crate::selectors::{Combinator, Component, PseudoElement, RelativeSelector, Selector};
use crate::stylesheet::{
    CssRule, FontFaceRule, ImportRule, ImportSource, KeyframesRule, LayerName, Origin, Stylesheet,
};

/// The HTML Standard's rendering defaults (`resources/css/ua.css`).
pub const UA_STYLESHEET: &str = include_str!("../../../../resources/css/ua.css");
/// Quirks-mode additions (`resources/css/quirks.css`).
pub const QUIRKS_STYLESHEET: &str = include_str!("../../../../resources/css/quirks.css");

/// Entries per chunk of a [`NodeTable`].
const NODE_TABLE_CHUNK: usize = 256;

/// A table indexed by node index, stored as shared chunks: cloning it (an
/// incremental restyle starts from a copy of the previous styles) copies
/// one pointer per chunk, and writing to a shared chunk copies only that
/// chunk. Unwritten entries read as `T::default()`.
#[derive(Debug, Clone)]
struct NodeTable<T> {
    chunks: Vec<Option<Arc<Vec<T>>>>,
}

impl<T> Default for NodeTable<T> {
    fn default() -> Self {
        Self { chunks: Vec::new() }
    }
}

impl<T: Clone + Default> NodeTable<T> {
    fn get(&self, i: usize) -> Option<&T> {
        self.chunks
            .get(i / NODE_TABLE_CHUNK)?
            .as_ref()
            .map(|c| &c[i % NODE_TABLE_CHUNK])
    }

    /// The entry at `i` for writing, if its chunk exists.
    fn get_mut(&mut self, i: usize) -> Option<&mut T> {
        let chunk = self.chunks.get_mut(i / NODE_TABLE_CHUNK)?.as_mut()?;
        Some(&mut writable(chunk)[i % NODE_TABLE_CHUNK])
    }

    fn set(&mut self, i: usize, value: T) {
        let c = i / NODE_TABLE_CHUNK;
        if self.chunks.len() <= c {
            self.chunks.resize_with(c + 1, || None);
        }
        let chunk =
            self.chunks[c].get_or_insert_with(|| Arc::new(vec![T::default(); NODE_TABLE_CHUNK]));
        writable(chunk)[i % NODE_TABLE_CHUNK] = value;
    }
}

thread_local! {
    /// Shared chunks copied for writing, and the time it took (traces).
    static CHUNK_COPIES: std::cell::Cell<(u64, u64)> = const { std::cell::Cell::new((0, 0)) };
}

/// A chunk for writing (copied if shared).
fn writable<T: Clone>(chunk: &mut Arc<Vec<T>>) -> &mut Vec<T> {
    if Arc::get_mut(chunk).is_none() && trace::enabled() {
        let t = std::time::Instant::now();
        let copy = Arc::make_mut(chunk);
        let (n, ns) = CHUNK_COPIES.get();
        CHUNK_COPIES.set((n + 1, ns + t.elapsed().as_nanos() as u64));
        return copy;
    }
    Arc::make_mut(chunk)
}

#[cfg(test)]
mod node_table_tests {
    use super::*;

    #[test]
    fn copies_share_chunks_until_written() {
        let mut a: NodeTable<u32> = NodeTable::default();
        assert_eq!(a.get(5), None);
        a.set(5, 7);
        a.set(1000, 9);
        assert_eq!(
            (a.get(5), a.get(6), a.get(1000)),
            (Some(&7), Some(&0), Some(&9))
        );
        assert_eq!(a.get(300), None);
        let mut b = a.clone();
        let shared = |a: &NodeTable<u32>, b: &NodeTable<u32>, i: usize| {
            Arc::ptr_eq(a.chunks[i].as_ref().unwrap(), b.chunks[i].as_ref().unwrap())
        };
        assert!(shared(&a, &b, 0) && shared(&a, &b, 3));
        *b.get_mut(5).unwrap() = 8;
        assert_eq!((a.get(5), b.get(5)), (Some(&7), Some(&8)));
        assert!(!shared(&a, &b, 0) && shared(&a, &b, 3));
    }
}

/// Resolved styles of a document.
#[derive(Debug, Default, Clone)]
pub struct ComputedStyles {
    styles: NodeTable<Option<(u32, ElementStyles)>>,
    /// The custom properties of each styled element (inherited by its
    /// children; kept for incremental restyles).
    custom: NodeTable<Option<Arc<CustomProperties>>>,
    /// What each styled element matched (with its node generation).
    matched: NodeTable<Option<(u32, Arc<MatchedBlocks>)>>,
    /// The rule maps the styles were resolved with.
    cascade: Option<Arc<CascadeData>>,
    /// The `:has()` compounds matched when the styles were resolved.
    has_matches: Arc<HasMatches>,
    /// The rule maps of the shadow trees the styles were resolved with.
    shadow: Arc<ShadowCascades>,
    root: Option<NodeId>,
    /// Each styled element's tokens among the invalidation features, as
    /// of these styles (see [`crate::invalidation`]).
    tokens: NodeTable<Tokens>,
    /// The [`InvalidationMap::stamp`] the tokens were computed with.
    sig_stamp: u64,
    /// Each element's position among its element siblings, counted from
    /// the first and from the last, with its node generation (recorded
    /// when selectors read positions: a removal then restyles only the
    /// siblings whose positions changed).
    positions: NodeTable<Option<(u32, [u32; 2])>>,
    /// Whether `positions` are recorded.
    positions_recorded: bool,
    /// Number of distinct `ComputedValues` allocated for primary styles.
    pub distinct_styles: usize,
    /// Number of styled elements.
    pub styled_elements: usize,
    /// The identity of these styles when they were last sealed (0: never),
    /// the elements whose styles were set or removed since, and how the
    /// sealed identities came about (see [`ComputedStyles::seal`]).
    epoch: u64,
    touched: Vec<NodeId>,
    touched_overflow: bool,
    steps: Option<Arc<StyleStep>>,
}

/// A change between two sealed identities of [`ComputedStyles`]: the
/// elements whose styles were set or removed (`None`: too many to list).
#[derive(Debug)]
struct StyleStep {
    from: u64,
    touched: Option<Box<[NodeId]>>,
    prev: Option<Arc<StyleStep>>,
    depth: u32,
}

/// Most steps kept (older identities are forgotten).
const MAX_STYLE_STEPS: u32 = 16;
/// Most elements listed in a step.
const MAX_TOUCHED: usize = 1 << 16;

static NEXT_STYLES_EPOCH: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

impl ComputedStyles {
    /// Gives these styles an identity (see [`StyleLookup::styles_epoch`]):
    /// a new one if styles were set or removed since the last seal. A
    /// layout that kept data from styles of an earlier identity asks
    /// [`StyleLookup::touched_since`] which elements to look at again.
    pub fn seal(&mut self) -> u64 {
        if self.epoch != 0 && self.touched.is_empty() && !self.touched_overflow {
            return self.epoch;
        }
        let to = NEXT_STYLES_EPOCH.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        if self.epoch != 0 {
            let prev = self.steps.take().filter(|p| p.depth + 1 < MAX_STYLE_STEPS);
            let touched = (!self.touched_overflow)
                .then(|| std::mem::take(&mut self.touched).into_boxed_slice());
            self.steps = Some(Arc::new(StyleStep {
                from: self.epoch,
                touched,
                depth: prev.as_ref().map_or(0, |p| p.depth + 1),
                prev,
            }));
        }
        self.touched.clear();
        self.touched_overflow = false;
        self.epoch = to;
        to
    }

    /// The elements whose styles were set or removed since these styles
    /// had identity `epoch` (see [`ComputedStyles::seal`]), changes not
    /// sealed yet included (elements may repeat); `None` when the journal
    /// does not reach back to it.
    pub fn changed_since(&self, epoch: u64) -> Option<Vec<NodeId>> {
        if epoch == 0 || self.touched_overflow {
            return None;
        }
        let mut out = self.touched.clone();
        if self.epoch == epoch {
            return Some(out);
        }
        let mut at = self.steps.as_deref();
        while let Some(step) = at {
            out.extend_from_slice(step.touched.as_deref()?);
            if step.from == epoch {
                return Some(out);
            }
            at = step.prev.as_deref();
        }
        None
    }

    /// Estimated heap bytes of the journal of restyled elements (see
    /// [`ComputedStyles::seal`]; a diagnostic).
    pub fn journal_bytes(&self) -> usize {
        let mut bytes = self.touched.capacity() * size_of::<NodeId>();
        let mut step = self.steps.as_deref();
        while let Some(s) = step {
            bytes += size_of::<StyleStep>()
                + s.touched
                    .as_ref()
                    .map_or(0, |t| t.len() * size_of::<NodeId>());
            step = s.prev.as_deref();
        }
        bytes
    }

    /// Notes that the styles of `id` were set or removed.
    fn touch(&mut self, id: NodeId) {
        if self.touched_overflow {
            return;
        }
        if self.touched.len() >= MAX_TOUCHED {
            self.touched_overflow = true;
            self.touched = Vec::new();
        } else {
            self.touched.push(id);
        }
    }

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
                self.touch(id);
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
                self.touch(id);
                true
            }
            None => false,
        }
    }

    fn insert(&mut self, id: NodeId, styles: ElementStyles, custom: Arc<CustomProperties>) {
        let i = id.index() as usize;
        self.touch(id);
        self.styles.set(i, Some((id.generation(), styles)));
        self.custom.set(i, Some(custom));
        self.styled_elements += 1;
    }

    /// Records what a styled element matched.
    fn set_matched(&mut self, id: NodeId, m: Arc<MatchedBlocks>) {
        let i = id.index() as usize;
        // (Reads first: writing copies a shared chunk.)
        if let Some(Some((g, old))) = self.matched.get(i)
            && *g == id.generation()
            && Arc::ptr_eq(old, &m)
        {
            return;
        }
        self.matched.set(i, Some((id.generation(), m)));
    }

    /// What `id` matched when it was styled (`None` if it has no styles:
    /// it may have been left out of restyles since, as unrendered).
    fn matched_of(&self, id: NodeId) -> Option<&Arc<MatchedBlocks>> {
        self.element_styles(id)?;
        match self.matched.get(id.index() as usize)? {
            Some((g, m)) if *g == id.generation() => Some(m),
            _ => None,
        }
    }

    /// Records the tokens of a styled element.
    fn set_tokens(&mut self, id: NodeId, tokens: Tokens) {
        let i = id.index() as usize;
        // (Reads first: writing copies a shared chunk.)
        if tokens.is_empty() && self.tokens.get(i).is_none_or(|t| t.is_empty()) {
            return;
        }
        if self.tokens.get(i) == Some(&tokens) {
            return;
        }
        self.tokens.set(i, tokens);
    }

    /// Records the positions of the element children of `parent`.
    fn record_positions(&mut self, dom: &Dom, parent: NodeId) {
        let kids: Vec<NodeId> = dom.element_children(parent).collect();
        let n = kids.len();
        for (i, &k) in kids.iter().enumerate() {
            let clamp = |v: usize| u32::try_from(v).unwrap_or(u32::MAX);
            self.positions.set(
                k.index() as usize,
                Some((k.generation(), [clamp(i), clamp(n - 1 - i)])),
            );
        }
    }

    /// The position recorded for `id` (see [`ComputedStyles::positions`]).
    fn position(&self, id: NodeId) -> Option<[u32; 2]> {
        match self.positions.get(id.index() as usize)? {
            Some((generation, p)) if *generation == id.generation() => Some(*p),
            _ => None,
        }
    }

    /// The tokens `id` had when it was styled.
    fn tokens_of(&self, id: NodeId) -> Option<&[(u64, u64)]> {
        self.element_styles(id)?;
        Some(self.tokens.get(id.index() as usize).map_or(&[], |t| &**t))
    }

    /// Forgets the styles of `id`.
    fn remove(&mut self, id: NodeId) {
        let i = id.index() as usize;
        // (Reads first: writing copies a shared chunk.)
        if matches!(self.styles.get(i), Some(Some(_))) {
            self.styles.set(i, None);
            self.styled_elements = self.styled_elements.saturating_sub(1);
            self.touch(id);
        }
        if matches!(self.custom.get(i), Some(Some(_))) {
            self.custom.set(i, None);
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

    /// What a focus change can restyle with the rule maps these styles
    /// were resolved with, the shadow trees' included
    /// ([`crate::FocusReach::EVERYTHING`] without them).
    pub fn focus_reach(&self) -> crate::FocusReach {
        match &self.cascade {
            Some(c) => self
                .shadow
                .values()
                .fold(c.features.deps.focus, |r, s| r.union(s.features.deps.focus)),
            None => crate::FocusReach::EVERYTHING,
        }
    }

    /// What a change of the hovered or active element can restyle with
    /// the rule maps these styles were resolved with, the shadow trees'
    /// included ([`crate::FocusReach::EVERYTHING`] without them).
    pub fn hover_reach(&self) -> crate::FocusReach {
        match &self.cascade {
            Some(c) => self
                .shadow
                .values()
                .fold(c.features.deps.hover, |r, s| r.union(s.features.deps.hover)),
            None => crate::FocusReach::EVERYTHING,
        }
    }

    /// Whether a change of the `:hover` / `:active` state of `e` may
    /// restyle its descendants (`.menu:hover .item` where `e` may be a
    /// `.menu`).
    pub fn hover_reaches_subtree_of(&self, e: &ElementData) -> bool {
        match &self.cascade {
            Some(c) => std::iter::once(c)
                .chain(self.shadow.values())
                .any(|c| c.features.deps.hover_reaches_subtree_of(e)),
            None => true,
        }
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

    fn styles_epoch(&self) -> Option<u64> {
        (self.epoch != 0 && self.touched.is_empty() && !self.touched_overflow).then_some(self.epoch)
    }

    fn touched_since(&self, epoch: u64) -> Option<Vec<NodeId>> {
        if self.styles_epoch()? == epoch {
            return Some(Vec::new());
        }
        let mut out = Vec::new();
        let mut at = self.steps.as_deref();
        while let Some(step) = at {
            out.extend_from_slice(step.touched.as_deref()?);
            if step.from == epoch {
                return Some(out);
            }
            at = step.prev.as_deref();
        }
        None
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
    /// The presentational hints of SVG elements by what they depend on
    /// (see [`crate::svg::hint_inputs`]): by its hash, the inputs and the
    /// block (`None`: no hints).
    svg_hints: crate::fxhash::FxHashMap<u64, Vec<SvgHints>>,
    /// Computed values of earlier resolves (see [`CascadeMemo`]).
    cascade_memo: CascadeMemo,
    /// With `RUSTOMIUM_STYLE_STATS`: the memo of the rule maps before the
    /// last rebuild, to count the misses it would have answered
    /// (`style.memo.stale_hits`).
    stale_memo: Option<CascadeMemo>,
    /// `var()` substitutions of earlier resolves (see
    /// [`crate::cascade::VarMemo`]).
    var_memo: crate::cascade::VarMemo,
    /// The rule maps of the last document resolve, reused while the same
    /// sheets apply in the same media environment (building them indexes
    /// every rule of every sheet; scripts that force a style flush after
    /// each DOM change would pay that each time).
    cascade_cache: Option<CachedCascade>,
    /// The rule maps of each shadow tree, reused like `cascade_cache`.
    shadow_cache: HashMap<NodeId, CachedCascade>,
    /// The sheets of the `adoptedStyleSheets` lists seen last, with the
    /// lists' versions ([`Dom::adopted_sheets_version`]).
    adopted_sheets: crate::fxhash::FxHashMap<NodeId, (u64, Vec<Arc<Stylesheet>>)>,
    /// The stylesheets of a document or shadow root as of a DOM version
    /// (see [`Stylist::document_stylesheets`]).
    sheet_lists: HashMap<NodeId, (u64, Vec<DocumentStylesheet>)>,
    /// The invalidation features of the last document and shadow rule
    /// maps merged (see [`MergedFeatures`]), by the maps' addresses.
    merged: Option<(Vec<usize>, Arc<MergedFeatures>)>,
    /// The rules of each sheet indexed for a media context (see
    /// [`Stylist::compiled_sheet`]), by the sheet's address.
    compiled: HashMap<usize, CachedSheet>,
    /// The text and sheet of each `<style>` element as last collected.
    owner_sheets: HashMap<NodeId, (String, Arc<Stylesheet>)>,
    /// The loaded `@import`s of `<style>` elements, by their URLs as
    /// written (see [`Stylist::set_style_imports`]).
    style_imports: HashMap<NodeId, StyleImports>,
    /// The sheets made of a text and its imports: elements with the same
    /// ones (the shadow trees of a component) share them.
    imported_sheets: Vec<ImportedSheet>,
    /// The size of `owner_sheets` after its last clean-up (see
    /// [`Stylist::document_stylesheets`]).
    owner_sheets_floor: usize,
    /// Whether a sheet owner changed between two DOM versions (see
    /// [`sheet_owners_changed`]).
    owner_changes: Option<(u64, u64, bool)>,
    /// Whether a sheet owner was removed between two DOM versions, when
    /// known (see [`list_still_current`]).
    owner_removals: Option<(u64, u64, bool)>,
}

/// The invalidation features and references of a document's rule maps and
/// of its shadow trees' together. With shadow trees, an element's tokens
/// and changes are judged with them: a change of an element is invalidated
/// with the references of every tree's rules (only more is restyled than
/// its own tree's would), and shadow references (`:host()`,
/// `:host-context()`, `::slotted()`) reach across trees.
#[derive(Debug, Default)]
struct MergedFeatures {
    inv: InvalidationMap,
    deps: Dependencies,
}

/// A sheet's rules indexed for `media`, `quirks` and `origin`.
#[derive(Debug)]
struct CachedSheet {
    sheet: Arc<Stylesheet>,
    media: MediaContext,
    quirks: bool,
    origin: Origin,
    rules: Arc<CompiledSheet>,
}

/// Rule maps of the shadow trees of a document, by shadow root.
type ShadowCascades = HashMap<NodeId, Arc<CascadeData>>;

/// Rule maps built from `sheets` (by identity) for `media` and `quirks`.
#[derive(Debug)]
struct CachedCascade {
    sheets: Vec<Arc<Stylesheet>>,
    /// The number of `CSS.registerProperty()` registrations (they are
    /// only ever added).
    script_registrations: usize,
    media: MediaContext,
    quirks: bool,
    data: Arc<CascadeData>,
}

impl Default for Stylist {
    fn default() -> Self {
        Self::new()
    }
}

/// The layer tree of one origin.
#[derive(Debug, Default, Clone)]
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
#[derive(Debug, Default, Clone)]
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
    /// `@position-try` rules by name (the last one defined wins).
    position_try: HashMap<Arc<str>, Arc<crate::stylesheet::PositionTryRule>>,
    /// `@property` rules in order.
    property_rules: Vec<Arc<crate::registry::PropertyRegistration>>,
    /// The registered custom properties (`@property` rules and
    /// `CSS.registerProperty()`; document cascades only).
    registry: Arc<crate::registry::Registry>,
    /// Whether any `@container` rule was collected.
    has_container_rules: bool,
    /// What the selectors depend on beyond each element and its ancestors
    /// (for incremental restyles).
    features: SelectorFeatures,
    /// The sheets the maps were built from: UA and user sheets, then
    /// author sheets (document cascades only; see [`rule_changes`]).
    sheets: (Vec<Arc<Stylesheet>>, Vec<Arc<Stylesheet>>),
    /// The media and quirks mode they were built for.
    built_for: Option<(MediaContext, bool)>,
}

/// Selector features that make an element's style depend on more than the
/// element itself and its ancestors.
#[derive(Debug, Default, Clone)]
struct SelectorFeatures {
    /// The compounds with `:has()` (their subjects depend on descendants
    /// or later siblings).
    has: HasSubjects,
    /// Sibling combinators and structural pseudo-classes (`:nth-*`,
    /// `:only-child`, ...): the siblings (when children come and go).
    siblings: bool,
    /// Sibling combinators (`+`, `~`): an element's own changes reach the
    /// siblings after it.
    sibling_combinators: bool,
    /// `:nth-*(… of S)`: an element's own changes reach all its siblings.
    nth_of: bool,
    /// `:empty`: the children (text included).
    empty: bool,
    /// `:dir()`: text content (`dir=auto`).
    dir: bool,
    /// `:valid`, `:invalid`, `:default`: form and fieldset descendants.
    validity: bool,
    /// What the selectors read of other elements than the one they style.
    deps: Dependencies,
    /// What changes of classes, IDs and attributes restyle.
    inv: InvalidationMap,
    /// The invalidation of each `:has()` compound of `has` (by index)
    /// matched against other elements than the subject (`None` for the
    /// others).
    has_inv: Vec<Option<Invalidation>>,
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
    /// A relative selector has sibling combinators inside (`:has(.a ~ .b
    /// .c)`, `:has(:is(.a + .b))`): a change of an element changes what
    /// the subtrees of its later siblings match.
    inner_siblings: bool,
    /// A relative selector reads the ancestors' attributes (`:lang()`,
    /// `:dir()`): a change of an element can change what compounds inside
    /// its subtree match.
    reads_ancestors: bool,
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
    /// For each compound, whether it is (inside) a reference to another
    /// element than the one a rule styles (`.a:has(.b) .c`): a change of
    /// whether it matches reaches that element's descendants or siblings.
    referenced: Vec<bool>,
    /// The compounds by their key (its feature key: see
    /// [`crate::invalidation::feature_key`]; `t` for types), and those
    /// keyed [`HasKey::Any`]: an element is only matched against those its
    /// ID, classes and type may satisfy.
    by_key: crate::fxhash::FxHashMap<u64, Vec<usize>>,
    any_compounds: Vec<usize>,
    /// For each compound, the feature keys of what it reads that an
    /// attribute change can change (sorted; see
    /// [`crate::invalidation::read_features`]), and whether it reads state
    /// changing without attributes: a change of an element's attributes
    /// only changes whether its ancestors match the compounds that read
    /// one of the features that changed.
    reads: Vec<(Box<[u64]>, bool)>,
    /// For each compound, the keys of the inserted or removed elements
    /// that can change whether it matches (sorted; see
    /// [`has_tree_reads`]; `None`: any insertion or removal).
    tree_reads: Vec<Option<Box<[u64]>>>,
}

/// What changes may have changed for the elements a `:has()` compound is
/// evaluated on (see [`HasSubjects::reads`] and [`HasSubjects::tree_reads`]).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum HasTouch {
    /// Anything (text, elements without tokens, changes outside the
    /// document).
    All,
    Some {
        /// Attributes changed, with these feature keys (sorted), and state
        /// outside attributes.
        data: bool,
        attrs: Vec<u64>,
        /// Elements inserted or removed below, with these keys (sorted; see
        /// [`tree_keys`]).
        tree: Vec<u64>,
        /// Children inserted or removed: positions, siblings, emptiness.
        structural: bool,
    },
}

impl HasTouch {
    /// Attributes with feature keys `attrs` changed.
    fn attributes(mut attrs: Vec<u64>) -> HasTouch {
        attrs.sort_unstable();
        attrs.dedup();
        HasTouch::Some {
            data: true,
            attrs,
            tree: Vec::new(),
            structural: false,
        }
    }

    /// Elements with `tree` keys inserted or removed (none: other nodes).
    fn tree(mut tree: Vec<u64>) -> HasTouch {
        tree.sort_unstable();
        tree.dedup();
        HasTouch::Some {
            data: false,
            attrs: Vec::new(),
            tree,
            structural: true,
        }
    }

    fn union(&self, o: &HasTouch) -> HasTouch {
        fn merged(a: &[u64], b: &[u64]) -> Vec<u64> {
            let mut v: Vec<u64> = a.iter().chain(b).copied().collect();
            v.sort_unstable();
            v.dedup();
            v
        }
        match (self, o) {
            (
                HasTouch::Some {
                    data: d1,
                    attrs: a1,
                    tree: t1,
                    structural: s1,
                },
                HasTouch::Some {
                    data: d2,
                    attrs: a2,
                    tree: t2,
                    structural: s2,
                },
            ) => HasTouch::Some {
                data: *d1 || *d2,
                attrs: merged(a1, a2),
                tree: merged(t1, t2),
                structural: *s1 || *s2,
            },
            _ => HasTouch::All,
        }
    }

    /// Whether `self` covers `o` (a walk with `o` need not go on).
    fn covers(&self, o: &HasTouch) -> bool {
        let sub = |a: &[u64], b: &[u64]| b.iter().all(|k| a.binary_search(k).is_ok());
        match (self, o) {
            (HasTouch::All, _) => true,
            (HasTouch::Some { .. }, HasTouch::All) => false,
            (
                HasTouch::Some {
                    data: d1,
                    attrs: a1,
                    tree: t1,
                    structural: s1,
                },
                HasTouch::Some {
                    data: d2,
                    attrs: a2,
                    tree: t2,
                    structural: s2,
                },
            ) => (*d1 || !*d2) && (*s1 || !*s2) && sub(a1, a2) && sub(t1, t2),
        }
    }

    /// Whether a compound reading `reads` (attributes and state) and
    /// `tree_reads` (inserted and removed elements) may match differently.
    fn reaches(&self, reads: &(Box<[u64]>, bool), tree_reads: Option<&[u64]>) -> bool {
        match self {
            HasTouch::All => true,
            HasTouch::Some {
                data,
                attrs,
                tree,
                structural,
            } => {
                (*data && (reads.1 || reads.0.iter().any(|k| attrs.binary_search(k).is_ok())))
                    || match tree_reads {
                        None => *structural || !tree.is_empty(),
                        Some(keys) => keys.iter().any(|k| tree.binary_search(k).is_ok()),
                    }
            }
        }
    }
}

/// The key every element has (see [`tree_keys`]).
fn any_element_key() -> u64 {
    crate::invalidation::feature_key(b'*', "")
}

/// Adds the keys of `e` an inserted or removed element can be found by
/// (see [`HasSubjects::tree_reads`]): its type, ID, classes and attribute
/// names (ASCII-lowercased), and [`any_element_key`].
fn tree_keys(e: &ElementData, out: &mut Vec<u64>) {
    let fk = crate::invalidation::feature_key;
    out.push(any_element_key());
    out.push(fk(b't', &e.local_name));
    for a in &e.attributes {
        out.push(fk(b'@', &a.local_name));
    }
    if let Some(id) = e.attribute_ns(None, "id") {
        out.push(fk(b'#', id));
    }
    if let Some(class) = e.attribute_ns(None, "class") {
        for c in class.split_ascii_whitespace() {
            out.push(fk(b'.', c));
        }
    }
}

/// What insertions and removals below a `:has()` compound's subject can
/// change its match through (see [`HasSubjects::tree_reads`]): for each
/// relative selector of its `:has()`s, a key the subject of the relative
/// selector must have (see [`tree_keys`]). `None` when positions,
/// siblings, emptiness or text matter (sibling combinators, `:nth-*`,
/// `:empty`, `:dir()`, nested `:has()`, ...), in the arguments or in the
/// compound itself.
///
/// Inserting or removing a subtree keeps the ancestors and attributes of
/// every other element: a relative selector without those can only match
/// differently through a subject inside the subtree.
fn has_tree_reads(components: &[Component], out: &mut Vec<u64>) -> bool {
    fn structural(components: &[Component]) -> bool {
        components.iter().any(|c| match c {
            Component::Combinator(Combinator::NextSibling | Combinator::LaterSibling)
            | Component::Empty
            | Component::Nth(_)
            | Component::OnlyChild
            | Component::OnlyOfType
            | Component::Dir(_)
            | Component::Has(_)
            | Component::Host(_)
            | Component::HostContext(_)
            | Component::Slotted(_) => true,
            Component::Is(l) | Component::Where(l) | Component::Not(l) => {
                l.iter().any(|s| structural(&s.components))
            }
            _ => false,
        })
    }
    for c in components {
        match c {
            Component::Empty
            | Component::Nth(_)
            | Component::OnlyChild
            | Component::OnlyOfType
            | Component::Dir(_) => return false,
            Component::Is(l) | Component::Where(l) | Component::Not(l) => {
                for s in l.iter() {
                    if !has_tree_reads(&s.components, out) {
                        return false;
                    }
                }
            }
            Component::Has(rels) => {
                for r in rels.iter() {
                    if matches!(
                        r.combinator,
                        Combinator::NextSibling | Combinator::LaterSibling
                    ) || structural(&r.selector.components)
                    {
                        return false;
                    }
                    // The relative selector's subject: its first compound
                    // (components are right to left).
                    let fk = crate::invalidation::feature_key;
                    let subject = r
                        .selector
                        .components
                        .iter()
                        .take_while(|c| !matches!(c, Component::Combinator(_)));
                    let mut key = None;
                    for c in subject {
                        let (rank, k) = match c {
                            Component::Id(id) => (0, fk(b'#', id)),
                            Component::Class(c, _) => (1, fk(b'.', c)),
                            Component::Attribute(a) => (2, fk(b'@', &a.lower_name)),
                            Component::LocalName { lower, .. } => (3, fk(b't', lower)),
                            _ => continue,
                        };
                        if key.is_none_or(|(r, _)| rank < r) {
                            key = Some((rank, k));
                        }
                    }
                    out.push(key.map_or_else(any_element_key, |(_, k)| k));
                }
            }
            _ => {}
        }
    }
    true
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
            | Component::Class(_, _)
            | Component::Attribute(_)
            | Component::RelativeAnchor => {}
            _ => return None,
        }
    }
    Some(depth)
}

/// The most selective simple selector of a `:has()` compound (ASCII
/// lowercase).
#[derive(Debug, Clone, PartialEq)]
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

/// Interned [`HasTouch`]es (index 0: [`HasTouch::All`]).
#[derive(Debug)]
struct Touches {
    list: Vec<HasTouch>,
    ids: crate::fxhash::FxHashMap<HasTouch, usize>,
}

impl Default for Touches {
    fn default() -> Self {
        let mut ids = crate::fxhash::FxHashMap::default();
        ids.insert(HasTouch::All, 0);
        Touches {
            list: vec![HasTouch::All],
            ids,
        }
    }
}

impl Touches {
    fn id(&mut self, t: HasTouch) -> usize {
        if let Some(&i) = self.ids.get(&t) {
            return i;
        }
        self.list.push(t.clone());
        self.ids.insert(t, self.list.len() - 1);
        self.list.len() - 1
    }

    fn merge(&mut self, a: usize, b: usize) -> usize {
        if a == b || a == 0 {
            return a;
        }
        if b == 0 {
            return 0;
        }
        let u = self.list[a].union(&self.list[b]);
        self.id(u)
    }

    fn covers(&self, a: usize, b: usize) -> bool {
        a == b || self.list[a].covers(&self.list[b])
    }
}

/// Which `:has()` compounds (by index in [`HasSubjects::compounds`]) match
/// which elements, as of a resolve (for incremental restyles).
type HasMatches = crate::fxhash::FxHashSet<(usize, NodeId)>;

impl HasSubjects {
    /// Adds the compounds of `o` after its own (their indices shift by
    /// the number of its compounds).
    fn union(&mut self, o: &HasSubjects) {
        let base = self.compounds.len();
        self.any |= o.any;
        self.siblings |= o.siblings;
        self.inner_siblings |= o.inner_siblings;
        self.reads_ancestors |= o.reads_ancestors;
        self.ids.extend(o.ids.iter().cloned());
        self.classes.extend(o.classes.iter().cloned());
        self.tags.extend(o.tags.iter().cloned());
        self.compounds.extend(o.compounds.iter().cloned());
        self.reach.extend(o.reach.iter().copied());
        self.referenced.extend(o.referenced.iter().copied());
        self.reads.extend(o.reads.iter().cloned());
        self.tree_reads.extend(o.tree_reads.iter().cloned());
        for (k, v) in &o.by_key {
            self.by_key
                .entry(*k)
                .or_default()
                .extend(v.iter().map(|i| i + base));
        }
        self.any_compounds
            .extend(o.any_compounds.iter().map(|i| i + base));
    }

    fn is_empty(&self) -> bool {
        !self.any && self.ids.is_empty() && self.classes.is_empty() && self.tags.is_empty()
    }

    /// Records the compound `has` (simple selectors) holding `:has()`;
    /// `compound` is the one whose simple selectors its elements match
    /// (`has` itself, or the compound it is an argument of).
    fn add(
        &mut self,
        compound: &[Component],
        has: &[Component],
        relative: &[RelativeSelector],
        referenced: bool,
    ) {
        if relative.iter().any(|r| {
            matches!(
                r.combinator,
                Combinator::NextSibling | Combinator::LaterSibling
            )
        }) {
            self.siblings = true;
        }
        fn reads_ancestors(components: &[Component]) -> bool {
            components.iter().any(|c| match c {
                Component::Lang(_) | Component::Dir(_) => true,
                Component::Is(l) | Component::Where(l) | Component::Not(l) => {
                    l.iter().any(|s| reads_ancestors(&s.components))
                }
                Component::Nth(n) => {
                    n.of.as_ref()
                        .is_some_and(|l| l.iter().any(|s| reads_ancestors(&s.components)))
                }
                _ => false,
            })
        }
        if relative
            .iter()
            .any(|r| reads_ancestors(&r.selector.components))
        {
            self.reads_ancestors = true;
        }
        fn inner_siblings(components: &[Component]) -> bool {
            components.iter().any(|c| match c {
                Component::Combinator(Combinator::NextSibling | Combinator::LaterSibling) => true,
                Component::Is(l) | Component::Where(l) | Component::Not(l) => {
                    l.iter().any(|s| inner_siblings(&s.components))
                }
                Component::Nth(n) => n.of.is_some(),
                _ => false,
            })
        }
        // (The relative selector ends with its leading combinator and the
        // anchor.)
        if relative.iter().any(|r| {
            let c = &r.selector.components;
            let end = c
                .iter()
                .rposition(|x| matches!(x, Component::Combinator(_)))
                .unwrap_or(c.len());
            inner_siblings(&c[..end])
        }) {
            self.inner_siblings = true;
        }
        let id = compound.iter().find_map(|c| match c {
            Component::Id(id) => Some(id),
            _ => None,
        });
        let class = compound.iter().find_map(|c| match c {
            Component::Class(c, _) => Some(c),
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
        let index = self.compounds.len();
        let fk = crate::invalidation::feature_key;
        match &key {
            HasKey::Id(k) => self.by_key.entry(fk(b'#', k)).or_default().push(index),
            HasKey::Class(k) => self.by_key.entry(fk(b'.', k)).or_default().push(index),
            HasKey::Tag(k) => self.by_key.entry(fk(b't', k)).or_default().push(index),
            HasKey::Any => self.any_compounds.push(index),
        }
        // What it reads: its own simple selectors and its arguments'
        // (and those of `compound` it is matched as part of).
        let mut keys = Vec::new();
        let mut state = crate::invalidation::read_features(&selector.components, &mut keys);
        state |= crate::invalidation::read_features(compound, &mut keys);
        keys.sort_unstable();
        keys.dedup();
        self.reads.push((keys.into_boxed_slice(), state));
        let mut tree = Vec::new();
        let tree_reads = (has_tree_reads(&selector.components, &mut tree)
            && has_tree_reads(compound, &mut tree))
        .then(|| {
            tree.sort_unstable();
            tree.dedup();
            tree.into_boxed_slice()
        });
        self.tree_reads.push(tree_reads);
        self.compounds.push((key, selector));
        self.reach.push(reach);
        self.referenced.push(referenced);
    }

    /// The compounds whose key `e` has (in order).
    fn candidates(&self, e: &ElementData) -> Vec<usize> {
        let mut out = Vec::new();
        self.candidates_into(e, &mut out);
        out
    }

    /// [`HasSubjects::candidates`] into `out` (cleared first).
    fn candidates_into(&self, e: &ElementData, out: &mut Vec<usize>) {
        out.clear();
        out.extend_from_slice(&self.any_compounds);
        if !self.by_key.is_empty() {
            // (Feature keys hash ASCII-lowercased names: no allocation.)
            let fk = crate::invalidation::feature_key;
            let mut add = |key: u64| {
                if let Some(v) = self.by_key.get(&key) {
                    out.extend_from_slice(v);
                }
            };
            if let Some(id) = e.attribute_ns(None, "id") {
                add(fk(b'#', id));
            }
            if let Some(class) = e.attribute_ns(None, "class") {
                for c in class.split_ascii_whitespace() {
                    add(fk(b'.', c));
                }
            }
            add(fk(b't', &e.local_name));
            out.sort_unstable();
            out.dedup();
        }
    }

    /// The `:has()` compounds `element` matches now.
    fn matches_of<'s>(
        &'s self,
        mctx: &'s MatchingContext<'_>,
        element: NodeId,
        e: &'s ElementData,
    ) -> impl Iterator<Item = usize> + 's {
        self.candidates(e)
            .into_iter()
            .filter(move |&i| mctx.matches(&self.compounds[i].1, element))
    }

    /// The matches of `self`'s compounds, given those of `old` (other rule
    /// maps) in `old_matches`: carried over for the compounds both have,
    /// found in the document for the others.
    fn remap_matches(
        &self,
        old: &HasSubjects,
        old_matches: &Arc<HasMatches>,
        mctx: &MatchingContext<'_>,
        document: NodeId,
    ) -> Arc<HasMatches> {
        if self.compounds == old.compounds {
            return old_matches.clone();
        }
        // New index of each old compound (several new ones may be equal).
        let mut to_new: crate::fxhash::FxHashMap<usize, Vec<usize>> = Default::default();
        let mut fresh = Vec::new();
        for (j, c) in self.compounds.iter().enumerate() {
            match old.compounds.iter().position(|o| o == c) {
                Some(i) => to_new.entry(i).or_default().push(j),
                None => fresh.push(j),
            }
        }
        let mut out = HasMatches::default();
        for &(i, n) in old_matches.iter() {
            if let Some(js) = to_new.get(&i) {
                out.extend(js.iter().map(|&j| (j, n)));
            }
        }
        if !fresh.is_empty() {
            let dom = mctx.dom;
            for n in dom.descendants(document) {
                let Some(e) = dom.element(n) else { continue };
                for &j in &fresh {
                    let (key, sel) = &self.compounds[j];
                    if key.matches(e) && mctx.matches(sel, n) {
                        out.insert((j, n));
                    }
                }
            }
        }
        Arc::new(out)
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

impl CascadeData {
    /// Whether a selector of its maps mentions the ID whose
    /// [`crate::rule_map::id_key`] is `id`.
    fn mentions_id(&self, id: u64) -> bool {
        [
            &self.primary,
            &self.host,
            &self.slotted,
            &self.before,
            &self.after,
            &self.marker,
            &self.selection,
            &self.backdrop,
        ]
        .iter()
        .any(|m| m.mentions_id(id))
    }

    fn maps_mut(&mut self) -> [&mut RuleMap; 8] {
        [
            &mut self.primary,
            &mut self.host,
            &mut self.slotted,
            &mut self.before,
            &mut self.after,
            &mut self.marker,
            &mut self.selection,
            &mut self.backdrop,
        ]
    }

    /// Maps with no rules yet.
    fn empty() -> CascadeData {
        CascadeData {
            layers: [
                LayerRegistry::new(),
                LayerRegistry::new(),
                LayerRegistry::new(),
            ],
            ..Default::default()
        }
    }

    /// Adds the rules of a compiled sheet of `origin` after those added
    /// before (`order`: the style rules counted so far, advanced). Its layers join this origin's layer tree in
    /// the order they are declared, as when the sheet's rules are walked
    /// after the earlier sheets'.
    fn append(&mut self, c: &CompiledSheet, origin: Origin, order: &mut u32) {
        let registry = &mut self.layers[origin_index(origin)];
        let mut layers = vec![0usize; c.layers.nodes.len()];
        // (A child layer is created after its parent: parents first.)
        for p in 0..c.layers.nodes.len() {
            for &ch in &c.layers.nodes[p].1 {
                layers[ch] = registry.child(layers[p], &c.layers.nodes[ch].0);
            }
        }
        for (dst, src) in self.maps_mut().into_iter().zip(&c.maps) {
            if !src.entries.is_empty() {
                dst.append(src, *order, &layers);
            }
        }
        self.font_faces.extend(c.font_faces.iter().cloned());
        self.property_rules.extend(c.properties.iter().cloned());
        for k in &c.keyframes {
            self.keyframes.insert(k.name.clone(), k.clone());
        }
        for r in &c.position_try {
            self.position_try.insert(r.name.clone(), r.clone());
        }
        self.has_container_rules |= c.has_container_rules;
        *order = order.saturating_add(c.rules);
    }
}

impl SelectorFeatures {
    /// Adds the features of `o` (unfinished: see [`SelectorFeatures::finish`]).
    fn union(&mut self, o: &SelectorFeatures) {
        self.has.union(&o.has);
        self.siblings |= o.siblings;
        self.sibling_combinators |= o.sibling_combinators;
        self.nth_of |= o.nth_of;
        self.empty |= o.empty;
        self.dir |= o.dir;
        self.validity |= o.validity;
        self.deps.union(&o.deps);
        self.inv.union(&o.inv);
    }

    /// Computes the stamps and the `:has()` compounds' invalidations once
    /// every selector was scanned or added.
    fn finish(&mut self) {
        self.deps.finish();
        self.inv.finish();
        self.has_inv = self
            .has
            .compounds
            .iter()
            .map(|(_, s)| self.inv.of_has_compound(&s.components).cloned())
            .collect();
    }

    fn scan(&mut self, selector: &Selector) {
        self.scan_in(selector, None, false);
    }

    /// Scans `selector`; `outer` is the compound it is an argument of
    /// (`:is()`, `:not()`, ...), whose element its subject compound
    /// also matches.
    fn scan_in(&mut self, selector: &Selector, outer: Option<&[Component]>, in_ref: bool) {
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
                            Component::Id(_) | Component::Class(_, _) | Component::LocalName { .. }
                        )
                    });
                    let referenced = in_ref || i > 0;
                    match outer {
                        Some(o) if !keyed && i == 0 => {
                            self.has.add(o, compound, relative, referenced);
                        }
                        _ => self.has.add(compound, compound, relative, referenced),
                    }
                    for r in relative.iter() {
                        self.scan_in(&r.selector, None, true);
                    }
                }
            }
        }
        for (i, compound) in selector
            .components
            .split(|c| matches!(c, Component::Combinator(_)))
            .enumerate()
        {
            for c in compound {
                match c {
                    Component::Is(list) | Component::Where(list) | Component::Not(list) => {
                        for s in list.iter() {
                            self.scan_in(s, Some(compound), in_ref || i > 0);
                        }
                    }
                    // `:nth-*(of S)` counts the siblings matching S (its
                    // `:has()` compounds are matched against them).
                    Component::Nth(n) => {
                        for s in n.of.iter().flat_map(|l| l.iter()) {
                            self.scan_in(s, None, true);
                        }
                    }
                    // Other elements than the compound's.
                    Component::HostContext(list)
                    | Component::Slotted(list)
                    | Component::Host(Some(list)) => {
                        for s in list.iter() {
                            self.scan_in(s, None, true);
                        }
                    }
                    _ => {}
                }
            }
        }
        for c in &selector.components {
            match c {
                Component::Combinator(Combinator::NextSibling | Combinator::LaterSibling) => {
                    self.siblings = true;
                    self.sibling_combinators = true;
                }
                Component::Nth(n) => {
                    self.siblings = true;
                    self.nth_of |= n.of.is_some();
                }
                Component::OnlyChild | Component::OnlyOfType => self.siblings = true,
                Component::Empty => self.empty = true,
                Component::Dir(_) => self.dir = true,
                Component::Valid | Component::Invalid | Component::Default => {
                    self.validity = true;
                }
                _ => {}
            }
        }
    }
}

fn origin_index(o: Origin) -> usize {
    match o {
        Origin::UserAgent => 0,
        Origin::User => 1,
        Origin::Author => 2,
    }
}

/// The rules of one stylesheet (with its imports) for a media context,
/// as rule maps of their own: [`CascadeData::append`] merges them into a
/// resolution's maps. Cached by sheet (see [`Stylist::compiled_sheet`]):
/// inserting, removing or changing one sheet indexes only that sheet's
/// rules again.
#[derive(Debug, Default)]
struct CompiledSheet {
    /// The maps, as [`CascadeData::maps`] orders them; orders count from 1
    /// within the sheet and layers index `layers`.
    maps: [RuleMap; 8],
    /// The layers the sheet declares (index 0: the unlayered root).
    layers: LayerRegistry,
    /// Style rules counted (the orders its rules take).
    rules: u32,
    font_faces: Vec<FontFaceRule>,
    /// `@keyframes` rules in order.
    keyframes: Vec<Arc<KeyframesRule>>,
    /// `@position-try` rules in order.
    position_try: Vec<Arc<crate::stylesheet::PositionTryRule>>,
    /// `@property` rules in order.
    properties: Vec<Arc<crate::registry::PropertyRegistration>>,
    has_container_rules: bool,
    /// The selector features of its rules, unfinished (see
    /// [`SelectorFeatures::finish`]).
    features: SelectorFeatures,
}

/// Map slots of [`CompiledSheet::maps`] (as [`CascadeData::maps`]).
const MAP_PRIMARY: usize = 0;
const MAP_HOST: usize = 1;
const MAP_SLOTTED: usize = 2;
const MAP_BEFORE: usize = 3;
const MAP_AFTER: usize = 4;
const MAP_MARKER: usize = 5;
const MAP_SELECTION: usize = 6;
const MAP_BACKDROP: usize = 7;

impl CompiledSheet {
    /// Indexes the rules of `sheet` (of `origin`) that apply for `media`.
    fn compile(
        sheet: &Stylesheet,
        origin: Origin,
        media: &MediaContext,
        quirks: bool,
    ) -> CompiledSheet {
        let mut c = Collector {
            out: CompiledSheet {
                layers: LayerRegistry::new(),
                ..Default::default()
            },
            media,
            quirks,
            containers: Vec::new(),
            scopes: Vec::new(),
        };
        c.add_sheet(sheet, origin, 0, 0);
        let mut out = c.out;
        let mut f = SelectorFeatures::default();
        for map in &out.maps {
            for entry in &map.entries {
                f.scan(entry.selector());
                f.deps.scan(entry.selector());
                f.inv.scan(entry.selector());
                // The roots and limits of scoped rules: what an element of
                // them, or below them, matches depends on them.
                for s in entry.scopes.iter().flat_map(|s| s.iter()) {
                    for sel in s.start.iter().chain(&s.end).flat_map(|l| l.iter()) {
                        let mut below = vec![Component::Combinator(
                            crate::selectors::Combinator::Descendant,
                        )];
                        below.extend(sel.components.iter().cloned());
                        let below = Selector {
                            components: below,
                            specificity: sel.specificity,
                            pseudo_element: None,
                        };
                        for x in [sel, &below] {
                            f.scan(x);
                            f.deps.scan(x);
                            f.inv.scan(x);
                        }
                    }
                }
            }
        }
        out.features = f;
        out
    }
}

struct Collector<'a> {
    out: CompiledSheet,
    media: &'a MediaContext,
    quirks: bool,
    /// The `@container` rules enclosing the rules being added.
    containers: Vec<Arc<crate::container::ContainerCondition>>,
    /// The `@scope` rules enclosing them (outermost first).
    scopes: Vec<Arc<crate::stylesheet::ScopeRule>>,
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
                    self.out.rules += 1;
                    if !sr.block.is_empty() {
                        for (index, sel) in sr.selectors.iter().enumerate() {
                            let slot = match sel.pseudo_element {
                                None if sel.is_slotted() => MAP_SLOTTED,
                                None if sel.targets_host() => MAP_HOST,
                                None => MAP_PRIMARY,
                                Some(PseudoElement::Before) => MAP_BEFORE,
                                Some(PseudoElement::After) => MAP_AFTER,
                                Some(PseudoElement::Marker) => MAP_MARKER,
                                // Custom highlights are kept with
                                // `::selection` (both highlight
                                // pseudo-elements, matched by kind).
                                Some(PseudoElement::Selection | PseudoElement::Highlight(_)) => {
                                    MAP_SELECTION
                                }
                                Some(PseudoElement::Backdrop) => MAP_BACKDROP,
                                Some(PseudoElement::Unsupported) => continue,
                            };
                            self.out.maps[slot].insert(
                                RuleEntry {
                                    selectors: sr.selectors.clone(),
                                    index,
                                    block: sr.block.clone(),
                                    origin,
                                    layer,
                                    order: self.out.rules,
                                    containers: (!self.containers.is_empty())
                                        .then(|| self.containers.clone().into()),
                                    scopes: (!self.scopes.is_empty())
                                        .then(|| self.scopes.clone().into()),
                                    revalidate: false,
                                    revalidate_siblings: false,
                                    ancestor_memo: false,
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
                    self.out.has_container_rules = true;
                    self.containers.push(cond.clone());
                    self.add_rules(rules, sheet, origin, layer, depth);
                    self.containers.pop();
                }
                CssRule::Supports(ok, rules) => {
                    if *ok {
                        self.add_rules(rules, sheet, origin, layer, depth);
                    }
                }
                CssRule::Scope(scope, rules) => {
                    self.scopes.push(scope.clone());
                    self.add_rules(rules, sheet, origin, layer, depth);
                    self.scopes.pop();
                }
                CssRule::LayerBlock(name, rules) => {
                    let l = self.out.layers.resolve(layer, name);
                    self.add_rules(rules, sheet, origin, l, depth);
                }
                CssRule::LayerStatement(names) => {
                    for n in names {
                        self.out.layers.resolve(layer, n);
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
                        self.out.font_faces.push(f.clone());
                    }
                }
                CssRule::Keyframes(k) => {
                    self.out.keyframes.push(k.clone());
                }
                CssRule::Property(p) => {
                    self.out.properties.push(p.clone());
                }
                CssRule::PositionTry(r) => {
                    self.out.position_try.push(r.clone());
                }
                // (Read by the printing code: `crate::page::page_rules`.)
                CssRule::Page(_) => {}
            }
        }
    }

    fn add_import(&mut self, import: &ImportRule, origin: Origin, layer: usize, depth: u32) {
        if depth > 16 || !import.supports || !import.media.evaluate(self.media) {
            return;
        }
        let layer = match &import.layer {
            Some(name) => self.out.layers.resolve(layer, name),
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
    /// The document's styles from the previous resolve: the before-change
    /// styles that start transitions on elements the timeline does not
    /// track yet (whose old style had no transition properties).
    pub previous: Option<&'a ComputedStyles>,
    /// No style sharing cache: every element is matched against the rules,
    /// and `style` attributes are parsed rather than taken from the CSSOM
    /// (see [`crate::inline_style`]): a reference resolve for checking that
    /// those shortcuts are exact.
    pub no_style_sharing: bool,
    /// A reference resolve, for checking every shortcut of the others
    /// (`RUSTOMIUM_VERIFY_STYLE`): what `no_style_sharing` gives, and no
    /// memo of any kind either: no values shared by key within the
    /// resolve or for pseudo-elements, no `CascadeMemo` (neither read
    /// nor filled), so that a wrong memo entry cannot hand the check the
    /// very allocation it checks. New shortcuts must be off here too.
    pub reference: bool,
    /// Also style the `display: none` subtrees (unrendered elements have
    /// no styles otherwise), for `getComputedStyle()` on elements inside
    /// them: all of them at once, so that a script reading every element
    /// of the document costs one such resolve, not one per element.
    pub style_hidden: bool,
}

impl Default for ResolveOptions<'_> {
    fn default() -> Self {
        ResolveOptions {
            state: &NoElementState,
            scripting: None,
            timeline: None,
            container_sizes: None,
            previous: None,
            no_style_sharing: false,
            reference: false,
            style_hidden: false,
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

/// The loaded `@import`s of a `<style>` element, by what the rules ask for.
pub type StyleImports = Vec<(ImportSource, Arc<Stylesheet>)>;

/// The sheet `of` with `imports` attached.
#[derive(Debug)]
struct ImportedSheet {
    of: Arc<Stylesheet>,
    imports: Vec<Option<Arc<Stylesheet>>>,
    sheet: Arc<Stylesheet>,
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
            cascade_memo: CascadeMemo::default(),
            var_memo: Default::default(),
            svg_hints: Default::default(),
            stale_memo: None,
            cascade_cache: None,
            shadow_cache: HashMap::new(),
            adopted_sheets: Default::default(),
            sheet_lists: HashMap::new(),
            merged: None,
            owner_changes: None,
            owner_removals: None,
            compiled: HashMap::new(),
            owner_sheets: HashMap::new(),
            style_imports: HashMap::new(),
            imported_sheets: Vec::new(),
            owner_sheets_floor: 0,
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
        self.sheet_lists.clear();
        let sheet = if sheet.has_implicit_scope() {
            Arc::new(sheet.with_scope_owner(owner))
        } else {
            sheet
        };
        match self.external.iter_mut().find(|e| e.owner == owner) {
            Some(e) => e.sheet = sheet,
            None => self.external.push(ExternalSheet { owner, sheet }),
        }
    }

    /// Removes the stylesheet of a `<link>` element.
    pub fn remove_external_stylesheet(&mut self, owner: NodeId) {
        self.sheet_lists.clear();
        self.external.retain(|e| e.owner != owner);
    }

    /// Keeps the stylesheets of the `<link>` elements for which `keep`
    /// returns true (e.g. those of a frame's current document).
    pub fn retain_external_stylesheets(&mut self, mut keep: impl FnMut(NodeId) -> bool) {
        let before = self.external.len();
        self.external.retain(|e| keep(e.owner));
        if self.external.len() != before {
            self.sheet_lists.clear();
        }
        self.style_imports.retain(|n, _| keep(*n));
    }

    /// Sets the loaded `@import`s of the `<style>` element `owner`, by
    /// what the rules ask for: they apply to the rules that ask for the
    /// same, also when the element's text changes later.
    pub fn set_style_imports(&mut self, owner: NodeId, imports: StyleImports) {
        self.sheet_lists.clear();
        self.owner_sheets.remove(&owner);
        if imports.is_empty() {
            self.style_imports.remove(&owner);
        } else {
            self.style_imports.insert(owner, imports);
        }
    }

    /// Takes over the loaded sheets (of `<link>` elements, and the imports
    /// of `<style>` ones) of `from` whose owners `wanted` returns true for.
    pub fn copy_loaded_sheets(&mut self, from: &Stylist, wanted: impl Fn(NodeId) -> bool) {
        for e in from.external.iter().filter(|e| wanted(e.owner)) {
            self.set_external_stylesheet_parsed(e.owner, e.sheet.clone());
        }
        let gone: Vec<NodeId> = self
            .style_imports
            .keys()
            .copied()
            .filter(|n| !from.style_imports.contains_key(n))
            .collect();
        for n in gone {
            self.set_style_imports(n, Vec::new());
        }
        for (&n, imports) in from.style_imports.iter().filter(|(n, _)| wanted(**n)) {
            let same = self.style_imports.get(&n).is_some_and(|have| {
                have.len() == imports.len()
                    && have
                        .iter()
                        .zip(imports)
                        .all(|(a, b)| a.0 == b.0 && Arc::ptr_eq(&a.1, &b.1))
            });
            if !same {
                self.set_style_imports(n, imports.clone());
            }
        }
    }

    /// What the sheet of the `<style>` element `n` imports, with the media
    /// queries of the rules; those whose
    /// `supports()` condition does not hold are left out. `None`: `n` has
    /// no CSS style sheet.
    pub fn style_import_sources(
        &mut self,
        dom: &Dom,
        n: NodeId,
    ) -> Option<Vec<(ImportSource, MediaQueryList)>> {
        let sheet = self.owner_sheet(dom, n)?.sheet;
        Some(
            sheet
                .imports
                .iter()
                .filter(|i| i.supports && !i.source.url.trim().is_empty())
                .map(|i| (i.source.clone(), i.media.clone()))
                .collect(),
        )
    }

    /// `sheet` with its imports among `imports` attached.
    fn attach_imports(
        &mut self,
        sheet: Arc<Stylesheet>,
        imports: &StyleImports,
    ) -> Arc<Stylesheet> {
        const MAX_KEPT: usize = 64;
        let found: Vec<Option<Arc<Stylesheet>>> = sheet
            .imports
            .iter()
            .map(|i| {
                let loaded = imports.iter().find(|(source, _)| *source == i.source)?;
                Some(loaded.1.clone())
            })
            .collect();
        if found.iter().all(Option::is_none) {
            return sheet;
        }
        let same = |a: &Option<Arc<Stylesheet>>, b: &Option<Arc<Stylesheet>>| match (a, b) {
            (Some(a), Some(b)) => Arc::ptr_eq(a, b),
            (None, None) => true,
            _ => false,
        };
        if let Some(s) = self.imported_sheets.iter().find(|s| {
            Arc::ptr_eq(&s.of, &sheet)
                && s.imports.len() == found.len()
                && s.imports.iter().zip(&found).all(|(a, b)| same(a, b))
        }) {
            return s.sheet.clone();
        }
        let mut whole = Stylesheet::clone(&sheet);
        for (i, import) in found.iter().enumerate() {
            if let Some(import) = import {
                whole.set_import(i, import.clone());
            }
        }
        let whole = Arc::new(whole);
        if self.imported_sheets.len() >= MAX_KEPT {
            self.imported_sheets.remove(0);
        }
        self.imported_sheets.push(ImportedSheet {
            of: sheet,
            imports: found,
            sheet: whole.clone(),
        });
        whole
    }

    /// Replaces the parsed sheet of a `<style>` element (e.g. after its
    /// `@import`s were attached). Keyed by the element's text content.
    pub fn set_style_element_sheet(&mut self, text: &str, sheet: Arc<Stylesheet>) {
        self.sheet_lists.clear();
        self.owner_sheets.clear();
        self.owner_sheets_floor = 0;
        self.style_cache.insert(hash_str(text), sheet);
    }

    /// The parsed sheet of a `<style>` element with `text` (shared by
    /// every element with that text).
    #[cfg(test)]
    pub(crate) fn parse_author_sheet_for_test(&mut self, text: &str) -> Arc<Stylesheet> {
        self.style_sheet_for_text(text)
    }

    /// Appends the `adoptedStyleSheets` of `root` (found by their texts
    /// once, then kept while the list is the same).
    fn push_adopted_sheets(&mut self, dom: &Dom, root: NodeId, sheets: &mut Vec<Arc<Stylesheet>>) {
        let version = dom.adopted_sheets_version(root);
        if version == 0 {
            self.adopted_sheets.remove(&root);
            return;
        }
        if let Some((v, list)) = self.adopted_sheets.get(&root)
            && *v == version
        {
            sheets.extend(list.iter().cloned());
            return;
        }
        let list: Vec<Arc<Stylesheet>> = dom
            .adopted_style_sheets(root)
            .iter()
            .map(|text| self.style_sheet_for_text(text))
            .collect();
        sheets.extend(list.iter().cloned());
        self.adopted_sheets.insert(root, (version, list));
    }

    fn style_sheet_for_text(&mut self, text: &str) -> Arc<Stylesheet> {
        let h = hash_str(text);
        self.style_cache
            .entry(h)
            .or_insert_with(|| {
                let mut span = trace::span(Category::Style, "Parse stylesheet");
                span.arg("bytes", text.len());
                Arc::new(Stylesheet::parse(text, Origin::Author, None))
            })
            .clone()
    }

    /// The document's author stylesheets in order: `<style>` elements and
    /// `<link>` elements whose sheet was set. `<link rel=stylesheet>`
    /// elements without a sheet yet are skipped.
    pub fn document_stylesheets(&mut self, dom: &Dom, document: NodeId) -> Vec<DocumentStylesheet> {
        // Scripts that force a restyle after each DOM change would walk
        // the whole document (and hash every `<style>` text) each time:
        // reuse the list while no change since can affect it.
        // (Whether a sheet owner changed is the same question for every
        // shadow root listed at the same version: answered once.)
        rustomium_base::stats::count("sheets.lists");
        let owners_changed = match self.sheet_lists.get(&document) {
            Some((version, _)) => match self.owner_changes {
                Some((since, now, changed)) if since == *version && now == dom.version() => {
                    Some(changed)
                }
                _ => {
                    rustomium_base::stats::count("sheets.owner_scans");
                    let changed = sheet_owners_changed(dom, *version);
                    self.owner_changes = Some((*version, dom.version(), changed));
                    Some(changed)
                }
            },
            None => None,
        };
        if let Some((version, list)) = self.sheet_lists.get(&document)
            && owners_changed == Some(false)
            && list_still_current(dom, document, list, *version, &mut self.owner_removals)
        {
            let list = list.clone();
            self.sheet_lists
                .insert(document, (dom.version(), list.clone()));
            return list;
        }
        let span = trace::span(Category::Style, "Find stylesheets");
        let updated = match self.sheet_lists.get(&document) {
            Some((version, old)) if owners_changed.is_some() => {
                let (version, old) = (*version, old.clone());
                self.update_document_stylesheets(dom, document, &old, version)
            }
            _ => None,
        };
        let list = match updated {
            Some(list) => {
                rustomium_base::stats::count("sheets.updated");
                list
            }
            None => {
                rustomium_base::stats::count("sheets.collected");
                self.collect_document_stylesheets(dom, document)
            }
        };
        drop(span);
        // (Owners that went away, once their number doubled: the lists
        // of shadow roots and of frames' documents (collected by their
        // embedder's stylist too) are short, the owners of all of them
        // many, and the walk from each owner to its root is not short.)
        if self.owner_sheets.len() > 2 * self.owner_sheets_floor + 64 {
            rustomium_base::stats::count("sheets.owner_cleanups");
            self.owner_sheets
                .retain(|n, _| dom.contains(*n) && dom.is_connected(*n));
            self.owner_sheets_floor = self.owner_sheets.len();
        }
        if self.sheet_lists.len() > 64 {
            self.sheet_lists.retain(|r, _| dom.contains(*r));
        }
        self.sheet_lists
            .insert(document, (dom.version(), list.clone()));
        list
    }

    fn collect_document_stylesheets(
        &mut self,
        dom: &Dom,
        document: NodeId,
    ) -> Vec<DocumentStylesheet> {
        let mut out = Vec::new();
        for n in dom.descendants(document) {
            if let Some(s) = self.owner_sheet(dom, n) {
                out.push(s);
            }
        }
        out
    }

    /// [`Stylist::collect_document_stylesheets`] from the list `old` of
    /// DOM version `version`: its owners still in `document` and those
    /// inserted or changed since, in tree order, without walking the
    /// document. `None` when the changes are not known.
    fn update_document_stylesheets(
        &mut self,
        dom: &Dom,
        document: NodeId,
        old: &[DocumentStylesheet],
        version: u64,
    ) -> Option<Vec<DocumentStylesheet>> {
        const MAX_CHANGES: usize = 4096;
        let changes = dom.changes_since(version)?;
        if changes.len() > MAX_CHANGES {
            return None;
        }
        let inside = |n: NodeId| dom.contains(n) && dom.ancestors(n).any(|a| a == document);
        let mut owners: Vec<NodeId> = old.iter().map(|s| s.owner).filter(|&n| inside(n)).collect();
        for &(_, change) in changes {
            match change {
                DomChange::Inserted(n) if inside(n) => {
                    owners.extend(dom.descendants(n).filter(|&d| is_sheet_owner(dom, d)));
                }
                DomChange::Data(n) | DomChange::Children(n) if inside(n) => {
                    if is_sheet_owner(dom, n) {
                        owners.push(n);
                    } else if let Some(p) = dom.parent(n).filter(|&p| is_sheet_owner(dom, p)) {
                        owners.push(p);
                    }
                }
                _ => {}
            }
        }
        owners.sort_by(|&a, &b| dom.tree_order(a, b));
        owners.dedup();
        Some(
            owners
                .into_iter()
                .filter_map(|n| self.owner_sheet(dom, n))
                .collect(),
        )
    }

    /// The sheet of `n` if it is a `<style>` element or a `<link>` whose
    /// sheet was set.
    fn owner_sheet(&mut self, dom: &Dom, n: NodeId) -> Option<DocumentStylesheet> {
        if !is_sheet_owner(dom, n) {
            return None;
        }
        let e = dom.element(n)?;
        if &*e.local_name == "link" {
            return self
                .external
                .iter()
                .find(|x| x.owner == n)
                .map(|ext| DocumentStylesheet {
                    owner: n,
                    sheet: ext.sheet.clone(),
                });
        }
        if let Some(t) = e.attribute_ns(None, "type")
            && !t.is_empty()
            && !t.eq_ignore_ascii_case("text/css")
        {
            return None;
        }
        // (One text child: no copy.)
        let mut texts = dom.children(n).filter_map(|c| {
            dom.character_data(c)
                .filter(|_| matches!(dom.data(c), NodeData::Text(_)))
        });
        let first = texts.next().unwrap_or("");
        let joined: Option<String> = texts.next().map(|second| {
            let mut t = String::from(first);
            t.push_str(second);
            t.extend(texts);
            t
        });
        let text = joined.as_deref().unwrap_or(first);
        if dom.style_element_refused(n) {
            return None;
        }
        // A sheet modified through the CSSOM (`insertRule`).
        let text = dom.style_cssom_text(n, text).unwrap_or(text);
        // The element's sheet as last seen, while its text is the same
        // (comparing is cheaper than hashing).
        let sheet = match self.owner_sheets.get(&n) {
            Some((t, sheet)) if t.as_str() == text => sheet.clone(),
            _ => {
                let mut sheet = self.style_sheet_for_text(text);
                if !sheet.imports.is_empty()
                    && let Some(imports) = self.style_imports.get(&n).cloned()
                {
                    sheet = self.attach_imports(sheet, &imports);
                }
                // (A sheet with implicit scopes is the owner's own.)
                let sheet = if sheet.has_implicit_scope() {
                    Arc::new(sheet.with_scope_owner(n))
                } else {
                    sheet
                };
                self.owner_sheets
                    .insert(n, (text.to_owned(), sheet.clone()));
                sheet
            }
        };
        Some(DocumentStylesheet { owner: n, sheet })
    }

    /// `@font-face` rules that apply to the document for `device`.
    pub fn font_faces(
        &mut self,
        dom: &Dom,
        document: NodeId,
        device: &Device,
    ) -> Vec<FontFaceRule> {
        let media = MediaContext::new(*device, dom.scripting_enabled(document));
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
        self.push_adopted_sheets(dom, document, &mut sheets);
        drop_repeated_sheets(&mut sheets);
        let script_registrations = if matches!(dom.data(document), NodeData::Document(_)) {
            dom.registered_properties(document)
        } else {
            &[]
        };
        if let Some(c) = &self.cascade_cache
            && c.script_registrations == script_registrations.len()
            && c.media == *media
            && c.quirks == quirks
            && c.sheets.len() == sheets.len()
            && c.sheets.iter().zip(&sheets).all(|(a, b)| Arc::ptr_eq(a, b))
        {
            return c.data.clone();
        }
        if trace::enabled()
            && let Some(c) = &self.cascade_cache
        {
            let prefix = c
                .sheets
                .iter()
                .zip(&sheets)
                .take_while(|(a, b)| Arc::ptr_eq(a, b))
                .count();
            let suffix = c.sheets[prefix..]
                .iter()
                .rev()
                .zip(sheets[prefix..].iter().rev())
                .take_while(|(a, b)| Arc::ptr_eq(a, b))
                .count();
            trace::instant(
                Category::Style,
                "Rule maps rebuilt",
                rustomium_base::trace_args![
                    ("old", c.sheets.len()),
                    ("new", sheets.len()),
                    ("prefix", prefix),
                    ("suffix", suffix),
                    ("media", c.media != *media)
                ],
            );
        }
        rustomium_base::stats::count("sheets.rule_maps_built");
        let mut data = self.build_cascade(&sheets, media, quirks);
        let script: Vec<Arc<crate::registry::PropertyRegistration>> = script_registrations
            .iter()
            .filter_map(|r| {
                crate::registry::PropertyRegistration::new(
                    &r.name,
                    &r.syntax,
                    r.inherits,
                    r.initial_value.as_deref(),
                )
                .ok()
                .map(Arc::new)
            })
            .collect();
        if !script.is_empty() || !data.property_rules.is_empty() {
            data.registry = Arc::new(crate::registry::Registry::new(script, &data.property_rules));
        }
        let script_registrations = script_registrations.len();
        let data = Arc::new(data);
        // (Values of the old rules' blocks would only be kept alive.)
        if rustomium_base::stats::enabled() {
            self.stale_memo = Some(std::mem::take(&mut self.cascade_memo));
        }
        self.cascade_memo.clear();
        self.var_memo.clear();
        self.cascade_cache = Some(CachedCascade {
            sheets,
            script_registrations,
            media: *media,
            quirks,
            data: data.clone(),
        });
        data
    }

    /// Builds the rule maps of the UA, user and `author` sheets.
    fn build_cascade(
        &mut self,
        author: &[Arc<Stylesheet>],
        media: &MediaContext,
        quirks: bool,
    ) -> CascadeData {
        let mut all: Vec<(Arc<Stylesheet>, Origin)> = vec![(self.ua.clone(), Origin::UserAgent)];
        if quirks {
            all.push((self.quirks.clone(), Origin::UserAgent));
        }
        all.extend(self.user.iter().map(|u| (u.clone(), Origin::User)));
        all.extend(author.iter().map(|a| (a.clone(), Origin::Author)));
        let mut data = self.merge_sheets(&all, media, quirks);
        let mut others = vec![self.ua.clone()];
        if quirks {
            others.push(self.quirks.clone());
        }
        others.extend(self.user.iter().cloned());
        data.sheets = (others, author.to_vec());
        data.built_for = Some((*media, quirks));
        data
    }

    /// The rule maps of `sheets` in order: each sheet's compiled maps
    /// (cached), merged.
    fn merge_sheets(
        &mut self,
        sheets: &[(Arc<Stylesheet>, Origin)],
        media: &MediaContext,
        quirks: bool,
    ) -> CascadeData {
        let compiled: Vec<Arc<CompiledSheet>> = sheets
            .iter()
            .map(|(sheet, origin)| self.compiled_sheet(sheet, *origin, media, quirks))
            .collect();
        let _span = trace::span(Category::Style, "Merge rule maps");
        let mut data = CascadeData::empty();
        for (dst, i) in data.maps_mut().into_iter().zip(0..) {
            dst.entries
                .reserve(compiled.iter().map(|c| c.maps[i].entries.len()).sum());
        }
        let mut features = SelectorFeatures::default();
        let mut order = 0u32;
        for (c, (_, origin)) in compiled.iter().zip(sheets) {
            data.append(c, *origin, &mut order);
        }
        let span = trace::span(Category::Style, "Union selector features");
        for c in &compiled {
            features.union(&c.features);
        }
        drop(span);
        for l in &mut data.layers {
            l.compute_ranks();
        }
        if trace::enabled() {
            let mut args: trace::Args = rustomium_base::trace_args![
                ("rules", data.primary.entries.len()),
                (
                    "revalidation_rules",
                    data.primary.entries.iter().filter(|e| e.revalidate).count()
                ),
                ("sheets", sheets.len())
            ];
            for (i, b) in data.primary.largest_buckets(8).into_iter().enumerate() {
                args.push((std::borrow::Cow::Owned(format!("bucket{i}")), b.into()));
            }
            trace::instant(Category::Style, "Rule map buckets", args);
        }
        let _features = trace::span(Category::Style, "Finish selector features");
        features.finish();
        data.features = features;
        data
    }

    /// The rules of `sheet` of `origin` for `media` and `quirks`, indexed
    /// (see [`CompiledSheet`]), cached by sheet: a stylesheet inserted,
    /// removed or changed indexes only that sheet's rules.
    fn compiled_sheet(
        &mut self,
        sheet: &Arc<Stylesheet>,
        origin: Origin,
        media: &MediaContext,
        quirks: bool,
    ) -> Arc<CompiledSheet> {
        let key = Arc::as_ptr(sheet) as usize;
        if let Some(c) = self.compiled.get(&key)
            && Arc::ptr_eq(&c.sheet, sheet)
            && c.media == *media
            && c.quirks == quirks
            && c.origin == origin
        {
            return c.rules.clone();
        }
        let _span = trace::span(Category::Style, "Index stylesheet rules");
        let rules = Arc::new(CompiledSheet::compile(sheet, origin, media, quirks));
        if self.compiled.len() > 512 {
            // (Sheets no list holds any more.)
            self.compiled.retain(|_, c| Arc::strong_count(&c.sheet) > 1);
        }
        self.compiled.insert(
            key,
            CachedSheet {
                sheet: sheet.clone(),
                media: *media,
                quirks,
                origin,
                rules: rules.clone(),
            },
        );
        rules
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
        self.push_adopted_sheets(dom, root, &mut sheets);
        if let Some(c) = self.shadow_cache.get(&root)
            && c.media == *media
            && c.quirks == quirks
            && c.sheets.len() == sheets.len()
            && c.sheets.iter().zip(&sheets).all(|(a, b)| Arc::ptr_eq(a, b))
        {
            return c.data.clone();
        }
        // Shadow trees of the same component usually have the same sheets:
        // one set of rule maps for all of them.
        let same = |c: &CachedCascade| {
            c.media == *media
                && c.quirks == quirks
                && c.sheets.len() == sheets.len()
                && c.sheets.iter().zip(&sheets).all(|(a, b)| Arc::ptr_eq(a, b))
        };
        if let Some(data) = self
            .shadow_cache
            .values()
            .find(|c| same(c))
            .map(|c| c.data.clone())
        {
            self.shadow_cache.insert(
                root,
                CachedCascade {
                    sheets,
                    script_registrations: 0,
                    media: *media,
                    quirks,
                    data: data.clone(),
                },
            );
            return data;
        }
        let all: Vec<(Arc<Stylesheet>, Origin)> =
            sheets.iter().map(|s| (s.clone(), Origin::Author)).collect();
        let data = Arc::new(self.merge_sheets(&all, media, quirks));
        self.shadow_cache.insert(
            root,
            CachedCascade {
                sheets,
                script_registrations: 0,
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
            // (The arena's shadow roots, not a walk of the document.)
            let connected = ConnectedNodes::new(dom);
            let roots: Vec<NodeId> = dom
                .shadow_roots()
                .filter(|&r| {
                    dom.contains(r) && dom.node_document(r) == document && connected.is_connected(r)
                })
                .collect();
            for n in roots {
                let d = self.collect_shadow(dom, n, media, quirks);
                shadow.insert(n, d);
            }
        }
        if self.shadow_cache.len() > shadow.len() {
            // Shadow trees of other documents may share the stylist (frames
            // do not), so only drop roots that no longer exist.
            self.shadow_cache
                .retain(|r, _| dom.contains(*r) && dom.is_shadow_root(*r));
            self.adopted_sheets.retain(|r, _| dom.contains(*r));
        }
        Arc::new(shadow)
    }

    /// The invalidation features of `data` and the shadow trees' rule maps
    /// together (`None` without shadow trees: `data`'s own).
    fn merged_features(
        &mut self,
        data: &Arc<CascadeData>,
        shadow: &ShadowCascades,
    ) -> Option<Arc<MergedFeatures>> {
        if shadow.is_empty() {
            return None;
        }
        let mut maps: Vec<&Arc<CascadeData>> = shadow.values().collect();
        maps.sort_unstable_by_key(|d| Arc::as_ptr(d) as usize);
        maps.dedup_by_key(|d| Arc::as_ptr(d) as usize);
        let key: Vec<usize> = std::iter::once(data)
            .chain(maps.iter().copied())
            .map(|d| Arc::as_ptr(d) as usize)
            .collect();
        if let Some((k, m)) = &self.merged
            && *k == key
        {
            return Some(m.clone());
        }
        let _span = trace::span(Category::Style, "Merged invalidation features");
        let mut m = MergedFeatures::default();
        for d in std::iter::once(data).chain(maps.iter().copied()) {
            m.inv.union(&d.features.inv);
            m.deps.union(&d.features.deps);
        }
        m.inv.finish();
        m.deps.finish();
        let m = Arc::new(m);
        self.merged = Some((key, m.clone()));
        Some(m)
    }

    /// Resolves styles for the whole document with no dynamic state.
    pub fn resolve(&mut self, dom: &Dom, document: NodeId, device: &Device) -> ComputedStyles {
        self.resolve_with(dom, document, device, ResolveOptions::default())
    }

    /// [`Stylist::resolve`] without the style sharing cache (a reference
    /// for tests).
    #[cfg(test)]
    pub(crate) fn resolve_unshared(
        &mut self,
        dom: &Dom,
        document: NodeId,
        device: &Device,
    ) -> ComputedStyles {
        let options = ResolveOptions {
            no_style_sharing: true,
            ..ResolveOptions::default()
        };
        self.resolve_with(dom, document, device, options)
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

    /// Bounds the caches of parsed `style` attributes and presentational
    /// hints (scripts that animate through `style` make a new text every
    /// frame). Between resolves only: blocks are compared by address
    /// while styles are resolved.
    fn trim_caches(&mut self) {
        const MAX: usize = 8192;
        if self.attr_cache.len() > MAX {
            self.attr_cache.clear();
        }
        if self.hint_cache.len() > MAX {
            self.hint_cache.clear();
        }
        if self.svg_hints.len() > MAX {
            self.svg_hints.clear();
        }
        if self.cascade_memo.entries > CascadeMemo::MAX_ENTRIES {
            self.cascade_memo.clear();
        }
        if self.var_memo.len() > crate::cascade::VarMemo::MAX_ENTRIES {
            self.var_memo.clear();
        }
    }

    /// The parsed block of the presentational hints `css` (kept by their
    /// text; a hit neither copies the text nor parses it).
    fn hint_block(&mut self, css: String) -> Arc<DeclarationBlock> {
        if let Some(b) = self.hint_cache.get(css.as_str()) {
            return b.clone();
        }
        let b = Arc::new(DeclarationBlock::parse_style_attribute(&css));
        self.hint_cache.insert(css, b.clone());
        b
    }

    /// Resolves styles for the whole document.
    pub fn resolve_with(
        &mut self,
        dom: &Dom,
        document: NodeId,
        device: &Device,
        options: ResolveOptions<'_>,
    ) -> ComputedStyles {
        self.trim_caches();
        let quirks = dom.contains(document)
            && matches!(dom.data(document), NodeData::Document(_))
            && dom.document_mode(document) == DocumentMode::Quirks;
        let scripting = options.scripting.unwrap_or_else(|| {
            dom.contains(document)
                && matches!(dom.data(document), NodeData::Document(_))
                && dom.scripting_enabled(document)
        });
        let media = MediaContext::new(*device, scripting);
        let collect_span = trace::span(Category::Style, "Collect rules");
        let data = self.collect(dom, document, &media, quirks);
        drop(collect_span);
        let mut out = ComputedStyles {
            cascade: Some(data.clone()),
            // (Every element: a new identity unrelated to earlier ones.)
            touched_overflow: true,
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
        let merged = self.merged_features(&data, &shadow);
        let inv = merged.as_ref().map_or(&data.features.inv, |m| &m.inv);
        let mctx = MatchingContext::new(dom, quirks, options.state);
        let mut resolver = Resolver {
            highlight_kind: None,
            stylist: self,
            shadow: &shadow,
            data: &data,
            inv,
            mctx: &mctx,
            device,
            filter: AncestorFilter::new(),
            share: Default::default(),
            geometry_patched: Default::default(),
            candidates: Vec::new(),
            keys: (None, ElementKeys::default()),
            timeline: options.timeline,
            container_sizes: options.container_sizes,
            previous: options.previous,
            containers: Vec::new(),
            matched_primary: Default::default(),
            block_keys: Vec::new(),
            pseudo_share: Default::default(),
            no_blocks: Arc::from([]),
            last_matched: None,
            reuse_matched: false,
            custom_readers: Default::default(),
            content_givers: Default::default(),
            sharing: (!options.no_style_sharing && !options.reference).then(StyleSharing::default),
            inline_blocks: !options.no_style_sharing && !options.reference,
            reference: options.reference,
            small_pass: false,
            inline_patch: inline_patch_enabled(),
            share_parent: None,
            known_revalidation: None,
            cascade_scratch: Default::default(),
            blocks_buf: Vec::new(),
            style_hidden: options.style_hidden,
        };
        if let Some(t) = options.timeline {
            t.borrow_mut().begin_resolve();
        }
        let span = MatchSpan::start("Match and cascade (all elements)");
        resolver.run(root, &mut out);
        span.end(resolver.share.len());
        trace_has_work(&mctx, "full restyle");
        out.distinct_styles = resolver.share.len();
        out.sig_stamp = inv.stamp;
        let deps = merged.as_ref().map_or(&data.features.deps, |m| &m.deps);
        if deps.ancestor.positions() || deps.sibling.positions() {
            for n in dom.descendants(root) {
                if dom.element(n).is_some() {
                    out.record_positions(dom, n);
                }
            }
            out.positions_recorded = true;
        }
        if matches!(dom.data(document), NodeData::Document(_)) {
            let _span = trace::span(Category::Style, ":has() matches (all elements)");
            out.has_matches = Arc::new(data.features.has.all_matches(&mctx, document));
        }
        if let Some(t) = options.timeline {
            let mut t = t.borrow_mut();
            t.end_resolve();
            // (It keeps only the elements styled: connected.)
            t.set_connected_at(Some(dom.version()));
        }
        out
    }
}

/// Leaves out the earlier places of a sheet listed again later (the same
/// parsed sheet: `<style>` elements with the same text share one, such as
/// an inline SVG icon's `<style>` repeated with each copy of the icon).
/// Its rules at the later place match the same elements with the same
/// specificity and a later order, so at an earlier place none of its
/// declarations can win; indexed there, every element its selectors match
/// matched each copy (and cascaded them all). Not for sheets that declare
/// cascade layers (their order is that of the first declaration) or
/// import others.
pub(crate) fn drop_repeated_sheets(sheets: &mut Vec<Arc<Stylesheet>>) {
    if sheets.len() < 2 {
        return;
    }
    let mut last: crate::fxhash::FxHashMap<usize, usize> = Default::default();
    for (i, s) in sheets.iter().enumerate() {
        last.insert(Arc::as_ptr(s) as usize, i);
    }
    if last.len() == sheets.len() {
        return;
    }
    let mut i = 0;
    sheets.retain(|s| {
        let keep = last[&(Arc::as_ptr(s) as usize)] == i
            || !s.imports.is_empty()
            || declares_layers(&s.rules);
        i += 1;
        keep
    });
}

/// Whether `rules` declare a cascade layer or import a sheet (at any
/// depth).
fn declares_layers(rules: &[CssRule]) -> bool {
    rules.iter().any(|r| match r {
        CssRule::LayerBlock(..) | CssRule::LayerStatement(_) | CssRule::Import(_) => true,
        CssRule::Media(_, inner)
        | CssRule::Container(_, inner)
        | CssRule::Supports(_, inner)
        | CssRule::Scope(_, inner) => declares_layers(inner),
        CssRule::Style(r) => declares_layers(&r.children),
        CssRule::FontFace(_)
        | CssRule::Keyframes(_)
        | CssRule::Property(_)
        | CssRule::PositionTry(_)
        | CssRule::Page(_) => false,
    })
}

/// Whether the stylesheet list `list` of `root` (a document or shadow root)
/// is still its list, given that no sheet owner changed since it was made
/// ([`sheet_owners_changed`]): no owner went away.
fn sheet_list_current(dom: &Dom, root: NodeId, list: &[DocumentStylesheet]) -> bool {
    // Removed owners (an insertion elsewhere could not have moved one
    // without logging it as inserted).
    list.iter()
        .all(|s| dom.contains(s.owner) && dom.ancestors(s.owner).any(|a| a == root))
}

/// [`sheet_list_current`] for the list of `root` made at DOM version
/// `version`. A long list (whose check walks up from each owner) is first
/// answered by what the nodes removed since hold, within a budget like the
/// list's own check (the answer kept in `cache` for the lists of other
/// roots made at the same version).
fn list_still_current(
    dom: &Dom,
    root: NodeId,
    list: &[DocumentStylesheet],
    version: u64,
    cache: &mut Option<(u64, u64, bool)>,
) -> bool {
    /// Lists this long or shorter are checked directly.
    const SHORT: usize = 16;
    if list.len() > SHORT {
        let removed = match *cache {
            Some((v, now, removed)) if v == version && now == dom.version() => Some(removed),
            _ => owners_removed(dom, version, list.len() * 8).inspect(|&removed| {
                *cache = Some((version, dom.version(), removed));
            }),
        };
        if removed == Some(false) {
            return true;
        }
    }
    sheet_list_current(dom, root, list)
}

/// Whether a node removed since DOM version `version` was or holds a sheet
/// owner (what each holds now: an owner that left one since was removed
/// from it in turn), looking at up to `budget` nodes (`None` beyond).
fn owners_removed(dom: &Dom, version: u64, budget: usize) -> Option<bool> {
    let changes = dom.changes_since(version)?;
    let mut left = budget;
    for &(_, change) in changes {
        let DomChange::Removed { node, .. } = change else {
            continue;
        };
        if !dom.contains(node) {
            return Some(true);
        }
        for d in dom.descendants(node) {
            if left == 0 {
                return None;
            }
            left -= 1;
            if is_sheet_owner(dom, d) {
                return Some(true);
            }
        }
    }
    Some(false)
}

/// The `style` attribute of element `n`, unless a Content Security Policy
/// refused it.
fn style_attribute<'a>(dom: &Dom, n: NodeId, e: &'a ElementData) -> Option<&'a str> {
    e.attribute_ns(None, "style")
        .filter(|text| !dom.style_attribute_refused(n, text))
}

/// Whether `n` is an HTML or SVG `<style>` or `<link>` element.
fn is_sheet_owner(dom: &Dom, n: NodeId) -> bool {
    dom.element(n).is_some_and(|e| {
        (e.namespace == Some(Namespace::Html) || e.namespace == Some(Namespace::Svg))
            && matches!(&*e.local_name, "style" | "link")
    })
}

/// Whether a `<style>` or `<link>` element (or a `<style>`'s text) may have
/// changed or been inserted since DOM version `version` (removed ones are
/// checked by [`sheet_list_current`]).
fn sheet_owners_changed(dom: &Dom, version: u64) -> bool {
    /// Beyond this many changes, collecting again is as cheap.
    const MAX_CHANGES: usize = 4096;
    let Some(changes) = dom.changes_since(version) else {
        return true;
    };
    if changes.len() > MAX_CHANGES {
        return true;
    }
    let sheet_owner = |n: NodeId| {
        dom.element(n).is_some_and(|e| {
            (e.namespace == Some(Namespace::Html) || e.namespace == Some(Namespace::Svg))
                && matches!(&*e.local_name, "style" | "link")
        })
    };
    for &(_, change) in changes {
        match change {
            DomChange::Data(n) | DomChange::Children(n) => {
                if !dom.contains(n) {
                    continue;
                }
                // The element itself (attributes, CSSOM text, children)
                // or the text inside a `<style>`.
                if sheet_owner(n) || dom.parent(n).is_some_and(sheet_owner) {
                    return true;
                }
            }
            DomChange::Inserted(n) => {
                if dom.contains(n) && dom.descendants(n).any(sheet_owner) {
                    return true;
                }
            }
            // Removed owners: see `sheet_list_current`.
            DomChange::Removed { .. } => {}
        }
    }
    false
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

#[cfg(test)]
thread_local! {
    /// Elements styled on this thread (tests check what a restyle visits).
    static STYLED: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
    /// Of those, styled from the blocks they matched before.
    static REUSED: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
    /// Of those, styled from the blocks a similar element matched.
    static SHARED: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
    /// Of those, styled by patching their values after a change of their
    /// `style` attribute.
    static PATCHED: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

/// Elements styled by patching their values after a change of their
/// `style` attribute alone, on this thread.
#[cfg(test)]
pub(crate) fn patched_styles() -> u64 {
    PATCHED.get()
}

/// Elements styled from the style sharing cache on this thread.
#[cfg(test)]
pub(crate) fn shared_styles() -> u64 {
    SHARED.get()
}

/// Elements styled from the blocks they matched before on this thread.
#[cfg(test)]
pub(crate) fn reused_matches() -> u64 {
    REUSED.get()
}

/// Elements styled (matched and cascaded) on this thread.
#[cfg(test)]
pub(crate) fn styled_elements() -> u64 {
    STYLED.get()
}

/// Time spent matching selectors and computing values in one style pass,
/// for traces (counted only while tracing).
#[derive(Debug, Default, Clone, Copy)]
struct MatchCounters {
    elements: u64,
    shared: u64,
    match_ns: u64,
    cascade_ns: u64,
    /// Candidate rules looked at, rejected by the ancestor filter, and
    /// matched.
    candidates: u64,
    filtered: u64,
    matched: u64,
    /// Elements restyled alone: kept their descendants' styles, and why
    /// the others did not (values changed: primary, pseudo-elements, custom
    /// properties; no previous styles).
    alone_kept: u64,
    alone_primary: u64,
    alone_pseudo: u64,
    alone_custom: u64,
    alone_new: u64,
    /// Elements styled from the blocks they matched before.
    reused: u64,
    /// Elements styled from the blocks a similar element matched (the
    /// style sharing cache).
    style_shared: u64,
    /// Time spent looking for them (hits and misses).
    share_ns: u64,
    /// Elements kept as they were with their parent's new custom
    /// properties (nothing they matched reads them).
    kept_custom: u64,
    /// `::before` / `::after` styles not computed (no `content`).
    pseudo_skipped: u64,
    /// Elements whose values came from an earlier resolve ([`CascadeMemo`]).
    memo_hits: u64,
    /// Elements restyled alone as roots (not below one whose values
    /// changed).
    alone_roots: u64,
    /// Time in `Resolver::style_element` (all of it).
    style_ns: u64,
}

thread_local! {
    static COUNTERS: std::cell::Cell<MatchCounters> = const {
        std::cell::Cell::new(MatchCounters {
            elements: 0,
            shared: 0,
            match_ns: 0,
            cascade_ns: 0,
            candidates: 0,
            filtered: 0,
            matched: 0,
            alone_kept: 0,
            alone_primary: 0,
            alone_pseudo: 0,
            alone_custom: 0,
            alone_new: 0,
            reused: 0,
            style_shared: 0,
            share_ns: 0,
            kept_custom: 0,
            pseudo_skipped: 0,
            memo_hits: 0,
            alone_roots: 0,
            style_ns: 0,
        })
    };
}

/// Whether the pass counters are kept: while tracing, or with
/// `RUSTOMIUM_STYLE_STATS` (see [`rustomium_base::stats`]).
fn counting() -> bool {
    trace::enabled() || rustomium_base::stats::enabled()
}

/// Adds the counters of one matching and cascade pass (`pass`: its span
/// name) to [`rustomium_base::stats`].
fn count_pass(c: &MatchCounters, pass: &str) {
    use rustomium_base::stats::{add, count};
    let full = pass.contains("all elements");
    count(if full {
        "style.pass.full"
    } else {
        "style.pass.incremental"
    });
    if !full {
        // (The size of incremental restyles: NewsSite's are mostly small.)
        count(match c.elements {
            0 => "style.pass.incremental.0",
            1..=16 => "style.pass.incremental.1-16",
            17..=256 => "style.pass.incremental.17-256",
            _ => "style.pass.incremental.257+",
        });
    }
    const NAMES: [[&str; 2]; 16] = [
        ["style.full.elements", "style.incr.elements"],
        ["style.full.candidates", "style.incr.candidates"],
        ["style.full.filtered", "style.incr.filtered"],
        ["style.full.matched", "style.incr.matched"],
        ["style.full.reused_matches", "style.incr.reused_matches"],
        ["style.full.style_shared", "style.incr.style_shared"],
        ["style.full.key_shared", "style.incr.key_shared"],
        ["style.full.memo_hits", "style.incr.memo_hits"],
        ["style.full.kept_custom", "style.incr.kept_custom"],
        ["style.full.pseudo_skipped", "style.incr.pseudo_skipped"],
        ["style.full.alone_kept", "style.incr.alone_kept"],
        [
            "style.full.alone_changed_values",
            "style.incr.alone_changed_values",
        ],
        [
            "style.full.alone_changed_pseudo",
            "style.incr.alone_changed_pseudo",
        ],
        [
            "style.full.alone_changed_custom",
            "style.incr.alone_changed_custom",
        ],
        ["style.full.alone_new", "style.incr.alone_new"],
        ["style.full.alone_roots", "style.incr.alone_roots"],
    ];
    let values = [
        c.elements,
        c.candidates,
        c.filtered,
        c.matched,
        c.reused,
        c.style_shared,
        c.shared,
        c.memo_hits,
        c.kept_custom,
        c.pseudo_skipped,
        c.alone_kept,
        c.alone_primary,
        c.alone_pseudo,
        c.alone_custom,
        c.alone_new,
        c.alone_roots,
    ];
    for (names, n) in NAMES.iter().zip(values) {
        if n > 0 {
            add(names[usize::from(!full)], n);
        }
    }
}

/// A traced matching and cascade pass: its span carries the counters.
struct MatchSpan(trace::Span, &'static str);

impl MatchSpan {
    fn start(name: &'static str) -> MatchSpan {
        let span = trace::span(Category::Style, name);
        if span.is_recording() || rustomium_base::stats::enabled() {
            COUNTERS.set(MatchCounters::default());
            CHUNK_COPIES.set((0, 0));
        }
        MatchSpan(span, name)
    }

    fn end(mut self, distinct: usize) {
        if rustomium_base::stats::enabled() {
            count_pass(&COUNTERS.get(), self.1);
        }
        if self.0.is_recording() {
            let c = COUNTERS.get();
            self.0
                .arg("elements", c.elements)
                .arg("shared", c.shared)
                .arg("distinct_styles", distinct)
                .arg("matching_ms", c.match_ns as f64 / 1e6)
                .arg("cascade_ms", c.cascade_ns as f64 / 1e6)
                .arg("candidates", c.candidates)
                .arg("filtered", c.filtered)
                .arg("matched", c.matched)
                .arg("reused_matches", c.reused)
                .arg("style_shared", c.style_shared)
                .arg("share_lookup_ms", c.share_ns as f64 / 1e6)
                .arg("kept_custom", c.kept_custom)
                .arg("pseudo_skipped", c.pseudo_skipped)
                .arg("memo_hits", c.memo_hits)
                .arg("style_element_ms", c.style_ns as f64 / 1e6);
            let (copies, ns) = CHUNK_COPIES.get();
            self.0
                .arg("chunk_copies", copies)
                .arg("chunk_copy_ms", ns as f64 / 1e6);
            if c.alone_kept + c.alone_primary + c.alone_pseudo + c.alone_custom + c.alone_new > 0 {
                self.0
                    .arg("alone_kept", c.alone_kept)
                    .arg("alone_changed_values", c.alone_primary)
                    .arg("alone_changed_pseudo", c.alone_pseudo)
                    .arg("alone_changed_custom", c.alone_custom)
                    .arg("alone_new", c.alone_new)
                    .arg("alone_roots", c.alone_roots);
            }
        }
    }
}

/// While tracing: records the `:has()` arguments `mctx` computed in a pass
/// (the most expensive ones, with counts and times).
fn trace_has_work(mctx: &MatchingContext<'_>, pass: &'static str) {
    let stats = mctx.has_stats();
    if stats.is_empty() {
        return;
    }
    let total: u64 = stats.iter().map(|s| s.2).sum();
    let computed: u64 = stats.iter().map(|s| s.1).sum();
    let mut args: trace::Args = rustomium_base::trace_args![
        ("pass", pass),
        ("computed", computed),
        ("ms", total as f64 / 1e6),
    ];
    for (text, n, ns) in stats.iter().take(8) {
        args.push((
            std::borrow::Cow::Owned(text.clone()),
            format!("{n} computed, {:.2} ms", *ns as f64 / 1e6).into(),
        ));
    }
    trace::instant(Category::Style, ":has() work", args);
}

/// Fewer roots than this make an incremental pass small (see
/// `Resolver::small_pass`).
const SMALL_PASS: usize = 16;

/// Most logged DOM changes an incremental restyle takes on, and per
/// element of the document: a change costs about 60 ns to look at (most
/// are of nodes removed since), restyling an element 2–3 µs, so a page
/// that rebuilt a list of a hundred items a hundred times
/// (Speedometer's ES6 TodoMVC: ~40 000 changes in a document of 7 000
/// elements) still restyles what changed.
const MAX_INCREMENTAL_CHANGES: usize = 20_000;
const MAX_INCREMENTAL_CHANGES_PER_ELEMENT: usize = 8;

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
        self.resolve_incremental_with(dom, document, device, options, previous, since, &[])
    }

    /// [`Stylist::resolve_incremental`] that also restyles the elements
    /// `extra` as if their attributes changed (state outside the DOM
    /// changed, such as which animations apply to them).
    #[allow(clippy::too_many_arguments)]
    pub fn resolve_incremental_with(
        &mut self,
        dom: &Dom,
        document: NodeId,
        device: &Device,
        options: ResolveOptions<'_>,
        previous: &ComputedStyles,
        since: u64,
        extra: &[NodeId],
    ) -> Option<ComputedStyles> {
        self.trim_caches();
        let mut invalidation = trace::span(Category::Style, "Invalidation");
        let Some(logged) = dom.changes_since(since) else {
            return fallback("the change log does not reach back");
        };
        // `extra` (elements whose animations started, stopped or animate
        // layout) are restyled alone below: what an element's animations
        // change are its own values (its descendants follow where those
        // change), not what selectors match.
        let changes = logged;
        if !extra.is_empty() {
            invalidation.arg("extra", extra.len());
        }
        invalidation.arg("dom_changes", changes.len());
        rustomium_base::stats::count("style.incremental.restyles");
        rustomium_base::stats::add("style.incremental.dom_changes", changes.len() as u64);
        rustomium_base::stats::add("style.incremental.extra", extra.len() as u64);
        if changes.len()
            > MAX_INCREMENTAL_CHANGES
                .max(previous.styled_elements * MAX_INCREMENTAL_CHANGES_PER_ELEMENT)
        {
            return fallback("too many changes or not a document");
        }
        let env = self.incremental_env(dom, document, device, &options, previous, true)?;
        let IncrementalEnv {
            root,
            data,
            shadow,
            features,
            has_hosts,
            ..
        } = &env;
        let connected = ConnectedNodes::new(dom);
        let in_document = |n: NodeId| {
            dom.contains(n) && dom.node_document(n) == document && connected.is_connected(n)
        };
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
        // Elements restyled alone: their subtrees only where their values
        // changed (see `crate::dependencies`), only with signatures of
        // these rule maps. With shadow trees, the features of every tree's
        // rule maps together.
        let merged = env.merged.clone();
        let deps = merged.as_ref().map_or(&data.features.deps, |m| &m.deps);
        let positions_of = |d: &Dependencies| {
            d.ancestor.positions() || d.sibling.positions() || d.subject.positions()
        };
        let deps_positions = positions_of(deps);
        let shortcuts = deps.stamp != 0;
        // Signatures are compared only with those of the same references
        // (with changed rules, the elements they match are restyled whole).
        let inv = merged.as_ref().map_or(&data.features.inv, |m| &m.inv);
        // With changed rule maps, a change is invalidated by the old ones too
        // (what the elements matched before), when their features are the
        // same (the tokens are comparable).
        let old_features = env.rule_changes.as_ref().map(|(old, _)| &old.features);
        // The old rule maps' invalidations (whatever their features).
        let old_any = old_features.map(|o| &o.inv);
        let old_deps = old_features.map(|o| &o.deps);
        let old_inv = old_any.filter(|o| o.stamp == inv.stamp);
        let same_signatures = shortcuts
            && (env.rule_changes.is_none() || old_inv.is_some())
            && previous.sig_stamp == inv.stamp
            && inv.stamp != 0;
        // Other attribute features: the tokens were computed with the old
        // ones (see `InvalidationMap::changed_across`).
        let across = old_any.filter(|o| {
            shortcuts && o.stamp != inv.stamp && o.stamp != 0 && previous.sig_stamp == o.stamp
        });
        let attrs_across = across.and_then(|o| inv.attrs_across(o));
        let mut soft: Vec<NodeId> = Vec::new();
        // What an element inserted or removed restyles through the gap it
        // opens or closes (`a + b`; see `InvalidationMap::adjacency`), of
        // every rule map (shadow trees' too).
        let maps: Vec<&InvalidationMap> = std::iter::once(inv)
            .chain(old_any)
            .chain(shadow.values().map(|d| &d.features.inv))
            .collect();
        let mut gap = Invalidation::default();
        for m in &maps {
            gap.union(&m.adjacency);
        }
        let gap_nth = maps.iter().any(|m| m.adjacency_nth);
        // (Without the shortcuts: how many siblings after it, whole.)
        let gap_reach = (if gap.siblings.is_empty() {
            0
        } else {
            gap.sibling_reach
        })
        .max(if gap.sibling_descendants.is_empty() {
            0
        } else {
            gap.sibling_descendants_reach
        });
        // Applies `gap` after an element came or went before `first`, among
        // the children of `parent`.
        let apply_gap = |parent: NodeId,
                         first: Option<NodeId>,
                         roots: &mut Vec<NodeId>,
                         soft: &mut Vec<NodeId>| {
            if gap_nth {
                roots.extend(dom.children(parent).filter(|&c| dom.element(c).is_some()));
            } else {
                invalidate_siblings(dom, previous, first, &gap, roots, soft);
            }
        };
        // What a change of state restyles through references, of these
        // and the old rule maps (see `InvalidationMap::state_changed`).
        let no_invalidation = Invalidation::default();
        let state_inv: Option<Invalidation> = {
            let mut i = inv.state_changed().cloned();
            if let Some(x) = old_any.and_then(|o| o.state_changed()) {
                i.get_or_insert_with(Invalidation::default).union(x);
            }
            i
        };
        // A change of element `n` itself: `None` when its subtree and later
        // siblings must be restyled whole; else what its changed features
        // restyle besides itself (see `crate::invalidation`), and whether
        // its subtree is restyled whole (a change of state: the state of
        // descendants may follow, as `:disabled` in a `<fieldset>`).
        let own_change = |n: NodeId| -> Option<(Option<Invalidation>, bool)> {
            if !same_signatures && across.is_none() {
                return None;
            }
            let (Some(e), Some(old)) = (dom.element(n), previous.tokens_of(n)) else {
                return None;
            };
            if deps.hints_reach_descendants(e, old)
                || old_deps.is_some_and(|d| d.hints_reach_descendants(e, old))
            {
                return None;
            }
            // Its state may have changed (no tokens tell): what references
            // to state reach (`:checked ~ label span`), with the rest.
            let state = (deps.state_may_change(e)
                || old_deps.is_some_and(|d| d.state_may_change(e)))
            .then(|| state_inv.as_ref().unwrap_or(&no_invalidation));
            let with_state = |i: Option<Invalidation>| match (i, state) {
                (i, None) => i,
                (None, Some(s)) => Some(s.clone()),
                (Some(mut i), Some(s)) => {
                    i.union(s);
                    Some(i)
                }
            };
            if let Some(o) = across {
                return Some((
                    with_state(inv.changed_across(o, old, e, attrs_across.as_ref())),
                    state.is_some(),
                ));
            }
            let now = inv.tokens(e);
            if trace::enabled() {
                let what = inv.describe_change(old, &now);
                if !what.is_empty() {
                    trace::instant(
                        Category::Style,
                        "Invalidation set",
                        rustomium_base::trace_args![
                            ("element", crate::verify::element_label(dom, n)),
                            ("features", what)
                        ],
                    );
                }
            }
            let mut i = inv.changed(old, &now);
            if let Some(x) = old_inv.and_then(|o| o.changed(old, &now)) {
                i.get_or_insert_with(Invalidation::default).union(&x);
            }
            Some((with_state(i), state.is_some()))
        };
        // (Counts for traces.)
        let mut invalidated = 0usize;
        // `:empty` only changes what the element itself matches (an empty
        // element has no descendants), and its siblings through `+` / `~`.
        let empty_alone = shortcuts;
        // Parents whose children changed only by insertions (each logged as
        // `Children(parent)` then `Inserted(child)`): the positions that
        // changed are known from the inserted children.
        let mut only_insertions: crate::fxhash::FxHashMap<NodeId, i64> = Default::default();
        if shortcuts && (deps_positions || old_deps.is_some_and(positions_of)) {
            for &(_, change) in changes {
                match change {
                    DomChange::Children(p) => *only_insertions.entry(p).or_default() += 1,
                    DomChange::Inserted(n) => {
                        // (The node may be gone since.)
                        if dom.contains(n)
                            && let Some(p) = dom.parent(n)
                        {
                            *only_insertions.entry(p).or_default() -= 1;
                        }
                    }
                    DomChange::Data(_) | DomChange::Removed { .. } => {}
                }
            }
        }
        let add_children = |p: NodeId, roots: &mut Vec<NodeId>| {
            roots.extend(dom.children(p).filter(|&c| dom.element(c).is_some()));
        };
        let element_sibling = |n: NodeId, forward: bool| {
            let mut at = if forward {
                dom.next_sibling(n)
            } else {
                dom.previous_sibling(n)
            };
            while let Some(s) = at {
                if dom.element(s).is_some() {
                    return Some(s);
                }
                at = if forward {
                    dom.next_sibling(s)
                } else {
                    dom.previous_sibling(s)
                };
            }
            None
        };
        // The children of `p` whose positions changed in a way `refs` read
        // (`inserted`: the children inserted, for `Inserted` changes; `None`
        // for a `Children` change, whose position is unknown).
        let moved =
            |p: NodeId, inserted: Option<&[NodeId]>, refs: &crate::dependencies::RefTokens| {
                let mut out = Vec::new();
                if !refs.positions() {
                    return out;
                }
                // Only children a positional reference can match.
                let positioned = |c: &NodeId| {
                    dom.element(*c)
                        .is_some_and(|e| refs.may_read_position_of(e))
                };
                match inserted {
                    Some(inserted) => {
                        // The siblings after (before) each inserted child: the
                        // walk from one stops where the walk from a child
                        // further back (forward) went, so each sibling is
                        // visited once whatever the number inserted.
                        let mut walk = |forward: bool| {
                            let mut walked: crate::fxhash::FxHashSet<NodeId> = Default::default();
                            for &n in inserted {
                                let mut at = element_sibling(n, forward);
                                while let Some(s) = at {
                                    if !walked.insert(s) {
                                        break;
                                    }
                                    if positioned(&s) {
                                        out.push(s);
                                    }
                                    at = element_sibling(s, forward);
                                }
                            }
                        };
                        if refs.forward {
                            walk(true);
                        }
                        if refs.backward {
                            walk(false);
                        }
                        // (Positions counted from one end do not tell when the
                        // other end moved.)
                        if refs.edges {
                            for &n in inserted {
                                out.extend(
                                    [element_sibling(n, false), element_sibling(n, true)]
                                        .into_iter()
                                        .flatten()
                                        .filter(positioned),
                                );
                            }
                        }
                    }
                    // Insertions only: their `Inserted` changes tell.
                    None if only_insertions.get(&p).is_some_and(|&c| c <= 0) => {}
                    // Removals: the children whose recorded positions changed.
                    None if previous.positions_recorded => {
                        let kids: Vec<NodeId> = dom.element_children(p).collect();
                        let n = kids.len();
                        for (i, &k) in kids.iter().enumerate() {
                            let now = [i as u32, (n - 1 - i) as u32];
                            let changed = previous.position(k).is_none_or(|old| {
                                (refs.forward && old[0] != now[0])
                                    || (refs.backward && old[1] != now[1])
                                    || (refs.edges
                                        && ((old[0] == 0) != (now[0] == 0)
                                            || (old[1] == 0) != (now[1] == 0)))
                            });
                            if changed && positioned(&k) {
                                out.push(k);
                            }
                        }
                    }
                    None if refs.forward || refs.backward => {
                        out.extend(dom.children(p).filter(positioned));
                    }
                    None => {
                        // The children now at the edges.
                        let first = dom.children(p).find(|&c| dom.element(c).is_some());
                        let last = dom.last_child(p).and_then(|l| {
                            if dom.element(l).is_some() {
                                Some(l)
                            } else {
                                element_sibling(l, false)
                            }
                        });
                        out.extend(first.into_iter().chain(last).filter(positioned));
                    }
                }
                out
            };
        // The children of `p` after its children changed: those whose
        // positions a subject reads restyled alone (they may match
        // differently), with the subtrees of those whose positions an
        // ancestor reference reads, and the siblings after those a sibling
        // reference reads.
        let add_children_alone = |p: NodeId,
                                  inserted: Option<&[NodeId]>,
                                  roots: &mut Vec<NodeId>,
                                  soft: &mut Vec<NodeId>| {
            if !shortcuts {
                add_children(p, roots);
                return;
            }
            soft.extend(moved(p, inserted, &deps.subject));
            let mut by_siblings = moved(p, inserted, &deps.sibling);
            let mut by_ancestors = moved(p, inserted, &deps.ancestor);
            if let Some(o) = old_deps {
                soft.extend(moved(p, inserted, &o.subject));
                by_siblings.extend(moved(p, inserted, &o.sibling));
                by_ancestors.extend(moved(p, inserted, &o.ancestor));
            }
            if !by_siblings.is_empty() && features.nth_of {
                add_children(p, roots);
                return;
            }
            // What the positions of the children that moved reach through
            // references (see `crate::invalidation`).
            let mut seen = crate::fxhash::FxHashSet::default();
            for s in by_ancestors.into_iter().chain(by_siblings) {
                if !seen.insert(s) {
                    continue;
                }
                let Some(e) = dom.element(s) else { continue };
                let mut i = inv.position_changed(e);
                if let Some(x) = old_any.and_then(|o| o.position_changed(e)) {
                    i.get_or_insert_with(Invalidation::default).union(&x);
                }
                if let Some(i) = i {
                    if trace::enabled() && (i.descendants.whole || i.sibling_descendants.whole) {
                        trace::instant(
                            Category::Style,
                            "Position change restyles subtrees",
                            rustomium_base::trace_args![
                                ("element", crate::verify::element_label(dom, s)),
                                ("reach", i.describe()),
                            ],
                        );
                    }
                    invalidate(dom, previous, s, &i, roots, soft);
                }
            }
        };
        // The siblings a change of element `n` itself (not of its position)
        // can affect: those after it through `+` / `~`, all of them through
        // `:nth-*(… of S)`. Structural pseudo-classes only depend on
        // positions, which `Children` changes cover.
        let own_change_siblings = |n: NodeId, roots: &mut Vec<NodeId>| {
            if features.nth_of {
                if let Some(p) = dom
                    .parent(n)
                    .filter(|&p| dom.element(p).is_some() || dom.is_shadow_root(p))
                {
                    add_children(p, roots);
                }
            } else if features.sibling_combinators {
                let mut next = dom.next_sibling(n);
                while let Some(s) = next {
                    if dom.element(s).is_some() {
                        roots.push(s);
                    }
                    next = dom.next_sibling(s);
                }
            }
        };
        // A change of whether element `p` is `:empty`: what references
        // reading it reach (its siblings; not its descendants: an empty
        // element has none, and the children an element gains are
        // inserted, restyled whole).
        let empty_inv: Option<Invalidation> = {
            let mut i = inv.empty_changed().cloned();
            if let Some((old, _)) = &env.rule_changes
                && let Some(x) = old.features.inv.empty_changed()
            {
                i.get_or_insert_with(Invalidation::default).union(x);
            }
            i.map(|mut i| {
                i.descendants = FeatureSet::default();
                i.children = FeatureSet::default();
                i
            })
        };
        let empty_changed = |p: NodeId, roots: &mut Vec<NodeId>, soft: &mut Vec<NodeId>| {
            if !shortcuts {
                own_change_siblings(p, roots);
            } else if let Some(i) = &empty_inv {
                invalidate(dom, previous, p, i, roots, soft);
            }
        };
        // The nodes inserted by these changes (and still in the document):
        // other changes inside them are covered by their insertion (their
        // subtrees are restyled whole, what their siblings match from the
        // DOM as it is now).
        let inserted_now: crate::fxhash::FxHashSet<NodeId> = if shortcuts {
            changes
                .iter()
                .filter_map(|&(_, c)| match c {
                    DomChange::Inserted(n) if in_document(n) => Some(n),
                    _ => None,
                })
                .collect()
        } else {
            Default::default()
        };
        // Whether element `n`, inserted by change `at`, came between elements
        // that were adjacent before these changes (`a + b`): not when all
        // elements before it came with these changes too (what a sibling
        // inserted reaches is its own invalidation). Its previous siblings
        // now are those it had, unless others were removed later.
        let last_removal: crate::fxhash::FxHashMap<NodeId, usize> = if shortcuts {
            let removals = changes.iter().enumerate();
            removals
                .filter_map(|(i, &(_, c))| match c {
                    DomChange::Removed { parent, .. } => Some((parent, i)),
                    _ => None,
                })
                .collect()
        } else {
            Default::default()
        };
        let insertion_splits = |n: NodeId, parent: NodeId, at: usize| {
            // (Of many siblings inserted, each does not look at them all.)
            const LOOK_BACK: usize = 8;
            if last_removal.get(&parent).is_some_and(|&r| r > at) {
                return true;
            }
            let mut before = element_sibling(n, false);
            for _ in 0..LOOK_BACK {
                match before {
                    None => return false,
                    Some(b) if inserted_now.contains(&b) => before = element_sibling(b, false),
                    Some(_) => return true,
                }
            }
            true
        };
        // Whether elements that were not adjacent before these changes are
        // where an element was removed before `first`.
        let removal_joins = |first: Option<NodeId>| {
            first
                .and_then(|f| element_sibling(f, false))
                .is_some_and(|p| !inserted_now.contains(&p))
        };
        let under_inserted = |n: NodeId| {
            !inserted_now.is_empty()
                && dom.contains(n)
                && std::iter::once(n)
                    .chain(dom.ancestors(n))
                    .any(|a| inserted_now.contains(&a))
        };
        // Nodes removed from nodes not in the document (removed since, or
        // never inserted): what a removed subtree held when it was removed
        // is not known.
        let removed_outside = dom.has_shadow_roots()
            && changes.iter().any(
                |&(_, c)| matches!(c, DomChange::Removed { parent, .. } if !in_document(parent)),
            );
        // (Traces: where the roots come from, by the index of their first.)
        let mut sources: Vec<(usize, Option<DomChange>, &'static str)> = Vec::new();
        let tracing = trace::enabled();
        // (Traces: elements restyled alone by kind of change: data,
        // inserted, children, removed.)
        let mut alone_by_kind = [0usize; 4];
        let mut last_kind: Option<usize> = None;
        let mut last_len = 0usize;
        // Elements whose only changes are of their `style` attribute, which
        // no selector reads (it changed no feature): restyled from what they
        // matched before (see `Prune::inline`), with how often their own
        // changes restyle them alone; `None`: other changes too.
        // (Not when a selector reads the attribute, the subject's own
        // compound included: its tokens record only what reaches others.)
        let inline_ok = env.rule_changes.is_none()
            && !inv.reads_style
            && !shadow.values().any(|d| d.features.inv.reads_style);
        let mut inline: crate::fxhash::FxHashMap<NodeId, Option<usize>> = Default::default();
        // What changed in each child list, decided once per parent after the
        // loop: the parents whose children changed, and the children
        // inserted into each (in order; inserting many children into one
        // list would otherwise walk its siblings once per child).
        let mut children_changed: crate::fxhash::FxHashSet<NodeId> = Default::default();
        let mut children_changed_order: Vec<NodeId> = Vec::new();
        let mut inserted_into: Vec<(NodeId, Vec<NodeId>)> = Vec::new();
        let mut by_parent: crate::fxhash::FxHashMap<NodeId, usize> = Default::default();
        // Parents all of whose element children are roots already (from a
        // removal): later removals from them add nothing. (A list emptied
        // and filled again a hundred times, as `innerHTML` in a loop does,
        // added every child once per removal.)
        let mut all_children: crate::fxhash::FxHashSet<NodeId> = Default::default();
        for (at, &(version, change)) in changes.iter().enumerate() {
            let style_only = inline_ok
                && matches!(change, DomChange::Data(_))
                && dom.is_style_attribute_change(version);
            if let DomChange::Data(n) = change
                && !style_only
            {
                inline.insert(n, None);
            }
            if tracing {
                sources.push((roots.len(), Some(change), "change"));
                if let Some(k) = last_kind {
                    alone_by_kind[k] += soft.len() - last_len;
                }
                last_len = soft.len();
                last_kind = Some(match change {
                    DomChange::Data(_) => 0,
                    DomChange::Inserted(_) => 1,
                    DomChange::Children(_) => 2,
                    DomChange::Removed { .. } => 3,
                });
            }
            // Changes inside nodes inserted since (not their insertions).
            match change {
                DomChange::Data(n) | DomChange::Children(n) if under_inserted(n) => continue,
                DomChange::Removed { parent, .. } if under_inserted(parent) => continue,
                _ => {}
            }
            match change {
                // What later siblings matched through `+` / `~` with the
                // removed element (positions are `Children` changes).
                DomChange::Removed { node, parent, next } => {
                    // SVG removed from a `display: none` subtree: which of its
                    // elements a full restyle styles may change (see
                    // `restyle_roots`).
                    if in_document(parent)
                        && dom.element(parent).is_some()
                        && (!dom.contains(node)
                            || dom.descendants(node).any(|d| {
                                dom.element(d).map(|e| &e.namespace) == Some(&Some(Namespace::Svg))
                            }))
                        && std::iter::once(parent)
                            .chain(dom.ancestors(parent))
                            .any(|a| {
                                previous
                                    .element_styles(a)
                                    .is_some_and(|s| s.primary.display == Display::None)
                            })
                    {
                        roots.push(parent);
                    }
                    // A slot removed from a shadow tree (a node freed since
                    // may have been one).
                    if shortcuts
                        && in_document(parent)
                        && let Some(h) = dom
                            .containing_shadow_root(parent)
                            .and_then(|r| dom.shadow_host(r))
                        && dom.first_child(h).is_some()
                        && (!dom.contains(node)
                            || (removed_outside && dom.element(node).is_some())
                            || dom
                                .descendants(node)
                                .any(|d| dom.is_html_element(d, "slot")))
                    {
                        roots.push(h);
                    }
                    if !features.sibling_combinators || !in_document(parent) {
                        continue;
                    }
                    let first = next
                        .filter(|&n| dom.contains(n) && dom.parent(n) == Some(parent))
                        .and_then(|n| {
                            if dom.element(n).is_some() {
                                Some(n)
                            } else {
                                element_sibling(n, true)
                            }
                        });
                    if shortcuts && (first.is_some() || next.is_none()) {
                        // Only elements are matched; a node freed since is
                        // assumed to have been one.
                        if dom.contains(node) && dom.element(node).is_none() {
                            continue;
                        }
                        let e = if dom.contains(node) {
                            dom.element(node)
                        } else {
                            None
                        };
                        // The gap it leaves (`a + b`, `a + b + c`) …
                        if removal_joins(first) {
                            apply_gap(parent, first, &mut roots, &mut soft);
                        }
                        // … and what referenced it (`.a ~ .b`).
                        let mut i = inv.sibling_structure(e);
                        if let Some(x) = old_any.and_then(|o| o.sibling_structure(e)) {
                            i.get_or_insert_with(Invalidation::default).union(&x);
                        }
                        if let Some(i) = i {
                            invalidated += 1;
                            invalidate_siblings(dom, previous, first, &i, &mut roots, &mut soft);
                        }
                        continue;
                    }
                    // (Shadow trees' rule maps count too.)
                    // Only elements are matched; a node freed since is
                    // assumed to have been one.
                    let referenced = !dom.contains(node)
                        || dom.element(node).is_some_and(|e| {
                            deps.may_be_sibling_reference(e)
                                || old_deps.is_some_and(|d| d.may_be_sibling_reference(e))
                                || shadow
                                    .values()
                                    .any(|d| d.features.deps.may_be_sibling_reference(e))
                        });
                    if all_children.contains(&parent) {
                        continue;
                    }
                    if !referenced {
                        // It only came between the elements after it and
                        // their earlier siblings (`a + b`, `a + b + c`).
                        let mut at =
                            next.filter(|&n| dom.contains(n) && dom.parent(n) == Some(parent));
                        let mut left = gap_reach;
                        while let Some(s) = at {
                            if left == 0 {
                                break;
                            }
                            if dom.element(s).is_some() {
                                roots.push(s);
                                left -= 1;
                            }
                            at = dom.next_sibling(s);
                        }
                        continue;
                    }
                    match next.filter(|&n| dom.contains(n) && dom.parent(n) == Some(parent)) {
                        Some(n) => {
                            let mut at = Some(n);
                            while let Some(s) = at {
                                if dom.element(s).is_some() {
                                    roots.push(s);
                                }
                                at = dom.next_sibling(s);
                            }
                        }
                        None => {
                            add_children(parent, &mut roots);
                            all_children.insert(parent);
                        }
                    }
                }
                DomChange::Data(n) | DomChange::Inserted(n) => {
                    if !in_document(n) {
                        continue;
                    }
                    if let Some(h) = host_of_slottable(n).or_else(|| host_of_slot(n)) {
                        // Nodes move between slots when the `slot`
                        // attribute of a host's child or the `name` of a
                        // slot changes; other changes are the element's own.
                        let moves = match (change, dom.element(n), previous.tokens_of(n)) {
                            (DomChange::Data(_), Some(e), Some(old)) => {
                                crate::invalidation::attr_changed(old, e, "slot")
                                    || (dom.is_slot(n)
                                        && crate::invalidation::attr_changed(old, e, "name"))
                            }
                            _ => true,
                        };
                        if moves {
                            roots.push(h);
                        }
                    }
                    // A slot inserted into a shadow tree (inside `n`).
                    if shortcuts
                        && matches!(change, DomChange::Inserted(_))
                        && dom.element(n).is_some()
                        && let Some(h) = dom
                            .containing_shadow_root(n)
                            .and_then(|r| dom.shadow_host(r))
                        && dom.first_child(h).is_some()
                        && dom.descendants(n).any(|d| dom.is_slot(d))
                    {
                        roots.push(h);
                    }
                    if dom.element(n).is_some() {
                        if matches!(change, DomChange::Inserted(_)) {
                            roots.push(n);
                            if features.siblings
                                && let Some(p) = dom.parent_element(n).or_else(|| {
                                    dom.parent(n)
                                        .filter(|&p| shortcuts && dom.is_shadow_root(p))
                                })
                            {
                                // (Once per parent, after all changes.)
                                match by_parent.get(&p) {
                                    Some(&i) => inserted_into[i].1.push(n),
                                    None => {
                                        by_parent.insert(p, inserted_into.len());
                                        inserted_into.push((p, vec![n]));
                                    }
                                }
                            }
                            // What the later siblings match through `+` / `~`
                            // may change with the new element, and with it
                            // what their descendants match (`a + b c`): not a
                            // change of position, so restyle them whole. An
                            // element no sibling reference can match only
                            // comes between the next one and its earlier
                            // siblings (`a + b`).
                            if shortcuts {
                                // The gap it comes into (`a + b`) and what
                                // references it (`.a ~ .b`); `:nth-*(… of
                                // S)` counts are positions, which the
                                // children's restyle above covers.
                                if let Some(p) = dom.parent(n)
                                    && insertion_splits(n, p, at)
                                {
                                    apply_gap(p, element_sibling(n, true), &mut roots, &mut soft);
                                }
                                let e = dom.element(n);
                                let mut i = inv.sibling_structure(e);
                                if let Some(x) = old_any.and_then(|o| o.sibling_structure(e)) {
                                    i.get_or_insert_with(Invalidation::default).union(&x);
                                }
                                if tracing && let Some(i) = &i {
                                    trace::instant(
                                        Category::Style,
                                        "Insertion invalidates siblings",
                                        rustomium_base::trace_args![
                                            ("element", crate::verify::element_label(dom, n)),
                                            ("reach", i.describe()),
                                        ],
                                    );
                                }
                                if let Some(i) = i {
                                    invalidated += 1;
                                    invalidate_siblings(
                                        dom,
                                        previous,
                                        element_sibling(n, true),
                                        &i,
                                        &mut roots,
                                        &mut soft,
                                    );
                                }
                            } else {
                                own_change_siblings(n, &mut roots);
                            }
                        } else {
                            match own_change(n) {
                                None => {
                                    if trace::enabled() {
                                        trace::instant(
                                            Category::Style,
                                            "Change restyles a subtree",
                                            rustomium_base::trace_args![
                                                ("element", crate::verify::element_label(dom, n)),
                                                ("same_features", same_signatures),
                                                ("styled", previous.tokens_of(n).is_some()),
                                                ("rule_changes", env.rule_changes.is_some()),
                                            ],
                                        );
                                    }
                                    roots.push(n);
                                    own_change_siblings(n, &mut roots);
                                }
                                Some((i, subtree)) => {
                                    if subtree {
                                        roots.push(n);
                                    }
                                    soft.push(n);
                                    // (Its tokens hold every feature of it
                                    // that selectors read: the same tokens,
                                    // the same matches.)
                                    let same_tokens = style_only
                                        && i.is_none()
                                        && dom.element(n).is_some_and(|e| {
                                            previous.tokens_of(n) == Some(&*inv.tokens(e))
                                        });
                                    let entry = inline.entry(n).or_insert(Some(0));
                                    match &mut *entry {
                                        Some(c) if same_tokens => *c += 1,
                                        _ => *entry = None,
                                    }
                                    if let Some(i) = i {
                                        invalidated += 1;
                                        invalidate(dom, previous, n, &i, &mut roots, &mut soft);
                                    }
                                }
                            }
                        }
                    } else if features.empty
                        && let Some(p) = dom.parent_element(n)
                    {
                        if empty_alone {
                            soft.push(p);
                        } else {
                            roots.push(p);
                        }
                        // `:empty` of `p` may change what its siblings match.
                        empty_changed(p, &mut roots, &mut soft);
                    }
                }
                DomChange::Children(p) => {
                    if !in_document(p) {
                        continue;
                    }
                    if dom.shadow_root(p).is_some() {
                        // Light-DOM children came or went (or the shadow
                        // root was attached).
                        roots.push(p);
                    } else if shortcuts {
                        // (Slots that come or go: their `Inserted` and
                        // `Removed` changes.)
                        if dom.is_shadow_root(p) {
                            // The shadow root's own children: positions.
                            if features.siblings && children_changed.insert(p) {
                                children_changed_order.push(p);
                            }
                            continue;
                        }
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
                    if features.siblings && children_changed.insert(p) {
                        children_changed_order.push(p);
                    }
                    if features.empty {
                        if empty_alone {
                            soft.push(p);
                        } else {
                            roots.push(p);
                        }
                        // `:empty` of `p` may change what its siblings match.
                        empty_changed(p, &mut roots, &mut soft);
                    }
                }
            }
        }
        if let Some(k) = last_kind {
            alone_by_kind[k] += soft.len() - last_len;
        }
        // The child lists that changed: positions (see `add_children_alone`).
        let before = soft.len();
        for &p in &children_changed_order {
            add_children_alone(p, None, &mut roots, &mut soft);
        }
        alone_by_kind[2] += soft.len() - before;
        let before = soft.len();
        for (p, inserted) in &inserted_into {
            add_children_alone(*p, Some(inserted), &mut roots, &mut soft);
        }
        alone_by_kind[1] += soft.len() - before;
        rustomium_base::stats::add(
            "style.incremental.child_lists",
            (children_changed_order.len() + inserted_into.len()) as u64,
        );
        invalidation.arg_with("alone_by_change", || format!("{alone_by_kind:?}"));
        // (Where the timeline's elements are in `soft`, see `timeline`
        // below.)
        let extra_from = soft.len();
        soft.extend(
            extra
                .iter()
                .copied()
                .filter(|&n| in_document(n) && dom.element(n).is_some()),
        );
        let extra_to = soft.len();
        if tracing {
            sources.push((roots.len(), None, "dir"));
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
                let (DomChange::Data(n)
                | DomChange::Inserted(n)
                | DomChange::Children(n)
                | DomChange::Removed { parent: n, .. }) = change;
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
        if tracing {
            sources.push((roots.len(), None, "stylesheet"));
        }
        let quirks = dom.document_mode(document) == DocumentMode::Quirks;
        let mctx = MatchingContext::new(dom, quirks, options.state);
        let mut has_matches = previous.has_matches.clone();
        if let Some((old, changed)) = &env.rule_changes {
            let selectors = &changed.selectors;
            // Stylesheets changed: the elements the changed rules match
            // (now; those they matched before and no longer do changed
            // through DOM changes, which restyle them anyway).
            // A `:has()` compound gone with DOM changes: what it matched
            // before is not known (its subjects matched rules that are gone,
            // their descendants changed).
            if !changes.is_empty()
                && old
                    .features
                    .has
                    .compounds
                    .iter()
                    .any(|o| !data.features.has.compounds.contains(o))
            {
                return fallback(":has() rules removed with DOM changes");
            }
            let mut span = trace::span(Category::Style, "Stylesheet invalidation");
            has_matches = data.features.has.remap_matches(
                &old.features.has,
                &previous.has_matches,
                &mctx,
                document,
            );
            // The selectors in a rule map of their own: each element is
            // matched against those of its buckets that its ancestors may
            // match (the ancestor filter), as in a full restyle.
            let changed_map = RuleMap::of_selectors(selectors, quirks);
            let mut changed_matches = changed_map.matching_elements(&mctx, document, quirks);
            let before = roots.len() + soft.len();
            // The elements (or pseudo-elements) animated with keyframes
            // that changed.
            let animated_with_changed_keyframes = |n: NodeId| {
                previous.element_styles(n).is_some_and(|s| {
                    [
                        Some(&s.primary),
                        s.before.as_ref(),
                        s.after.as_ref(),
                        s.marker.as_ref(),
                    ]
                    .into_iter()
                    .flatten()
                    .any(|v| {
                        v.animations
                            .names
                            .iter()
                            .flatten()
                            .any(|name| changed.keyframes.contains(name))
                    })
                })
            };
            changed_matches.sort_unstable_by_key(|n| (n.index(), n.generation()));
            let matches_changed = |n: NodeId| {
                changed_matches
                    .binary_search_by_key(&(n.index(), n.generation()), |m| {
                        (m.index(), m.generation())
                    })
                    .is_ok()
            };
            for n in dom.descendants(document) {
                if dom.element(n).is_none() {
                    continue;
                }
                if matches_changed(n)
                    || !changed.keyframes.is_empty() && animated_with_changed_keyframes(n)
                {
                    // A rule applies to its subject only: the descendants
                    // inherit (their own matches changed only if they match
                    // changed rules too).
                    if shortcuts {
                        soft.push(n);
                    } else {
                        roots.push(n);
                    }
                }
            }
            span.arg("selectors", selectors.len())
                .arg("keyframes", changed.keyframes.len())
                .arg("elements", roots.len() + soft.len() - before);
        }
        if tracing {
            sources.push((roots.len(), None, ":has()"));
        }
        if !data.features.has.is_empty() {
            let mut span = trace::span(Category::Style, ":has() invalidation");
            // The elements a `:has()` compound may match whose descendants
            // (or later siblings) changed: restyled where a compound's
            // match changed.
            let has = &data.features.has;
            // Candidates with their distance above the nearest change
            // (compounds that only look a few levels down skip the farther
            // ones) and what the changes below them touched (compounds
            // reading none of the features that changed skip them).
            let mut candidates: crate::fxhash::FxHashMap<NodeId, (usize, usize)> =
                Default::default();
            let mut touches = Touches::default();
            // The tokens of the elements changed are comparable with those
            // recorded (see `HasTouch`).
            let tokens_comparable = previous.sig_stamp == inv.stamp && inv.stamp != 0;
            let add = |candidates: &mut crate::fxhash::FxHashMap<NodeId, (usize, usize)>,
                       touches: &mut Touches,
                       a: NodeId,
                       distance: usize,
                       t: usize| {
                match candidates.get_mut(&a) {
                    Some(c) => {
                        c.0 = c.0.min(distance);
                        c.1 = touches.merge(c.1, t);
                    }
                    None => {
                        candidates.insert(a, (distance, t));
                    }
                }
            };
            // Ancestors already walked at that distance or closer, for
            // changes touching no more (with their ancestors and previous
            // siblings), end the walk.
            let mut walked: crate::fxhash::FxHashMap<NodeId, (usize, usize)> = Default::default();
            // (Sibling subtrees already added for `inner_siblings`.)
            // Each walk goes on to the last sibling, so a walk that reaches
            // a sibling already walked (with the same touches) stops there:
            // a parent whose children change many times is walked once
            // (css/selectors/invalidation/has-complexity.html).
            let mut inner_walked: crate::fxhash::FxHashSet<(NodeId, usize)> = Default::default();
            // (Parents whose children were added for `siblings`, and
            // previous siblings added at a distance with touches: the same
            // for walks towards the first sibling.)
            let mut children_added: crate::fxhash::FxHashSet<(NodeId, usize)> = Default::default();
            let mut previous_walked: crate::fxhash::FxHashSet<(NodeId, usize, usize)> =
                Default::default();
            // Removals touch what the removed subtrees had: their elements
            // now, with the attributes they had (unless changed since:
            // anything then), and those of every subtree removed. (An
            // element that left a subtree is in the subtree of the last
            // removal of one of its ancestors or itself: other removals
            // further down would be logged later.)
            let mut tree_parents: crate::fxhash::FxHashSet<NodeId> = Default::default();
            let inserted: crate::fxhash::FxHashSet<NodeId> = changes
                .iter()
                .filter_map(|&(_, c)| match c {
                    DomChange::Inserted(n) => Some(n),
                    _ => None,
                })
                .collect();
            let removed_touch = {
                let mut data_changed: crate::fxhash::FxHashSet<NodeId> = Default::default();
                for &(_, change) in changes {
                    match change {
                        DomChange::Data(n) => {
                            data_changed.insert(n);
                        }
                        DomChange::Inserted(n) => {
                            if in_document(n)
                                && let Some(p) = dom.parent(n)
                            {
                                tree_parents.insert(p);
                            }
                        }
                        DomChange::Removed { parent, .. } => {
                            tree_parents.insert(parent);
                        }
                        DomChange::Children(_) => {}
                    }
                }
                let mut keys = Vec::new();
                let mut unknown = false;
                'removed: for &(_, change) in changes {
                    if let DomChange::Removed { node, .. } = change {
                        if !dom.contains(node) {
                            unknown = true;
                            break;
                        }
                        for d in dom.descendants(node) {
                            if let Some(e) = dom.element(d) {
                                if data_changed.contains(&d) {
                                    unknown = true;
                                    break 'removed;
                                }
                                tree_keys(e, &mut keys);
                            }
                        }
                    }
                }
                // Insertions touch what the inserted subtrees have now (one
                // touch for all of them: walks from many insertions merge
                // nothing).
                let mut inserted_keys = Vec::new();
                for &(_, change) in changes {
                    if let DomChange::Inserted(n) = change
                        && in_document(n)
                    {
                        for d in dom.descendants(n) {
                            if let Some(e) = dom.element(d) {
                                tree_keys(e, &mut inserted_keys);
                            }
                        }
                    }
                }
                if unknown {
                    (0, touches.id(HasTouch::tree(inserted_keys)))
                } else {
                    keys.append(&mut inserted_keys);
                    let t = touches.id(HasTouch::tree(keys));
                    (t, t)
                }
            };
            let (removed_touch, inserted_touch) = removed_touch;
            let structural_touch = touches.id(HasTouch::tree(Vec::new()));
            // Whether a compound reads something of what changes touched, by
            // touch (merged touches reach what one of them does): changes
            // that touched nothing of the kind gather no candidates.
            let mut reaching: crate::fxhash::FxHashMap<usize, bool> = Default::default();
            // (For traces: changes touching anything, by kind.)
            let mut all_touches = [0u32; 4];
            for &(_, change) in changes {
                let (DomChange::Data(n)
                | DomChange::Inserted(n)
                | DomChange::Children(n)
                | DomChange::Removed { parent: n, .. }) = change;
                if !in_document(n) {
                    continue;
                }
                // (The document's `:has()` arguments do not see inside
                // shadow trees.)
                if dom.has_shadow_roots() && dom.containing_shadow_root(n).is_some() {
                    continue;
                }
                // An element without tokens inside a subtree inserted in
                // this batch: what it has now is what the insertion
                // touched (its compounds are matched in full).
                if let DomChange::Data(n) = change
                    && dom.element(n).is_some()
                    && previous.tokens_of(n).is_none()
                    && std::iter::once(n)
                        .chain(dom.ancestors(n))
                        .any(|a| inserted.contains(&a))
                {
                    continue;
                }
                // What it touched: attributes of an element (the features
                // whose tokens changed), or anything.
                let t = match change {
                    // Text: `:empty`, `:dir()`.
                    DomChange::Data(n) if dom.element(n).is_none() => structural_touch,
                    DomChange::Data(n) if tokens_comparable => {
                        match (dom.element(n), previous.tokens_of(n)) {
                            (Some(e), Some(old)) => touches.id(HasTouch::attributes(
                                crate::invalidation::changed_feature_keys(old, &inv.tokens(e)),
                            )),
                            _ => 0,
                        }
                    }
                    // Elements inserted: what the subtree has (its own
                    // compounds are matched in full below).
                    DomChange::Inserted(_) => inserted_touch,
                    DomChange::Removed { .. } => removed_touch,
                    // Children inserted or removed (logged with those).
                    DomChange::Children(p) if tree_parents.contains(&p) => structural_touch,
                    _ => 0,
                };
                if t == 0 {
                    all_touches[match change {
                        DomChange::Data(_) => 0,
                        DomChange::Children(_) => 1,
                        DomChange::Inserted(_) => 2,
                        DomChange::Removed { .. } => 3,
                    }] += 1;
                }
                let reaches = *reaching.entry(t).or_insert_with(|| {
                    let touch = &touches.list[t];
                    has.reads
                        .iter()
                        .zip(&has.tree_reads)
                        .any(|(reads, tree)| touch.reaches(reads, tree.as_deref()))
                });
                if !reaches && !matches!(change, DomChange::Inserted(_)) {
                    continue;
                }
                // The compounds inside an inserted subtree (built before
                // it was inserted, they were not matched), and inside the
                // subtree of an element whose attributes changed when
                // `:has()` arguments read the ancestors' attributes.
                if dom.element(n).is_some()
                    && (matches!(change, DomChange::Inserted(_))
                        || has.reads_ancestors && matches!(change, DomChange::Data(_)))
                {
                    let t = if matches!(change, DomChange::Inserted(_)) {
                        0
                    } else {
                        t
                    };
                    for d in dom.descendants(n).skip(1) {
                        if dom.element(d).is_some_and(|e| has.may_match(e)) {
                            add(&mut candidates, &mut touches, d, 0, t);
                        }
                    }
                }
                // Sibling combinators inside the arguments: the later
                // siblings of the element (all the children of a parent whose
                // children changed) and their subtrees.
                if has.inner_siblings && reaches {
                    let mut first = match change {
                        DomChange::Data(x) | DomChange::Inserted(x) => {
                            if dom.element(x).is_some() {
                                dom.next_sibling(x)
                            } else {
                                None
                            }
                        }
                        DomChange::Children(p) | DomChange::Removed { parent: p, .. } => {
                            dom.first_child(p)
                        }
                    };
                    while let Some(s) = first {
                        first = dom.next_sibling(s);
                        if dom.element(s).is_none() {
                            continue;
                        }
                        if !inner_walked.insert((s, t)) {
                            break;
                        }
                        for d in dom.descendants(s) {
                            if dom.element(d).is_some_and(|e| has.may_match(e)) {
                                add(&mut candidates, &mut touches, d, 0, t);
                            }
                        }
                    }
                }
                // The siblings of a removed or inserted node (`:has(~ x)`,
                // `:has(+ x)`; the later ones too, whose later siblings'
                // positions changed: `:has(~ :nth-of-type(2))`): the walk
                // below starts at its parent.
                if has.siblings
                    && let DomChange::Removed { parent: p, .. } | DomChange::Children(p) = change
                    && children_added.insert((p, t))
                {
                    for c in dom.children(p) {
                        if dom.element(c).is_some_and(|e| has.may_match(e)) {
                            add(&mut candidates, &mut touches, c, 0, t);
                        }
                    }
                }
                let mut at = if dom.element(n).is_some() {
                    Some(n)
                } else {
                    dom.parent_element(n)
                };
                let mut distance = 0;
                // (An inserted element was not matched before; the walk
                // goes on from its parent with what it touched.)
                if let (DomChange::Inserted(_), Some(a)) = (change, at)
                    && dom.element(n).is_some()
                {
                    if dom.element(a).is_some_and(|e| has.may_match(e)) {
                        add(&mut candidates, &mut touches, a, 0, 0);
                    }
                    if !reaches {
                        continue;
                    }
                    if has.siblings {
                        let mut prev = dom.previous_sibling(a);
                        while let Some(p) = prev {
                            if !previous_walked.insert((p, 0, t)) {
                                break;
                            }
                            if dom.element(p).is_some_and(|e| has.may_match(e)) {
                                add(&mut candidates, &mut touches, p, 0, t);
                            }
                            prev = dom.previous_sibling(p);
                        }
                    }
                    at = dom.parent_element(a);
                    distance = 1;
                }
                while let Some(a) = at {
                    match walked.get(&a).copied() {
                        Some((d, w)) if d <= distance && touches.covers(w, t) => break,
                        Some((d, w)) => {
                            let m = touches.merge(w, t);
                            walked.insert(a, (d.min(distance), m));
                        }
                        None => {
                            walked.insert(a, (distance, t));
                        }
                    }
                    if dom.element(a).is_some_and(|e| has.may_match(e)) {
                        add(&mut candidates, &mut touches, a, distance, t);
                    }
                    if has.siblings {
                        let mut prev = dom.previous_sibling(a);
                        while let Some(p) = prev {
                            if !previous_walked.insert((p, distance, t)) {
                                break;
                            }
                            if dom.element(p).is_some_and(|e| has.may_match(e)) {
                                add(&mut candidates, &mut touches, p, distance, t);
                            }
                            prev = dom.previous_sibling(p);
                        }
                    }
                    at = dom.parent_element(a);
                    distance += 1;
                }
            }
            // (In a stable order.)
            let mut candidates: Vec<(NodeId, (usize, usize))> = candidates.into_iter().collect();
            candidates.sort_unstable_by_key(|&(a, (d, _))| (d, a.index()));
            span.arg_with("all_touches", || format!("{all_touches:?}"));
            span.arg("walked", walked.len())
                .arg("candidates", candidates.len())
                .arg("touches", touches.list.len());
            let mut checked = crate::fxhash::FxHashSet::default();
            let mut compounds = Vec::new();
            let mut has_changed: Vec<NodeId> = Vec::new();
            let updated = Arc::make_mut(&mut has_matches);
            let mut evaluated = 0u64;
            // While tracing: evaluations and time per compound.
            let mut per_compound: Option<Vec<(u64, u64)>> = span
                .is_recording()
                .then(|| vec![(0, 0); has.compounds.len()]);
            for (a, (distance, t)) in candidates {
                if !checked.insert(a) {
                    continue;
                }
                let Some(e) = dom.element(a) else { continue };
                let touch = &touches.list[t];
                let mut changed = false;
                let mut changed_referenced = false;
                // What the referenced compounds that changed restyle
                // (`None`: unknown).
                let mut reach: Option<Invalidation> = Some(Invalidation::default());
                has.candidates_into(e, &mut compounds);
                for &i in &compounds {
                    let sel = &has.compounds[i].1;
                    if has.reach[i].is_some_and(|r| r < distance)
                        || !touch.reaches(&has.reads[i], has.tree_reads[i].as_deref())
                    {
                        continue;
                    }
                    evaluated += 1;
                    let t = per_compound.as_ref().map(|_| std::time::Instant::now());
                    let matched = mctx.matches(sel, a);
                    if let (Some(pc), Some(t)) = (per_compound.as_mut(), t) {
                        pc[i].0 += 1;
                        pc[i].1 += t.elapsed().as_nanos() as u64;
                    }
                    if matched != updated.contains(&(i, a)) {
                        changed = true;
                        // (What the old rule maps reached through it too.)
                        let old_reach = old_any.and_then(|o| o.of_has_compound(&sel.components));
                        let referenced = has.referenced[i] || old_reach.is_some();
                        changed_referenced |= referenced;
                        if referenced {
                            match (&mut reach, &data.features.has_inv[i]) {
                                (Some(r), Some(x)) => r.union(x),
                                (Some(_), None) if !has.referenced[i] => {}
                                _ => reach = None,
                            }
                            if let (Some(r), Some(x)) = (&mut reach, old_reach) {
                                r.union(x);
                            }
                        }
                        if matched {
                            updated.insert((i, a));
                        } else {
                            updated.remove(&(i, a));
                        }
                    }
                }
                if changed {
                    // Its descendants and later siblings only depend on it if
                    // a compound that changed is in a reference
                    // (`a:has(…) b`, `a:has(…) + b`).
                    if shortcuts && !changed_referenced {
                        soft.push(a);
                    } else if shortcuts && let Some(r) = &reach {
                        soft.push(a);
                        invalidated += 1;
                        invalidate(dom, previous, a, r, &mut roots, &mut soft);
                    } else {
                        if trace::enabled() {
                            trace::instant(
                                Category::Style,
                                ":has() change restyles a subtree",
                                rustomium_base::trace_args![
                                    ("element", crate::verify::element_label(dom, a)),
                                    ("shortcuts", shortcuts)
                                ],
                            );
                        }
                        roots.push(a);
                        own_change_siblings(a, &mut roots);
                    }
                    has_changed.push(a);
                }
            }
            HAS_EVALUATIONS.set(HAS_EVALUATIONS.get() + evaluated);
            if span.is_recording() {
                span.arg("changed", has_changed.len());
                span.arg_with("changed_subtrees", || {
                    has_changed
                        .iter()
                        .take(4)
                        .map(|&n| {
                            let e = dom.element(n);
                            format!(
                                "{} <{} class={:?}>",
                                dom.descendants(n)
                                    .filter(|&d| dom.element(d).is_some())
                                    .count(),
                                e.map_or("?", |e| &*e.local_name),
                                e.and_then(|e| e.attribute_ns(None, "class")).unwrap_or("")
                            )
                        })
                        .collect::<Vec<_>>()
                        .join("; ")
                });
            }
            span.arg("checked", checked.len())
                .arg("evaluated", evaluated)
                .arg("compounds", has.compounds.len())
                .arg("any", has.any);
            if let Some(pc) = per_compound {
                let mut top: Vec<(usize, (u64, u64))> = pc
                    .into_iter()
                    .enumerate()
                    .filter(|(_, c)| c.0 > 0)
                    .collect();
                top.sort_by_key(|a| std::cmp::Reverse(a.1.1));
                const KEYS: [&str; 6] = ["top1", "top2", "top3", "top4", "top5", "top6"];
                for (key, (i, (n, ns))) in KEYS.into_iter().zip(top) {
                    span.arg_with(key, || {
                        format!(
                            "{}: {n} evaluated, {:.2} ms",
                            has.compounds[i].1.describe(),
                            ns as f64 / 1e6
                        )
                    });
                }
            }
            trace_has_work(&mctx, "invalidation");
        }
        if tracing {
            sources.push((roots.len(), None, "validity"));
        }
        if features.validity {
            // A form or fieldset matches `:valid` / `:invalid` from its
            // descendants.
            let extra: Vec<NodeId> = roots
                .iter()
                .chain(&soft)
                .flat_map(|&r| dom.ancestors(r))
                .filter(|&a| {
                    dom.element(a)
                        .is_some_and(|e| e.is_html("form") || e.is_html("fieldset"))
                })
                .collect();
            roots.extend(extra);
        }
        if tracing {
            sources.push((roots.len(), None, "shadow"));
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
                let (DomChange::Data(n)
                | DomChange::Inserted(n)
                | DomChange::Children(n)
                | DomChange::Removed { parent: n, .. }) = change;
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
        // (The root element can be restyled alone.)
        if roots.contains(root) {
            return fallback("the root element changed");
        }
        if tracing {
            // The sources of the roots with large subtrees.
            let mut seen = crate::fxhash::FxHashSet::default();
            for (i, &r) in roots.iter().enumerate() {
                if !seen.insert(r)
                    || dom
                        .descendants(r)
                        .filter(|&d| dom.element(d).is_some())
                        .nth(1000)
                        .is_none()
                {
                    continue;
                }
                let Some(&(_, change, by)) = sources.iter().rev().find(|s| s.0 <= i) else {
                    continue;
                };
                let (kind, of) = match change {
                    Some(DomChange::Data(n)) => ("data", Some(n)),
                    Some(DomChange::Inserted(n)) => ("inserted", Some(n)),
                    Some(DomChange::Children(n)) => ("children", Some(n)),
                    Some(DomChange::Removed { parent, .. }) => ("removed from", Some(parent)),
                    None => (by, None),
                };
                trace::instant(
                    Category::Style,
                    "Large restyle root",
                    rustomium_base::trace_args![
                        ("root", crate::verify::element_label(dom, r)),
                        ("by", kind),
                        (
                            "of",
                            of.map(|n| crate::verify::element_label(dom, n))
                                .unwrap_or_default()
                        ),
                    ],
                );
            }
        }
        // The elements restyled only because the timeline asked (their
        // animations started, ended or animate): their selectors match as
        // before, they are styled from the blocks they matched (unless the
        // rules changed, or a DOM change reached them too).
        let timeline: crate::fxhash::FxHashSet<NodeId> =
            if env.rule_changes.is_none() && extra_to > extra_from {
                let others: crate::fxhash::FxHashSet<NodeId> = soft[..extra_from]
                    .iter()
                    .chain(&soft[extra_to..])
                    .chain(&roots)
                    .copied()
                    .collect();
                soft[extra_from..extra_to]
                    .iter()
                    .copied()
                    .filter(|n| !others.contains(n))
                    .collect()
            } else {
                Default::default()
            };
        invalidation.arg("roots", roots.len());
        invalidation.arg("alone", soft.len());
        rustomium_base::stats::add("style.incremental.root_marks", roots.len() as u64);
        rustomium_base::stats::add("style.incremental.alone_marks", soft.len() as u64);
        invalidation.arg_with("alone_labels", || {
            let unique: crate::fxhash::FxHashSet<NodeId> = soft.iter().copied().collect();
            let mut count: std::collections::HashMap<String, usize> = Default::default();
            for &n in &unique {
                *count
                    .entry(crate::verify::element_label(dom, n))
                    .or_default() += 1;
            }
            let mut v: Vec<(String, usize)> = count.into_iter().collect();
            v.sort_by_key(|x| std::cmp::Reverse(x.1));
            format!("{} distinct: {:?}", unique.len(), &v[..v.len().min(8)])
        });
        invalidation.arg("invalidation_sets", invalidated);
        invalidation.arg_with("references", || deps.describe());
        invalidation.arg_with("features", || inv.describe());
        invalidation.arg_with("gap", || gap.describe());
        if invalidation.is_recording() {
            // What the restyled subtrees come from, and how big they are.
            let mut data = std::collections::HashSet::new();
            let mut inserted = std::collections::HashSet::new();
            for &(_, change) in changes {
                match change {
                    DomChange::Data(n) => {
                        data.insert(n);
                    }
                    DomChange::Inserted(n) => {
                        inserted.insert(n);
                    }
                    DomChange::Children(_) | DomChange::Removed { .. } => {}
                }
            }
            let mut sizes = [0usize; 4];
            let mut largest: Vec<(usize, NodeId)> = Vec::new();
            let mut seen = std::collections::HashSet::new();
            for &r in &roots {
                if !seen.insert(r) || dom.ancestors(r).any(|a| roots.contains(&a)) {
                    continue;
                }
                let size = dom
                    .descendants(r)
                    .filter(|&d| dom.element(d).is_some())
                    .count();
                let after_changed = || {
                    let mut prev = dom.previous_sibling(r);
                    while let Some(p) = prev {
                        if data.contains(&p) {
                            return true;
                        }
                        prev = dom.previous_sibling(p);
                    }
                    false
                };
                let kind = if inserted.contains(&r) {
                    1
                } else if data.contains(&r) {
                    0
                } else if after_changed() {
                    3
                } else {
                    2
                };
                sizes[kind] += size;
                largest.push((size, r));
            }
            largest.sort_by_key(|a| std::cmp::Reverse(a.0));
            invalidation
                .arg("elements_under_changed", sizes[0])
                .arg("elements_inserted", sizes[1])
                .arg("elements_other", sizes[2])
                .arg("elements_in_later_siblings", sizes[3]);
            invalidation.arg_with("largest_roots", || {
                largest
                    .iter()
                    .take(4)
                    .map(|&(size, n)| {
                        let e = dom.element(n);
                        format!(
                            "{size} <{} class={:?}>{}",
                            e.map_or("?", |e| &*e.local_name),
                            e.and_then(|e| e.attribute_ns(None, "class")).unwrap_or(""),
                            if data.contains(&n) {
                                " (changed)"
                            } else if inserted.contains(&n) {
                                " (inserted)"
                            } else if soft.contains(&n) {
                                " (alone)"
                            } else if dom.contains(n)
                                && dom.parent(n).is_some_and(|p| {
                                    changes.iter().any(|&(_, c)| match c {
                                        DomChange::Children(q) => q == p,
                                        DomChange::Inserted(x) => {
                                            dom.contains(x) && dom.parent(x) == Some(p)
                                        }
                                        DomChange::Removed { parent, .. } => parent == p,
                                        DomChange::Data(_) => false,
                                    })
                                })
                            {
                                " (siblings changed)"
                            } else {
                                ""
                            }
                        )
                    })
                    .collect::<Vec<_>>()
                    .join("; ")
            });
        }
        // (Restyled alone by their own changes only.)
        let inline: crate::fxhash::FxHashSet<NodeId> = {
            let mut count: crate::fxhash::FxHashMap<NodeId, usize> = inline
                .iter()
                .filter(|(_, c)| c.is_some_and(|c| c > 0))
                .map(|(&n, _)| (n, 0))
                .collect();
            if !count.is_empty() {
                for n in &soft {
                    if let Some(c) = count.get_mut(n) {
                        *c += 1;
                    }
                }
                for n in &roots {
                    count.remove(n);
                }
            }
            count
                .into_iter()
                .filter(|(n, c)| inline.get(n) == Some(&Some(*c)))
                .map(|(n, _)| n)
                .collect()
        };
        invalidation.arg("inline_only", inline.len());
        drop(invalidation);
        let mut out = self.restyle_roots(
            dom,
            device,
            options,
            previous,
            env,
            has_matches,
            roots,
            soft,
            inline,
            timeline,
        )?;
        // Positions changed only among the children of these.
        if deps_positions {
            if out.positions_recorded {
                // (Once per parent: a list emptied and filled again logs a
                // change of it per child.)
                let mut done: crate::fxhash::FxHashSet<NodeId> = Default::default();
                for &(_, change) in changes {
                    if let DomChange::Children(p) = change
                        && done.insert(p)
                        && in_document(p)
                    {
                        out.record_positions(dom, p);
                    }
                }
            } else {
                for n in dom.descendants(document) {
                    if dom.element(n).is_some() {
                        out.record_positions(dom, n);
                    }
                }
                out.positions_recorded = true;
            }
        }
        Some(out)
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
        let env = self.incremental_env(dom, document, device, &options, previous, false)?;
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
        self.restyle_roots(
            dom,
            device,
            options,
            previous,
            env,
            has_matches,
            roots,
            Vec::new(),
            Default::default(),
            Default::default(),
        )
    }

    /// `previous`, current styles of the document, with the elements of
    /// `display: none` subtrees styled too, as with
    /// [`ResolveOptions::style_hidden`]: of the outermost such subtree
    /// around `node`, or of all of them (`None`). `None` when this cannot
    /// be done (the caller resolves everything), or when `node` is in none.
    pub fn style_hidden_subtrees(
        &mut self,
        dom: &Dom,
        document: NodeId,
        device: &Device,
        options: ResolveOptions<'_>,
        previous: &ComputedStyles,
        node: Option<NodeId>,
    ) -> Option<ComputedStyles> {
        let hidden = |n: NodeId| {
            previous
                .element_styles(n)
                .is_some_and(|s| s.primary.display == Display::None)
        };
        let mut roots = Vec::new();
        match node {
            Some(n) => {
                let mut at = dom.flat_tree_parent(n);
                while let Some(a) = at {
                    if hidden(a) {
                        roots = vec![a];
                    }
                    at = dom.flat_tree_parent(a);
                }
                if roots.is_empty() {
                    return None;
                }
            }
            // (Those inside others are left out as such.)
            None if dom.has_shadow_roots() => {
                roots.extend(dom.shadow_including_descendants(document));
                roots.retain(|&n| hidden(n));
            }
            None => roots.extend(dom.descendants(document).filter(|&n| hidden(n))),
        }
        let env = self.incremental_env(dom, document, device, &options, previous, false)?;
        if env.shadow.len() != previous.shadow.len()
            || env
                .shadow
                .iter()
                .any(|(r, d)| previous.shadow.get(r).is_none_or(|p| !Arc::ptr_eq(p, d)))
        {
            return fallback("shadow rule maps changed");
        }
        let has_matches = previous.has_matches.clone();
        self.restyle_roots(
            dom,
            device,
            ResolveOptions {
                style_hidden: true,
                ..options
            },
            previous,
            env,
            has_matches,
            roots,
            Vec::new(),
            Default::default(),
            Default::default(),
        )
    }

    /// The checks and rule maps of an incremental restyle.
    fn incremental_env(
        &mut self,
        dom: &Dom,
        document: NodeId,
        device: &Device,
        options: &ResolveOptions<'_>,
        previous: &ComputedStyles,
        allow_rule_changes: bool,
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
        let media = MediaContext::new(*device, scripting);
        let collect_span = trace::span(Category::Style, "Collect rules");
        let data = self.collect(dom, document, &media, quirks);
        drop(collect_span);
        // Rule maps built from other sheets: restyle what the changed rules
        // match (when the change is limited to that).
        let mut rule_changes = None;
        match previous.cascade.as_ref() {
            Some(c) if Arc::ptr_eq(c, &data) => {}
            Some(old) if allow_rule_changes => {
                let others_same = old.sheets.0.len() == data.sheets.0.len()
                    && old
                        .sheets
                        .0
                        .iter()
                        .zip(&data.sheets.0)
                        .all(|(a, b)| Arc::ptr_eq(a, b));
                if old.built_for != data.built_for || !others_same {
                    return fallback("rule maps changed");
                }
                if old.registry != data.registry {
                    return fallback("registered custom properties changed");
                }
                match crate::sheet_diff::changed_selectors(&old.sheets.1, &data.sheets.1) {
                    Ok(changed) => rule_changes = Some((old.clone(), changed)),
                    Err(why) => return fallback(why),
                }
            }
            _ => return fallback("rule maps changed"),
        }
        let shadow_span = trace::span(Category::Style, "Shadow tree rule maps");
        let shadow = self.shadow_cascades(dom, document, &media, quirks);
        drop(shadow_span);
        let mut features = FeatureFlags::of(&data.features);
        // With other rule maps, what the old ones read counts too (what
        // the elements matched before).
        if let Some((old, _)) = &rule_changes {
            features.union(FeatureFlags::of(&old.features));
        }
        let mut has_hosts = std::collections::HashSet::new();
        for (r, d) in shadow.iter() {
            if !d.features.has.is_empty()
                && let Some(h) = dom.shadow_host(*r)
            {
                has_hosts.insert(h);
            }
            features.union(FeatureFlags::of(&d.features));
        }
        let merged = self.merged_features(&data, &shadow);
        Some(IncrementalEnv {
            rule_changes,
            root,
            quirks,
            data,
            shadow,
            merged,
            features,
            has_hosts,
        })
    }

    /// Restyles the subtrees (in the flat tree) of `roots`, starting from
    /// `previous`, and the elements `alone`: their subtrees only where
    /// their values changed (their descendants still match the same).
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
        alone: Vec<NodeId>,
        inline: crate::fxhash::FxHashSet<NodeId>,
        timeline: crate::fxhash::FxHashSet<NodeId>,
    ) -> Option<ComputedStyles> {
        let IncrementalEnv {
            root,
            quirks,
            data,
            shadow,
            merged,
            ..
        } = env;
        let inv = merged.as_ref().map_or(&data.features.inv, |m| &m.inv);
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
        // Inside `display: none` subtrees that a full restyle styles
        // anyway (they hold SVG elements, which `<use>`, paint servers,
        // clip paths and masks can still use): the outermost such subtree
        // is restyled whole for the subtrees restyled whole (insertions
        // and removals there change which elements are styled), and for
        // the elements restyled alone below an ancestor without styles;
        // the others are restyled alone like elsewhere.
        let mut alone = alone;
        // Flat-tree ancestors (`None`: not in the flat tree), one list for
        // the children of an element (siblings often change together).
        let mut ancestors_of = FlatAncestors::new(dom);
        {
            let svg =
                |n: NodeId| dom.element(n).map(|e| &e.namespace) == Some(&Some(Namespace::Svg));
            let hidden = |a: NodeId| {
                previous
                    .element_styles(a)
                    .is_some_and(|s| s.primary.display == Display::None)
            };
            let mut moved_up = Vec::new();
            let mut has_svg: crate::fxhash::FxHashMap<NodeId, bool> = Default::default();
            // By parent: the outermost hidden ancestor of its children, and
            // whether one below it has no styles.
            let mut hidden_above: crate::fxhash::FxHashMap<NodeId, Option<(NodeId, bool)>> =
                Default::default();
            let mut lift = |r: &mut NodeId, whole: bool| -> bool {
                let Some(ancestors) = ancestors_of.of(*r) else {
                    return false;
                };
                let Some(&parent) = ancestors.first() else {
                    return false;
                };
                let found = *hidden_above.entry(parent).or_insert_with(|| {
                    // (Nearest first: the last hidden one is the outermost.)
                    let &top = ancestors.iter().rev().find(|&&a| hidden(a))?;
                    let unstyled_between = ancestors
                        .iter()
                        .take_while(|&&a| a != top)
                        .any(|&a| previous.element_styles(a).is_none());
                    Some((top, unstyled_between))
                });
                let Some((top, unstyled_between)) = found else {
                    return false;
                };
                // (A subtree restyled whole: whatever SVG it held before.)
                if whole
                    || unstyled_between
                        && *has_svg
                            .entry(top)
                            .or_insert_with(|| dom.descendants(top).any(svg))
                {
                    moved_up.push(top);
                    *r = top;
                    return true;
                }
                false
            };
            for r in &mut roots {
                lift(r, true);
            }
            alone.retain_mut(|r| !lift(r, false));
            roots.extend(moved_up);
        }
        // Restyled with their whole subtrees, or alone (unless also the
        // former).
        let full: crate::fxhash::FxHashSet<NodeId> = roots.iter().copied().collect();
        let alone: crate::fxhash::FxHashSet<NodeId> =
            alone.into_iter().filter(|n| !full.contains(n)).collect();
        roots.extend(alone.iter().copied());
        if full.contains(&root) {
            return fallback("the root element changed");
        }
        // Flat-tree ancestors (`None`: not in the flat tree).
        let mut set: crate::fxhash::FxHashSet<NodeId> = Default::default();
        roots.retain(|&r| set.insert(r));
        let mut ancestry: Vec<(NodeId, Option<Rc<[NodeId]>>)> =
            roots.iter().map(|&r| (r, ancestors_of.of(r))).collect();
        // The ancestors of every root: a pass that restyles an element
        // alone never stops above another root.
        let mut above: crate::fxhash::FxHashSet<NodeId> = Default::default();
        if !alone.is_empty() {
            for (_, a) in &ancestry {
                for &x in a.iter().flat_map(|a| a.iter()) {
                    if !above.insert(x) {
                        break;
                    }
                }
            }
        }
        let prune = Prune {
            full: &full,
            alone: &alone,
            above: &above,
            inline: &inline,
            timeline: &timeline,
        };
        // Outermost roots only.
        let mut below_root: crate::fxhash::FxHashMap<NodeId, bool> = Default::default();
        ancestry.retain(|(_, a)| {
            let Some((a, &parent)) = a.as_ref().and_then(|a| Some((a, a.first()?))) else {
                return true;
            };
            !*below_root
                .entry(parent)
                .or_insert_with(|| a.iter().any(|x| set.contains(x)))
        });

        let mctx = MatchingContext::new(dom, quirks, options.state);
        let mut out = previous.clone();
        out.cascade = Some(data.clone());
        out.has_matches = has_matches;
        out.shadow = shadow.clone();
        let root_style = out.element_styles(root)?.primary.clone();
        // (Unzoomed: lengths are multiplied by each element's zoom.)
        let rz = root_style.effective_zoom;
        let root_font = root_style.font.size;
        let ctx_root = (
            root_font / rz,
            root_style.line_height_px(root_font * 1.2) / rz,
        );
        let mut resolver = Resolver {
            highlight_kind: None,
            stylist: self,
            shadow: &shadow,
            data: &data,
            inv,
            mctx: &mctx,
            device,
            filter: AncestorFilter::new(),
            share: Default::default(),
            geometry_patched: Default::default(),
            candidates: Vec::new(),
            keys: (None, ElementKeys::default()),
            timeline: options.timeline,
            container_sizes: options.container_sizes,
            previous: Some(previous),
            containers: Vec::new(),
            matched_primary: Default::default(),
            block_keys: Vec::new(),
            pseudo_share: Default::default(),
            no_blocks: Arc::from([]),
            last_matched: None,
            // (With other rule maps too: the elements that match changed
            // rules now are restyled whole, those that matched them before
            // and no longer do had DOM changes that invalidate them.)
            reuse_matched: previous.cascade.is_some(),
            custom_readers: Default::default(),
            content_givers: Default::default(),
            sharing: (!options.no_style_sharing && !options.reference).then(StyleSharing::default),
            inline_blocks: !options.no_style_sharing && !options.reference,
            reference: options.reference,
            small_pass: roots.len() < SMALL_PASS,
            inline_patch: inline_patch_enabled(),
            share_parent: None,
            known_revalidation: None,
            cascade_scratch: Default::default(),
            blocks_buf: Vec::new(),
            style_hidden: options.style_hidden,
        };
        let remove_subtree = |out: &mut ComputedStyles, r: NodeId| {
            if dom.has_shadow_roots() {
                for d in dom.shadow_including_descendants(r) {
                    out.remove(d);
                }
                // (And the light-DOM children assigned to its slots.)
                remove_flat_descendants(dom, out, r);
            } else {
                for d in dom.descendants(r) {
                    out.remove(d);
                }
                out.remove(r);
            }
        };
        // Check every root before changing anything.
        let mut work: Vec<(NodeId, Rc<[NodeId]>)> = Vec::new();
        // (The parent whose ancestors were all found styled and shown.)
        let mut shown_parent: Option<NodeId> = None;
        for (r, ancestors) in ancestry {
            let Some(ancestors) = ancestors else {
                // Not in the flat tree (an unassigned light-DOM child): no
                // styles.
                remove_subtree(&mut out, r);
                continue;
            };
            // Ancestors inside a `display: none` subtree have no styles:
            // only a missing style above every hidden ancestor is unexpected.
            let parent = ancestors.first().copied();
            if parent.is_some() && parent == shown_parent {
                work.push((r, ancestors));
                continue;
            }
            let mut hidden = false;
            let mut missing = false;
            for &a in ancestors.iter() {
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
                if styled_anyway && !missing {
                    work.push((r, ancestors));
                    continue;
                }
                if svg(r) || dom.descendants(r).any(svg) || styled_anyway {
                    return fallback("SVG in a hidden subtree");
                }
                remove_subtree(&mut out, r);
                continue;
            }
            shown_parent = parent;
            work.push((r, ancestors));
        }
        if let Some(t) = options.timeline {
            t.borrow_mut().begin_resolve();
        }
        let span = MatchSpan::start("Match and cascade (restyled subtrees)");
        let subtrees = work.len();
        // (The size containers around a subtree, outermost first: the same
        // for the next one if it has the same parent.)
        let mut containers: Option<(Option<NodeId>, usize)> = None;
        for (r, ancestors) in work {
            let parent = ancestors.first().copied();
            match containers {
                Some((p, count)) if p == parent => resolver.containers.truncate(count),
                _ => {
                    resolver.containers.clear();
                    for &a in ancestors.iter().rev() {
                        if let Some(s) = out.element_styles(a) {
                            let style = s.primary.clone();
                            resolver.enter_container(a, &style);
                        }
                    }
                    containers = Some((parent, resolver.containers.len()));
                }
            }
            resolver.restyle_subtree(r, &ancestors, &mut out, ctx_root, &prune);
        }
        let mut span = span;
        if span.0.is_recording() {
            span.0.arg("subtrees", subtrees);
        }
        span.end(resolver.share.len());
        trace_has_work(&mctx, "restyled subtrees");
        out.distinct_styles = out.distinct_styles.max(resolver.share.len());
        // New rule maps: the tokens of the elements not restyled were
        // computed with other features.
        if out.sig_stamp != inv.stamp {
            let _span = trace::span(Category::Style, "Tokens recomputed");
            let mut retoken = |n: NodeId| {
                if let Some(e) = dom.element(n)
                    && out.element_styles(n).is_some()
                {
                    out.set_tokens(n, inv.tokens(e));
                }
            };
            if dom.has_shadow_roots() {
                dom.shadow_including_descendants(root)
                    .into_iter()
                    .for_each(&mut retoken);
            } else {
                dom.descendants(root).for_each(&mut retoken);
            }
            out.sig_stamp = inv.stamp;
        }
        if let Some(t) = options.timeline {
            // Elements outside the restyled subtrees keep their animations.
            // (Those it kept last time are still connected while no node
            // was removed since.)
            let mut t = t.borrow_mut();
            let removed = t.connected_at().is_none_or(|v| {
                dom.changes_since(v).is_none_or(|changes| {
                    changes
                        .iter()
                        .any(|(_, c)| matches!(c, DomChange::Removed { .. }))
                })
            });
            let connected = ConnectedNodes::new(dom);
            t.end_partial_resolve(&|n: NodeId| {
                out.element_styles(n).is_some()
                    && (!removed || (dom.contains(n) && connected.is_connected(n)))
            });
            t.set_connected_at(Some(dom.version()));
        }
        Some(out)
    }
}

/// An element being restyled by [`Resolver::restyle_subtree`]: its style,
/// custom properties, children to visit, and how they are visited.
type RestyleFrame = (
    NodeId,
    Arc<ComputedValues>,
    Arc<CustomProperties>,
    Kids,
    Visit,
);

/// How [`Resolver::restyle_subtree`] visits an element.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Visit {
    /// Restyled with its subtree.
    Whole,
    /// Restyled; its children too if its values changed.
    Alone,
    /// Restyled, its parent's values changed (from the blocks it matched
    /// before when possible); its children too if its values changed.
    Inherit,
    /// Like `Inherit`, but only its parent's custom properties changed:
    /// kept as it was when nothing it matched reads them (`var()`), with
    /// the new custom properties.
    CustomOnly,
    /// Kept (its parent kept its values): only roots below it and their
    /// ancestors are visited.
    Through,
}

/// The roots of an incremental restyle, for [`Resolver::restyle_subtree`].
struct Prune<'a> {
    /// Restyled with their whole subtrees.
    full: &'a crate::fxhash::FxHashSet<NodeId>,
    /// Restyled alone (and their descendants where values changed).
    alone: &'a crate::fxhash::FxHashSet<NodeId>,
    /// The ancestors of all roots.
    above: &'a crate::fxhash::FxHashSet<NodeId>,
    /// Elements restyled alone whose only change was their `style`
    /// attribute, which no selector reads: styled from the blocks they
    /// matched before with the attribute's new blocks.
    inline: &'a crate::fxhash::FxHashSet<NodeId>,
    /// Elements restyled alone because the timeline asked, and for
    /// nothing else: styled from the blocks they matched before.
    timeline: &'a crate::fxhash::FxHashSet<NodeId>,
}

/// The flags of [`SelectorFeatures`] (of several rule maps together).
#[derive(Debug, Default, Clone, Copy)]
struct FeatureFlags {
    siblings: bool,
    sibling_combinators: bool,
    nth_of: bool,
    empty: bool,
    dir: bool,
    validity: bool,
}

impl FeatureFlags {
    fn of(f: &SelectorFeatures) -> FeatureFlags {
        FeatureFlags {
            siblings: f.siblings,
            sibling_combinators: f.sibling_combinators,
            nth_of: f.nth_of,
            empty: f.empty,
            dir: f.dir,
            validity: f.validity,
        }
    }

    fn union(&mut self, o: FeatureFlags) {
        self.siblings |= o.siblings;
        self.sibling_combinators |= o.sibling_combinators;
        self.nth_of |= o.nth_of;
        self.empty |= o.empty;
        self.dir |= o.dir;
        self.validity |= o.validity;
    }
}

/// What [`Stylist::incremental_env`] found.
struct IncrementalEnv {
    /// The rule maps of `previous` and the selectors of the rules that
    /// changed since, when they differ from `data`.
    rule_changes: Option<(Arc<CascadeData>, crate::sheet_diff::RuleChanges)>,
    root: NodeId,
    quirks: bool,
    data: Arc<CascadeData>,
    shadow: Arc<ShadowCascades>,
    /// The invalidation features of `data` and `shadow` together (`None`
    /// without shadow trees).
    merged: Option<Arc<MergedFeatures>>,
    /// The document's and the shadow trees' selector features together
    /// (`:has()`: see `has_hosts`).
    features: FeatureFlags,
    /// Hosts whose shadow tree has `:has()` rules: any change inside them
    /// (shadow tree or light DOM) restyles the whole host.
    has_hosts: std::collections::HashSet<NodeId>,
}

/// Applies invalidation `i` of a change of element `n` (see
/// [`crate::invalidation`]): the elements it reaches are restyled alone
/// (pushed to `alone`), or with their subtrees (`roots`) where it says
/// so (in the element's own tree; shadow tree references reach its
/// flat-tree subtree).
fn invalidate(
    dom: &Dom,
    previous: &ComputedStyles,
    n: NodeId,
    i: &Invalidation,
    roots: &mut Vec<NodeId>,
    alone: &mut Vec<NodeId>,
) {
    // Shadow tree references (see `crate::invalidation::SHADOW_SELF`).
    if i.shadow & crate::invalidation::SHADOW_SELF != 0 {
        alone.push(n);
    }
    if i.shadow & crate::invalidation::SHADOW_CONTEXT != 0
        || (i.shadow & crate::invalidation::SHADOW_HOST != 0 && dom.shadow_root(n).is_some())
    {
        roots.push(n);
    }
    if i.descendants.whole {
        roots.push(n);
    } else {
        if !i.descendants.is_empty() {
            invalidate_descendants(dom, previous, n, &i.descendants, roots, alone);
        }
        if !i.children.is_empty() {
            invalidate_children(dom, previous, n, &i.children, roots, alone);
        }
    }
    // (Siblings under a shadow root too.)
    let parent = dom
        .parent(n)
        .filter(|&p| dom.element(p).is_some() || dom.is_shadow_root(p));
    if i.nth_of {
        // The positions its siblings count may change.
        if let Some(p) = parent {
            roots.extend(dom.element_children(p));
        }
        return;
    }
    if let Some(nth) = &i.nth
        && let Some(p) = parent
    {
        // The positions the siblings that may match the `:nth-*(of S)`
        // compound count may change.
        for s in dom.element_children(p) {
            let Some(e) = dom.element(s) else { continue };
            if nth.siblings.may_match(e) {
                if nth.subjects {
                    alone.push(s);
                }
                invalidate(dom, previous, s, &nth.then, roots, alone);
            }
        }
    }
    invalidate_siblings(dom, previous, next_element_sibling(dom, n), i, roots, alone);
}

/// Applies the sibling part of invalidation `i` from element `first` on
/// (the element right after the one that changed, came or went).
fn invalidate_siblings(
    dom: &Dom,
    previous: &ComputedStyles,
    first: Option<NodeId>,
    i: &Invalidation,
    roots: &mut Vec<NodeId>,
    alone: &mut Vec<NodeId>,
) {
    let reach_siblings = if i.siblings.is_empty() {
        0
    } else {
        i.sibling_reach
    };
    let reach_descendants = if i.sibling_descendants.is_empty() {
        0
    } else {
        i.sibling_descendants_reach
    };
    let reach = reach_siblings.max(reach_descendants);
    let mut next = first;
    let mut distance = 0u32;
    while distance < reach {
        let Some(s) = next else {
            break;
        };
        next = next_element_sibling(dom, s);
        distance += 1;
        let Some(e) = dom.element(s) else { break };
        let parent = dom.parent(s).and_then(|p| dom.element(p));
        if distance <= reach_siblings && i.siblings.may_match_in(e, parent) {
            alone.push(s);
        }
        if distance <= reach_descendants {
            if i.sibling_descendants.whole {
                roots.push(s);
            } else {
                invalidate_descendants(dom, previous, s, &i.sibling_descendants, roots, alone);
            }
        }
    }
}

/// Pushes to `alone` the element children of `n` that may have one of
/// the features of `set` (all of `n` when it is not rendered: see
/// [`invalidate_descendants`]).
fn invalidate_children(
    dom: &Dom,
    previous: &ComputedStyles,
    n: NodeId,
    set: &FeatureSet,
    roots: &mut Vec<NodeId>,
    alone: &mut Vec<NodeId>,
) {
    // (Not `n`'s current features: the change may be of them, and `n`'s
    // own invalidation is the one applied.)
    let parent = None;
    let reached = dom
        .element_children(n)
        .filter(|&c| dom.element(c).is_some_and(|e| set.may_match_in(e, parent)));
    match previous.element_styles(n) {
        None => {}
        Some(s) if s.primary.display == Display::None => {
            if dom
                .element_children(n)
                .any(|c| dom.element(c).is_some_and(|e| set.may_match_in(e, parent)))
            {
                roots.push(n);
            }
        }
        Some(_) => alone.extend(reached),
    }
}

/// Forgets the styles of the flat-tree descendants of `n`: the elements
/// assigned to the slots of a subtree that is no longer rendered are
/// outside it in the DOM.
fn remove_flat_descendants(dom: &Dom, out: &mut ComputedStyles, n: NodeId) {
    let mut stack = vec![n];
    while let Some(x) = stack.pop() {
        let mut kids = Kids::of(dom, x);
        while let Some(c) = kids.next(dom) {
            if dom.element(c).is_some() {
                out.remove(c);
                stack.push(c);
            }
        }
    }
}

/// The element after `n` among its siblings.
fn next_element_sibling(dom: &Dom, n: NodeId) -> Option<NodeId> {
    let mut at = dom.next_sibling(n);
    while let Some(s) = at {
        if dom.element(s).is_some() {
            return Some(s);
        }
        at = dom.next_sibling(s);
    }
    None
}

/// Pushes to `alone` the rendered descendants of `n` (not `n`) that may
/// have one of the features of `set`. Unrendered subtrees (`display:
/// none`) are restyled whole from their root when something in them may
/// (they can hold styled SVG elements, which a restyle of an element
/// alone inside them would not reach).
fn invalidate_descendants(
    dom: &Dom,
    previous: &ComputedStyles,
    n: NodeId,
    set: &FeatureSet,
    roots: &mut Vec<NodeId>,
    alone: &mut Vec<NodeId>,
) {
    // The parent of a descendant for subjects filtered by their parent's
    // features; not `n`'s (the change may be of them, and `n`'s own
    // invalidation is the one applied).
    let parent_of = |d: NodeId| {
        dom.parent(d)
            .filter(|&p| p != n)
            .and_then(|p| dom.element(p))
    };
    let reached = |r: NodeId| {
        dom.descendants(r).any(|d| {
            dom.element(d)
                .is_some_and(|e| set.may_match_in(e, parent_of(d)))
        })
    };
    match previous.element_styles(n) {
        None => return,
        Some(s) if s.primary.display == Display::None => {
            if reached(n) {
                roots.push(n);
            }
            return;
        }
        Some(_) => {}
    }
    let mut at = dom.first_child(n);
    while let Some(c) = at {
        let mut descend = false;
        if let Some(e) = dom.element(c) {
            match previous.element_styles(c) {
                // Not rendered (nor anything below).
                None => {}
                Some(s) if s.primary.display == Display::None => {
                    if set.may_match_in(e, parent_of(c)) || reached(c) {
                        roots.push(c);
                    }
                }
                Some(_) => {
                    if set.may_match_in(e, parent_of(c)) {
                        alone.push(c);
                    }
                    descend = true;
                }
            }
        }
        // The next node in tree order inside `n`.
        at = descend.then(|| dom.first_child(c)).flatten().or_else(|| {
            let mut x = c;
            loop {
                if let Some(s) = dom.next_sibling(x) {
                    return Some(s);
                }
                x = dom.parent(x)?;
                if x == n {
                    return None;
                }
            }
        });
    }
}

/// [`Dom::is_connected`] of many nodes, each ancestor looked at once (the
/// nodes of one tree share most of their ancestors).
struct ConnectedNodes<'d> {
    dom: &'d Dom,
    known: std::cell::RefCell<(crate::fxhash::FxHashMap<NodeId, bool>, Vec<NodeId>)>,
}

impl<'d> ConnectedNodes<'d> {
    fn new(dom: &'d Dom) -> Self {
        ConnectedNodes {
            dom,
            known: Default::default(),
        }
    }

    fn is_connected(&self, n: NodeId) -> bool {
        let mut known = self.known.borrow_mut();
        let (known, path) = &mut *known;
        path.clear();
        let mut cur = n;
        let connected = loop {
            if let Some(&k) = known.get(&cur) {
                break k;
            }
            path.push(cur);
            match self.dom.parent_or_host(cur) {
                Some(p) => cur = p,
                None => break self.dom.node_type(cur) == rustomium_dom::NodeType::Document,
            }
        };
        for &p in path.iter() {
            known.insert(p, connected);
        }
        connected
    }
}

/// [`flat_ancestors`] of many nodes, computed once for the children of a
/// node.
struct FlatAncestors<'d> {
    dom: &'d Dom,
    by_parent: crate::fxhash::FxHashMap<NodeId, Option<Rc<[NodeId]>>>,
}

impl<'d> FlatAncestors<'d> {
    fn new(dom: &'d Dom) -> Self {
        FlatAncestors {
            dom,
            by_parent: Default::default(),
        }
    }

    fn of(&mut self, n: NodeId) -> Option<Rc<[NodeId]>> {
        let dom = self.dom;
        match dom.flat_tree_parent(n) {
            Some(p) => self
                .by_parent
                .entry(p)
                .or_insert_with(|| flat_ancestors(dom, n).map(Rc::from))
                .clone(),
            None => flat_ancestors(dom, n).map(Rc::from),
        }
    }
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

/// The cascade key of the `style` attribute's normal declarations.
/// The declarations of a `@position-try` rule: above every normal author
/// declaration, below `!important` ones (CSS Anchor Positioning 1 §5.1).
const POSITION_TRY_KEY: CascadeKey = CascadeKey {
    level: 2,
    context: 255,
    attached: true,
    layer: u32::MAX,
    specificity: u32::MAX,
    proximity: 0,
    order: u32::MAX,
};

/// The cascade key of presentational hints (author level, below all
/// author rules).
const HINTS_KEY: CascadeKey = CascadeKey {
    level: 2,
    context: 255,
    attached: false,
    layer: 0,
    specificity: 0,
    proximity: 0,
    order: 0,
};

const STYLE_ATTRIBUTE: CascadeKey = CascadeKey {
    level: 2,
    context: 255,
    attached: true,
    layer: u32::MAX,
    specificity: 0,
    proximity: 0,
    order: u32::MAX,
};

/// The cascade key of the `style` attribute's important declarations.
const STYLE_ATTRIBUTE_IMPORTANT: CascadeKey = CascadeKey {
    level: 3,
    context: 0,
    attached: true,
    layer: u32::MAX,
    specificity: 0,
    proximity: 0,
    order: u32::MAX,
};

/// Matched blocks by address, importance and priority.
type BlockKeys = Vec<(usize, bool, CascadeKey)>;

/// Sharing key: parent style, container, root flag, custom properties and
/// matched blocks (the address of their list interned in
/// `Resolver::matched_primary`, which keeps it alive while the key is used).
type ShareKey = (usize, usize, bool, usize, usize);

/// The presentational hints of SVG elements with this name, flags
/// (outermost, document root) and mapped attributes (see
/// [`crate::svg::hint_inputs`]).
#[derive(Debug)]
struct SvgHints {
    name: Box<str>,
    flags: (bool, bool),
    attributes: Box<[(Box<str>, Box<str>)]>,
    block: Option<Arc<DeclarationBlock>>,
}

/// Computed values of earlier resolves, by what determines them: the
/// blocks an element matched (their addresses, importance and cascade
/// keys) and the inputs of [`compute`] other than the element (its parent's
/// values and custom properties by identity, root, root font, size
/// container, the parent box's display, the device). The style sharing
/// cache of a resolve finds elements styled alike in that resolve; this
/// finds them across resolves: an element restyled with what it had
/// before (a class toggled back, a state that comes and goes, invalidation
/// that reached it without changing it) gets its earlier values, the same
/// allocation, and so do its descendants (their parent is the same).
#[derive(Debug, Default)]
struct CascadeMemo {
    lists: crate::fxhash::FxHashMap<BlockKeys, MemoList>,
    /// Entries of all lists.
    entries: usize,
}

impl CascadeMemo {
    /// Most entries kept (then all are dropped, at the next resolve).
    const MAX_ENTRIES: usize = 8192;
    /// Most entries kept per block list (the oldest goes first).
    const MAX_PER_LIST: usize = 4;

    fn clear(&mut self) {
        self.lists.clear();
        self.entries = 0;
    }

    fn get(
        &self,
        blocks: &[(usize, bool, CascadeKey)],
        inputs: &ComputeInputs<'_>,
    ) -> Option<(Arc<ComputedValues>, Arc<CustomProperties>)> {
        let list = self.lists.get(blocks)?;
        list.entries
            .iter()
            .rev()
            .find(|e| e.matches(inputs))
            .map(|e| (e.values.clone(), e.custom.clone()))
    }

    fn insert(
        &mut self,
        blocks: &[(usize, bool, CascadeKey)],
        list: &Arc<[OwnedBlock]>,
        parent: &Arc<ComputedValues>,
        inputs: &ComputeInputs<'_>,
        values: &(Arc<ComputedValues>, Arc<CustomProperties>),
    ) {
        // (Not values that took an attribute of the element.)
        if matches!(&values.0.content, Content::Items(items)
            if items.iter().any(|i| matches!(i, ContentItem::Attr(_))))
        {
            return;
        }
        let entry = MemoEntry {
            parent: parent.clone(),
            parent_custom: inputs.parent_custom.clone(),
            is_root: inputs.is_root,
            root: (inputs.root_font_size, inputs.root_line_height),
            container: inputs.container,
            parent_display: inputs.parent_display,
            device: *inputs.device,
            values: values.0.clone(),
            custom: values.1.clone(),
        };
        let list = match self.lists.get_mut(blocks) {
            Some(l) => l,
            None => self
                .lists
                .entry(blocks.to_vec())
                .or_insert_with(|| MemoList {
                    _blocks: list.clone(),
                    entries: Vec::new(),
                }),
        };
        if list.entries.len() >= Self::MAX_PER_LIST {
            list.entries.remove(0);
            self.entries -= 1;
        }
        list.entries.push(entry);
        self.entries += 1;
    }
}

/// The values computed from one block list (which the list keeps alive,
/// and with it the addresses of the key).
#[derive(Debug)]
struct MemoList {
    _blocks: Arc<[OwnedBlock]>,
    entries: Vec<MemoEntry>,
}

/// Values computed from a block list with these inputs (the parent's
/// values and custom properties are kept: compared by identity).
#[derive(Debug)]
struct MemoEntry {
    parent: Arc<ComputedValues>,
    parent_custom: Arc<CustomProperties>,
    is_root: bool,
    root: (f32, f32),
    container: (Option<f32>, Option<f32>),
    parent_display: Option<Display>,
    device: Device,
    values: Arc<ComputedValues>,
    custom: Arc<CustomProperties>,
}

impl MemoEntry {
    fn matches(&self, i: &ComputeInputs<'_>) -> bool {
        std::ptr::eq(Arc::as_ptr(&self.parent), i.parent)
            && Arc::ptr_eq(&self.parent_custom, i.parent_custom)
            && self.is_root == i.is_root
            && self.root == (i.root_font_size, i.root_line_height)
            && self.container == i.container
            && self.parent_display == i.parent_display
            && self.device == *i.device
    }
}

/// Pseudo-element style sharing key: the element's primary style and custom
/// properties, the pseudo-element (its slot in [`MatchedBlocks::pseudo`]),
/// the blocks it matched (their list's address) and the size container.
type PseudoShareKey = (usize, usize, usize, usize, usize);

/// A pseudo-element style computed for a [`PseudoShareKey`], with what
/// keeps the key's addresses from being reused.
struct PseudoShared {
    _pinned: (
        Arc<ComputedValues>,
        Arc<CustomProperties>,
        Arc<[OwnedBlock]>,
    ),
    values: Arc<ComputedValues>,
}

/// A declaration block an element matched, kept with its styles.
#[derive(Debug, Clone)]
struct OwnedBlock {
    key: CascadeKey,
    block: Arc<DeclarationBlock>,
    important: bool,
}

impl OwnedBlock {
    fn of(b: &ApplicableBlock<'_>) -> OwnedBlock {
        OwnedBlock {
            key: b.key,
            block: b.block.clone(),
            important: b.important,
        }
    }

    fn applicable(&self) -> ApplicableBlock<'_> {
        ApplicableBlock {
            key: self.key,
            block: &self.block,
            important: self.important,
        }
    }
}

/// What an element matched when it was styled (sorted by priority): an
/// element whose selectors match as before but whose inherited values
/// changed is recomputed from them, without matching its selectors again.
#[derive(Debug)]
struct MatchedBlocks {
    /// Rules, presentational hints and the style attribute (not the
    /// keyframes of ended animations, added each time).
    primary: Arc<[OwnedBlock]>,
    /// `::before`, `::after`, `::marker`, `::selection`, `::backdrop`
    /// (`None`: not collected).
    pseudo: [Option<Arc<[OwnedBlock]>>; 5],
    /// For an element with a `style` attribute: what the cascade gave it,
    /// for a later change of the attribute alone (see [`InlineBase`]).
    base: Option<Arc<InlineBase>>,
}

/// The cascade's values for an element with a `style` attribute (before
/// animations), and the inputs it computed them with. When the attribute
/// alone changes later, in declarations of [`crate::cascade::patchable`]
/// longhands only, and the inputs are the same, only those longhands are
/// computed again ([`crate::cascade::patch`]).
#[derive(Debug)]
struct InlineBase {
    element: NodeId,
    values: Arc<ComputedValues>,
    custom: Arc<CustomProperties>,
    parent: Arc<ComputedValues>,
    parent_custom: Arc<CustomProperties>,
    is_root: bool,
    parent_display: Option<Display>,
    root: (f32, f32),
    device: Device,
    container: (Option<f32>, Option<f32>),
}

impl InlineBase {
    /// Whether these values were computed for `element` with these inputs.
    fn applies(&self, element: NodeId, inputs: &ComputeInputs<'_>) -> bool {
        self.element == element
            && std::ptr::eq(&*self.parent, inputs.parent)
            && Arc::ptr_eq(&self.parent_custom, inputs.parent_custom)
            && self.is_root == inputs.is_root
            && self.parent_display == inputs.parent_display
            && self.root.0.to_bits() == inputs.root_font_size.to_bits()
            && self.root.1.to_bits() == inputs.root_line_height.to_bits()
            && self.device == *inputs.device
            && self.container == inputs.container
    }
}

/// Whether the cascade's values may be patched after changes of `style`
/// attributes alone (`RUSTOMIUM_INLINE_PATCH=0` turns it off).
fn inline_patch_enabled() -> bool {
    static ON: std::sync::LazyLock<bool> = std::sync::LazyLock::new(|| {
        std::env::var("RUSTOMIUM_INLINE_PATCH").map_or(true, |v| v.trim() != "0")
    });
    *ON
}

/// `RUSTOMIUM_ANCESTOR_MEMO=0` turns the matcher's ancestor memo off (see
/// [`MatchingContext::matches_memo`]; for bisecting).
fn ancestor_memo_enabled() -> bool {
    static ON: std::sync::LazyLock<bool> = std::sync::LazyLock::new(|| {
        std::env::var("RUSTOMIUM_ANCESTOR_MEMO").map_or(true, |v| v.trim() != "0")
    });
    *ON
}

/// Whether patched values are checked against the cascade
/// (`RUSTOMIUM_VERIFY_STYLE`; always in tests).
fn inline_patch_checked() -> bool {
    static ON: std::sync::LazyLock<bool> =
        std::sync::LazyLock::new(|| std::env::var_os("RUSTOMIUM_VERIFY_STYLE").is_some());
    cfg!(test) || *ON
}

/// The longhands whose declarations differ between the `style`
/// attribute blocks `old` and `new` (the last declaration of each
/// importance counts), when all are [`crate::cascade::patchable`] and no
/// custom property differs; `None` otherwise.
pub(crate) fn inline_changes(
    old: Option<&DeclarationBlock>,
    new: Option<&DeclarationBlock>,
) -> Option<Vec<LonghandId>> {
    use crate::properties::{Declaration, DeclaredValue, PropertyDeclaration};
    let empty = DeclarationBlock::default();
    let old = old.unwrap_or(&empty);
    let new = new.unwrap_or(&empty);
    // The same declarations in the same order with other values (a CSSOM
    // write of properties it has): adds the differing longhands to
    // `changed`. `Some(false)`: not the same declarations.
    fn same_shape<'a>(
        old: impl Iterator<Item = &'a Declaration>,
        new: impl Iterator<Item = &'a Declaration>,
        changed: &mut Vec<LonghandId>,
    ) -> Option<bool> {
        for (a, b) in old.zip(new) {
            match (&a.decl, &b.decl) {
                (PropertyDeclaration::Longhand(i, v), PropertyDeclaration::Longhand(j, w))
                    if i == j && a.important == b.important =>
                {
                    if v != w {
                        if !crate::cascade::patchable(*i) {
                            return None;
                        }
                        if !changed.contains(i) {
                            changed.push(*i);
                        }
                    }
                }
                (PropertyDeclaration::Custom(..), PropertyDeclaration::Custom(..)) if a == b => {}
                _ => return Some(false),
            }
        }
        Some(true)
    }
    // Blocks of the declarations' own parses (the CSSOM's): a list both
    // share changed nothing.
    if let (Some(a), Some(b)) = (old.parts(), new.parts())
        && a.len() == b.len()
    {
        let mut changed = Vec::new();
        let mut same = true;
        for (p, q) in a.iter().zip(b) {
            if Arc::ptr_eq(p, q) {
                continue;
            }
            if p.len() != q.len() || !same_shape(p.iter(), q.iter(), &mut changed)? {
                same = false;
                break;
            }
        }
        if same {
            return Some(changed);
        }
    }
    if old.len() == new.len() {
        let mut changed = Vec::new();
        if same_shape(old.iter(), new.iter(), &mut changed)? {
            return Some(changed);
        }
    }
    // The winning declarations of `id` (normal, important) in a block.
    fn winners(block: &DeclarationBlock, id: LonghandId) -> [Option<&DeclaredValue>; 2] {
        let mut out = [None, None];
        for d in block.iter() {
            if let PropertyDeclaration::Longhand(i, v) = &d.decl
                && *i == id
            {
                out[usize::from(d.important)] = Some(v);
            }
        }
        out
    }
    fn custom_winners<'a>(
        block: &'a DeclarationBlock,
        name: &str,
    ) -> [Option<&'a crate::properties::CustomValue>; 2] {
        let mut out = [None, None];
        for d in block.iter() {
            if let PropertyDeclaration::Custom(n, v) = &d.decl
                && &**n == name
            {
                out[usize::from(d.important)] = Some(v);
            }
        }
        out
    }
    // (A bit per longhand.)
    let mut seen = [0u64; LonghandId::COUNT.div_ceil(64)];
    let mut changed = Vec::new();
    for d in old.iter().chain(new.iter()) {
        match &d.decl {
            PropertyDeclaration::Longhand(id, _) => {
                let (word, bit) = (*id as usize / 64, 1u64 << (*id as usize % 64));
                if seen[word] & bit != 0 {
                    continue;
                }
                seen[word] |= bit;
                if winners(old, *id) != winners(new, *id) {
                    if !crate::cascade::patchable(*id) {
                        return None;
                    }
                    changed.push(*id);
                }
            }
            PropertyDeclaration::Custom(name, _) => {
                if custom_winners(old, name) != custom_winners(new, name) {
                    return None;
                }
            }
        }
    }
    Some(changed)
}

/// Compares values patched by [`crate::cascade::patch`] with what the
/// cascade gives (a debugging aid: `RUSTOMIUM_VERIFY_STYLE`, tests).
fn check_patch(
    dom: &Dom,
    element: NodeId,
    patched: &ComputedValues,
    blocks: &[ApplicableBlock<'_>],
    inputs: &ComputeInputs<'_>,
) {
    let (full, _) = compute(blocks, inputs);
    if *patched == full {
        return;
    }
    let (diff, more) = crate::verify::value_differences(patched, &full);
    if diff.is_empty() && more == 0 {
        // (Equal but for NaN.)
        return;
    }
    let what = diff
        .iter()
        .map(|d| {
            format!(
                "{}: patched {} vs cascade {}",
                d.property, d.incremental, d.full
            )
        })
        .collect::<Vec<_>>()
        .join("; ");
    let line = format!(
        "{}: inline style patch: {what} (+{more} more)",
        crate::verify::element_path(dom, element)
    );
    if cfg!(test) {
        panic!("{line}");
    }
    eprintln!("rustomium-verify: {line}");
}

/// What a shared style with SVG geometry applied depends on: the style
/// before, the geometry block, the parent style, the container units, the
/// root's font size and line height, and whether the element is the root.
type GeometryKey = (usize, usize, usize, [u32; 2], [u32; 2], bool);

/// The style before, the geometry block and the result.
type GeometryPatched = (
    Arc<ComputedValues>,
    Arc<DeclarationBlock>,
    Arc<ComputedValues>,
);

struct Resolver<'a, 'd> {
    stylist: &'a mut Stylist,
    /// While matching a highlight pseudo-element (whose rules share a
    /// map): only rules for it.
    highlight_kind: Option<PseudoElement>,
    data: &'a CascadeData,
    /// The features the elements' tokens are computed with.
    inv: &'a InvalidationMap,
    /// Rule maps of the shadow trees, by shadow root.
    shadow: &'a ShadowCascades,
    mctx: &'a MatchingContext<'d>,
    device: &'a Device,
    filter: AncestorFilter,
    share: crate::fxhash::FxHashMap<ShareKey, (Arc<ComputedValues>, Arc<CustomProperties>)>,
    /// Shared styles with SVG geometry applied, by what the result depends
    /// on (the Arcs held so their addresses stay theirs).
    geometry_patched: crate::fxhash::FxHashMap<GeometryKey, GeometryPatched>,
    candidates: Vec<usize>,
    /// The bucket keys of the element last matched (the DOM does not
    /// change during a resolve).
    keys: (Option<NodeId>, ElementKeys),
    timeline: Option<&'a std::cell::RefCell<crate::timeline::Timeline>>,
    container_sizes: Option<&'a HashMap<NodeId, (f32, f32)>>,
    /// The previous styles (see [`ResolveOptions::previous`]).
    previous: Option<&'a ComputedStyles>,
    /// The size containers enclosing the element being styled, outermost
    /// first.
    containers: Vec<crate::container::ContainerInfo>,
    /// The blocks elements and their pseudo-elements matched, interned by
    /// their addresses and keys.
    matched_primary: crate::fxhash::FxHashMap<BlockKeys, Arc<[OwnedBlock]>>,
    /// (Scratch space for an element's [`BlockKeys`].)
    block_keys: BlockKeys,
    /// Pseudo-element styles computed in this resolve (see
    /// [`PseudoShareKey`]).
    pseudo_share: crate::fxhash::FxHashMap<PseudoShareKey, PseudoShared>,
    /// No blocks.
    no_blocks: Arc<[OwnedBlock]>,
    /// What the last [`Resolver::style_element`] matched.
    last_matched: Option<Arc<MatchedBlocks>>,
    /// See [`ResolveOptions::style_hidden`].
    style_hidden: bool,
    /// Whether the blocks elements matched before can be reused (the
    /// previous styles were resolved with the same rule maps, without
    /// shadow trees).
    reuse_matched: bool,
    /// Whether a declaration block reads or sets custom properties, by
    /// its address (see [`Resolver::reads_custom_properties`]).
    custom_readers: crate::fxhash::FxHashMap<usize, bool>,
    /// Whether a declaration block may give a pseudo-element content, by
    /// its address (see [`Resolver::may_give_content`]).
    content_givers: crate::fxhash::FxHashMap<usize, bool>,
    /// The style sharing cache (`None`: no sharing).
    sharing: Option<StyleSharing>,
    /// A reference resolve ([`ResolveOptions::reference`]): every value
    /// computed, no memo of any kind.
    reference: bool,
    /// An incremental pass of few roots: its elements restyled alone do
    /// not look in the style sharing cache (they would share with nothing).
    small_pass: bool,
    /// Whether `style` attributes are taken from the CSSOM's parse when it
    /// is current (see [`crate::inline_style`]).
    inline_blocks: bool,
    /// Whether values are patched after changes of `style` attributes
    /// alone (see [`InlineBase`]).
    inline_patch: bool,
    /// The flat tree parent of the element [`Resolver::style_element`]
    /// styles next (set by the traversals; `None`: not shared).
    share_parent: Option<NodeId>,
    /// The revalidation rules the element being styled matched (sorted;
    /// see [`Resolver::revalidation_matches`]), when known, and whether
    /// only those between siblings.
    known_revalidation: Option<(Vec<(usize, u32)>, bool)>,
    /// The cascade's buffers.
    cascade_scratch: crate::cascade::CascadeScratch,
    /// (The allocation of the blocks an element matched, empty between
    /// elements.)
    blocks_buf: Vec<ApplicableBlock<'static>>,
}

/// Most elements the style sharing cache keeps.
const SHARING_CACHE_SIZE: usize = 32;

/// The style sharing cache of a pass (as Blink's and Servo's): an element
/// takes the blocks a recently styled element matched, without matching
/// its own selectors, when
///
/// - their flat tree parents have the same *sharing identity* (equal for
///   elements styled from each other's blocks, so their ancestors agree
///   pairwise on local names, namespaces, IDs and classes up to a common
///   ancestor; siblings trivially),
/// - they have the same parent style and custom properties, query
///   container, local name, namespace, ID, classes, `style` attribute and
///   presentational hints, and are in the same tree,
/// - and they match the same *revalidation* rules (those depending on
///   anything else: attributes, pseudo-classes, siblings, `:has()`,
///   `@container`; see [`crate::rule_map::needs_revalidation`]).
///
/// The other rules then match both or neither. Shadow hosts, slotted
/// elements, top-layer elements and the root never share.
#[derive(Debug, Default)]
struct StyleSharing {
    /// Recently styled elements, most recent last.
    entries: Vec<ShareEntry>,
    /// The sharing identities of the elements styled in this pass (and
    /// of the ancestors of those that were not, see
    /// [`Resolver::share_ident_of`]).
    idents: crate::fxhash::FxHashMap<NodeId, u64>,
    /// The identities of elements not styled in this pass, by what the
    /// selectors that are not revalidated read of them (see
    /// [`StructuralKey`]).
    structural: crate::fxhash::FxHashMap<StructuralKey, u64>,
    next_ident: u64,
    /// While an element is matched: the revalidation rules it matched
    /// (by map address and rule index).
    recording: Option<Vec<(usize, u32, bool)>>,
}

/// A styled element in the [`StyleSharing`] cache.
#[derive(Debug)]
struct ShareEntry {
    element: NodeId,
    ident: u64,
    parent_ident: u64,
    /// (Held: the pointers are compared.)
    parent_style: Arc<ComputedValues>,
    parent_custom: Arc<CustomProperties>,
    container: usize,
    scope: ShareScope,
    hints: Option<Arc<DeclarationBlock>>,
    /// Its flat tree parent.
    parent: NodeId,
    /// A hash of its local name, classes, ID and `style` attribute.
    sig: u64,
    /// The revalidation rules it matched, sorted (`None` only before it
    /// was styled), and those between siblings.
    reval: Option<Vec<(usize, u32)>>,
    reval_siblings: Option<Vec<(usize, u32)>>,
    /// While it is styled: what [`Resolver::share_lookup`] matched of the
    /// revalidation rules (see [`Resolver::known_revalidation`]).
    known: Option<(Vec<(usize, u32)>, bool)>,
    /// The blocks it matched (`None` only before it was styled).
    matched: Option<Arc<MatchedBlocks>>,
}

/// The shadow trees whose rules an element matches, as the style sharing
/// cache compares them (see [`Resolver::share_lookup`]).
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
struct ShareScope {
    /// The cascade data of its own tree (0: the document; 1: a shadow
    /// tree without rules).
    rules: usize,
    /// The tree of its tree's host (`None` in the document).
    host_tree: Option<Option<NodeId>>,
    /// The cascade data of its own shadow root, as a host (0: not one).
    shadow_rules: usize,
}

/// What the selectors that are not revalidated (see
/// [`crate::rule_map::needs_revalidation`]) read of an element as an
/// ancestor, compared exactly: its parent's identity, its tree's rules,
/// namespace, local name, classes and an ID a selector mentions. Elements
/// with the same key are alike to their descendants' such selectors.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct StructuralKey {
    parent: u64,
    rules: usize,
    namespace: Option<Namespace>,
    local_name: Box<str>,
    class: Option<Box<str>>,
    id: Option<Box<str>>,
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

    /// Whether there is no child left.
    fn is_empty(&self) -> bool {
        match self {
            Kids::Siblings(next) => next.is_none(),
            Kids::List(list, i) => *i >= list.len(),
        }
    }
}

impl<'a> Resolver<'a, '_> {
    fn run(&mut self, root: NodeId, out: &mut ComputedStyles) {
        let dom = self.mctx.dom;
        let initial = Arc::new(ComputedValues::initial());
        let empty_custom: Arc<CustomProperties> = Arc::new(CustomProperties::default());
        let root_styles = self.style_element(
            root,
            &initial,
            &empty_custom,
            true,
            None,
            16.0,
            19.2,
            None,
            false,
        );
        let root_matched = self.last_matched.take();
        // (Unzoomed: lengths are multiplied by each element's zoom.)
        let rz = root_styles.0.primary.effective_zoom;
        let root_font = root_styles.0.primary.font.size;
        let root_lh = root_styles.0.primary.line_height_px(root_font * 1.2);
        let ctx_root = (root_font / rz, root_lh / rz);
        // Iterative DFS over the flat tree: (frame, children to visit).
        let mut stack: Vec<(Frame, Kids)> = Vec::new();
        let style_hidden = self.style_hidden;
        let push = |stack: &mut Vec<(Frame, Kids)>,
                    filter: &mut AncestorFilter,
                    element: NodeId,
                    styles: &ElementStyles,
                    custom: Arc<CustomProperties>| {
            // Subtrees under `display: none` that contain SVG are still
            // styled: SVG elements can be rendered through `<use>`, or used
            // as paint servers, clip paths and masks (hidden icon sprites).
            if styles.primary.display == Display::None
                && !style_hidden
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
        if let Some(m) = root_matched {
            out.set_matched(root, m);
        }
        if let Some(e) = dom.element(root) {
            out.set_tokens(root, self.inv.tokens(e));
        }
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
            let parent_element = frame.element;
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
            self.share_parent = Some(parent_element);
            let (styles, custom) = self.style_element(
                child,
                &parent_style,
                &parent_custom,
                false,
                parent_display,
                ctx_root.0,
                ctx_root.1,
                None,
                false,
            );
            let matched = self.last_matched.take();
            if push(&mut stack, &mut self.filter, child, &styles, custom.clone()) {
                self.enter_container(child, &styles.primary);
            }
            out.insert(child, styles, custom);
            if let Some(m) = matched {
                out.set_matched(child, m);
            }
            if let Some(e) = dom.element(child) {
                out.set_tokens(child, self.inv.tokens(e));
            }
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
        prune: &Prune<'_>,
    ) {
        let dom = self.mctx.dom;
        // No ancestors: `start` is the root element.
        let (parent_style, parent_custom) = match ancestors.first() {
            Some(&parent) => {
                let (Some(parent_styles), Some(parent_custom)) =
                    (out.element_styles(parent), out.custom_of(parent))
                else {
                    return;
                };
                (parent_styles.primary.clone(), parent_custom.clone())
            }
            None => (
                Arc::new(ComputedValues::initial()),
                Arc::new(CustomProperties::default()),
            ),
        };
        let mut ctx_root = ctx_root;
        // (Every push below is popped: checked at the end.)
        #[cfg(debug_assertions)]
        let filter_before = self.filter.counts().to_vec();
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
        // The old styles of a subtree restyled whole go first: elements that
        // are no longer rendered must not keep them. A subtree restyled
        // from an element alone keeps those it does not reach.
        let remove_subtree = |out: &mut ComputedStyles, start: NodeId| {
            if dom.has_shadow_roots() {
                for d in dom.shadow_including_descendants(start) {
                    out.remove(d);
                }
                // (And the light-DOM children assigned to its slots.)
                remove_flat_descendants(dom, out, start);
            } else {
                for d in dom.descendants(start) {
                    out.remove(d);
                }
                out.remove(start);
            }
        };
        let start_mode = if prune.alone.contains(&start) {
            Visit::Alone
        } else {
            remove_subtree(out, start);
            Visit::Whole
        };
        let inv = self.inv;
        // Whether an element with these styles has its children styled.
        let style_hidden = self.style_hidden;
        let descends = |element: NodeId, style: &ComputedValues| {
            style.display != Display::None
                || style_hidden
                || dom
                    .descendants(element)
                    .any(|d| dom.element(d).map(|e| &e.namespace) == Some(&Some(Namespace::Svg)))
        };
        // (element, its style, its custom properties, children to visit,
        // how they are visited).
        let mut stack: Vec<RestyleFrame> = Vec::new();
        let mut pending = Some((start, parent_style, parent_custom, start_mode));
        // The elements restyled alone whose custom properties changed: a
        // child that inherits them unchanged (the same map) changed too,
        // without comparing them (pages with hundreds of variables).
        let mut custom_changed: crate::fxhash::FxHashSet<NodeId> = Default::default();
        loop {
            let parent_id = stack.last().map(|f| f.0);
            let (child, parent_style, parent_custom, mut visit) = match pending.take() {
                Some(p) => p,
                None => {
                    let Some((_, style, custom, kids, visit)) = stack.last_mut() else {
                        break;
                    };
                    let Some(c) = kids.next(dom) else {
                        let (element, ..) = stack.pop().expect("non-empty");
                        displays.pop();
                        // (Pushed when it had children: see below.)
                        if let Some(e) = dom.element(element)
                            && !Kids::of(dom, element).is_empty()
                        {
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
                    (c, style.clone(), custom.clone(), *visit)
                }
            };
            if matches!(visit, Visit::Inherit | Visit::CustomOnly) && prune.alone.contains(&child) {
                visit = Visit::Alone;
            }
            if visit != Visit::Whole && prune.full.contains(&child) {
                // A root whose whole subtree is restyled.
                visit = Visit::Whole;
                remove_subtree(out, child);
            } else if visit == Visit::Through {
                if prune.alone.contains(&child) {
                    visit = Visit::Alone;
                } else if prune.above.contains(&child) {
                    // Kept as it is, on the way to roots below.
                    let (Some(s), Some(c)) = (out.element_styles(child), out.custom_of(child))
                    else {
                        continue;
                    };
                    let (style, custom) = (s.primary.clone(), c.clone());
                    if descends(child, &style) {
                        let kids = Kids::of(dom, child);
                        // (The filter holds the ancestors of the elements
                        // matched: one without children is not pushed.)
                        if let Some(e) = dom.element(child)
                            && !kids.is_empty()
                        {
                            self.filter.push(e);
                        }
                        displays.push(style.display);
                        self.enter_container(child, &style);
                        stack.push((child, style, custom, kids, Visit::Through));
                    }
                    continue;
                } else {
                    continue;
                }
            }
            let parent_display = displays
                .iter()
                .rev()
                .copied()
                .find(|d| *d != Display::Contents)
                .or(Some(parent_style.display));
            // Its selectors match as before: only what it inherits changed.
            // (`@container` conditions too: the sizes are those of the last
            // layout, after which the subtrees of the containers whose sizes
            // changed were restyled; the containers are the same, see below.)
            // Or only its `style` attribute changed, which no selector
            // reads (see `Prune::inline`).
            let new_attr = visit == Visit::Alone && prune.inline.contains(&child);
            let animated_only = visit == Visit::Alone && prune.timeline.contains(&child);
            if animated_only {
                rustomium_base::stats::count("style.incr.timeline_reused");
            }
            let reuse = ((matches!(visit, Visit::Inherit | Visit::CustomOnly)
                || new_attr
                || animated_only)
                && self.reuse_matched)
                .then(|| out.matched_of(child).cloned())
                .flatten();
            let new_attr = new_attr && reuse.is_some();
            let is_root = ancestors.is_empty() && child == start;
            // Nothing it matched reads custom properties, and its parent's
            // other values are the same: its values are too.
            let kept = match (&reuse, out.element_styles(child)) {
                (Some(m), Some(old))
                    if visit == Visit::CustomOnly
                        && !self.reads_custom_properties(m)
                        && !self.animated(child, old) =>
                {
                    // (With registered custom properties, those that do not
                    // inherit start over at their initial values.)
                    let custom = if self.data.registry.is_empty() {
                        parent_custom.clone()
                    } else {
                        crate::cascade::registered_base(&self.data.registry, &parent_custom, None)
                    };
                    Some((old.clone(), custom))
                }
                _ => None,
            };
            let (styles, custom) = match kept {
                Some(k) => {
                    if counting() {
                        let mut c = COUNTERS.get();
                        c.kept_custom += 1;
                        COUNTERS.set(c);
                    }
                    k
                }
                None => {
                    // (Elements restyled alone in a small pass share with
                    // nothing: no look-up in the style sharing cache.
                    // Subtrees restyled whole keep it, and so do larger
                    // passes, whose siblings restyled alone often share.)
                    self.share_parent = if visit == Visit::Whole || !self.small_pass {
                        parent_id.or_else(|| ancestors.first().copied())
                    } else {
                        None
                    };
                    self.style_element(
                        child,
                        &parent_style,
                        &parent_custom,
                        is_root,
                        if is_root { None } else { parent_display },
                        ctx_root.0,
                        ctx_root.1,
                        reuse,
                        new_attr,
                    )
                }
            };
            let matched = self.last_matched.take();
            if let Some(m) = matched {
                out.set_matched(child, m);
            }
            if let Some(e) = dom.element(child) {
                out.set_tokens(child, inv.tokens(e));
            }
            let alone = matches!(visit, Visit::Alone | Visit::Inherit | Visit::CustomOnly);
            // Only its custom properties changed (for its children).
            let mut custom_only = false;
            if alone {
                let old = out.element_styles(child);
                let same_primary = old.is_some_and(|o| {
                    Arc::ptr_eq(&o.primary, &styles.primary) || o.primary == styles.primary
                });
                let same = same_primary && old == Some(&styles);
                let inherits_changed = Arc::ptr_eq(&custom, &parent_custom)
                    && parent_id.is_some_and(|p| custom_changed.contains(&p));
                let same_custom = !inherits_changed
                    && out
                        .custom_of(child)
                        .is_some_and(|c| Arc::ptr_eq(c, &custom) || c.same_values(&custom));
                if !same_custom {
                    custom_changed.insert(child);
                }
                // (The children of a `display: contents` element are
                // blockified by the display of its parent, which may have
                // changed: they are recomputed.)
                let contents_inherits = styles.primary.display == Display::Contents
                    && matches!(visit, Visit::Inherit | Visit::CustomOnly);
                custom_only = same_primary && !same_custom && !contents_inherits;
                if counting() {
                    let mut c = COUNTERS.get();
                    if visit == Visit::Alone {
                        c.alone_roots += 1;
                    }
                    // (A few elements per pass: what changed.)
                    if let Some(o) = old
                        && !same_primary
                        && c.alone_primary < 2
                    {
                        let (diff, more) =
                            crate::verify::value_differences(&o.primary, &styles.primary);
                        trace::instant(
                            Category::Style,
                            "Restyled alone with other values",
                            rustomium_base::trace_args![
                                ("element", crate::verify::element_label(dom, child)),
                                ("visit", format!("{visit:?}")),
                                (
                                    "properties",
                                    format!(
                                        "{} (+{more})",
                                        diff.iter()
                                            .map(|d| format!(
                                                "{}: {} -> {}",
                                                d.property, d.incremental, d.full
                                            ))
                                            .collect::<Vec<_>>()
                                            .join("; ")
                                    )
                                ),
                            ],
                        );
                    }
                    match (old.is_some(), same_primary, same, same_custom) {
                        (false, ..) => c.alone_new += 1,
                        (_, false, ..) => c.alone_primary += 1,
                        (_, _, false, _) => c.alone_pseudo += 1,
                        (_, _, _, false) => c.alone_custom += 1,
                        _ => c.alone_kept += 1,
                    }
                    COUNTERS.set(c);
                }
                if same && same_custom && !contents_inherits {
                    // Same values: its descendants inherit and match as
                    // before, only roots below it are visited. (It takes
                    // the new ones like any restyled element: incremental
                    // layout treats the old values of a box whose siblings
                    // changed as a sign it may keep its layout.)
                    visit = Visit::Through;
                    if !prune.above.contains(&child) {
                        out.remove(child);
                        out.insert(child, styles, custom);
                        continue;
                    }
                }
            }
            if descends(child, &styles.primary) {
                let children = Kids::of(dom, child);
                if let Some(e) = dom.element(child)
                    && !children.is_empty()
                {
                    self.filter.push(e);
                }
                displays.push(styles.primary.display);
                // The children of an element restyled alone whose values
                // changed inherit other values.
                let mut kids = match visit {
                    Visit::Alone | Visit::Inherit | Visit::CustomOnly if custom_only => {
                        Visit::CustomOnly
                    }
                    Visit::Alone | Visit::Inherit | Visit::CustomOnly => Visit::Inherit,
                    v => v,
                };
                // A container that comes, goes or is renamed changes which
                // `@container` rules its descendants match.
                if alone
                    && kids != Visit::Whole
                    && self.data.has_container_rules
                    && out
                        .element_styles(child)
                        .is_some_and(|o| o.primary.container != styles.primary.container)
                {
                    kids = Visit::Whole;
                    remove_subtree(out, child);
                }
                if is_root {
                    // `rem` and `rlh` units are relative to the root.
                    let font = styles.primary.font.size;
                    let rz = styles.primary.effective_zoom;
                    let now = (font / rz, styles.primary.line_height_px(font * 1.2) / rz);
                    if now != ctx_root {
                        ctx_root = now;
                        if kids != Visit::Whole {
                            kids = Visit::Whole;
                            remove_subtree(out, child);
                        }
                    }
                }
                stack.push((
                    child,
                    styles.primary.clone(),
                    custom.clone(),
                    children,
                    kids,
                ));
                self.enter_container(child, &styles.primary);
            } else if alone {
                // No longer rendered: its descendants lose their styles.
                remove_subtree(out, child);
            }
            if alone {
                out.remove(child);
            }
            out.insert(child, styles, custom);
        }
        for &a in ancestors {
            if let Some(e) = dom.element(a) {
                self.filter.pop(e);
            }
        }
        #[cfg(debug_assertions)]
        debug_assert!(
            self.filter.counts().contains(&u8::MAX) || self.filter.counts() == filter_before,
            "the ancestor filter's pushes and pops do not balance"
        );
    }

    /// Whether block `b` declares `content`, or animations or transitions
    /// (which could animate it): a `::before` / `::after` matching none
    /// such has no box.
    fn may_give_content(&mut self, b: &Arc<DeclarationBlock>) -> bool {
        use crate::properties::{LonghandId as L, PropertyDeclaration as P};
        *self
            .content_givers
            .entry(Arc::as_ptr(b) as usize)
            .or_insert_with(|| {
                b.iter().any(|d| {
                    matches!(
                        d.decl,
                        P::Longhand(
                            L::Content
                                | L::AnimationName
                                | L::TransitionProperty
                                | L::TransitionDuration
                                | L::TransitionBehavior,
                            _
                        )
                    )
                })
            })
    }

    /// Whether a declaration of the blocks `m` reads or sets custom
    /// properties (`var()`, `--x`).
    fn reads_custom_properties(&mut self, m: &MatchedBlocks) -> bool {
        let cache = &mut self.custom_readers;
        let mut reads = |b: &OwnedBlock| {
            *cache
                .entry(Arc::as_ptr(&b.block) as usize)
                .or_insert_with(|| {
                    b.block.iter().any(|d| {
                        matches!(
                            d.decl,
                            crate::properties::PropertyDeclaration::Custom(..)
                                | crate::properties::PropertyDeclaration::Longhand(
                                    _,
                                    crate::properties::DeclaredValue::Unparsed(_)
                                )
                        )
                    })
                })
        };
        m.primary.iter().any(&mut reads)
            || m.pseudo
                .iter()
                .flatten()
                .flat_map(|l| l.iter())
                .any(&mut reads)
    }

    /// Whether the timeline animates `element` or its pseudo-elements
    /// (with their styles `old`): their values come from it.
    fn animated(&self, element: NodeId, old: &ElementStyles) -> bool {
        let Some(tl) = self.timeline else {
            return false;
        };
        let tl = tl.borrow();
        tl.wants((element, None), &old.primary)
            || [
                (PseudoElement::Before, &old.before),
                (PseudoElement::After, &old.after),
            ]
            .into_iter()
            .any(|(k, s)| s.as_ref().is_some_and(|s| tl.wants((element, Some(k)), s)))
    }

    /// Records `element` as a query container for its descendants.
    fn enter_container(&mut self, element: NodeId, style: &ComputedValues) {
        if !style.container.ty.is_container() {
            return;
        }
        // (Unzoomed: queries and `cq*` units are in CSS px of the element.)
        let z = style.effective_zoom;
        let size = self
            .container_sizes
            .and_then(|m| m.get(&element).copied())
            .map(|(w, h)| (w / z, h / z));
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

    /// Makes [`Resolver::keys`] those of `element`.
    fn fill_keys(&mut self, element: NodeId, e: &ElementData) {
        if self.keys.0 != Some(element) {
            self.keys.1.fill(e, self.mctx.quirks);
            self.keys.0 = Some(element);
        }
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
        self.fill_keys(element, e);
        let filtered = map.candidates(&self.keys.1, is_root, &self.filter, &mut self.candidates);
        let counting = counting();
        let mut matched = 0u64;
        for &i in &self.candidates {
            let entry = &map.entries[i];
            if ua_user_only && entry.origin == Origin::Author {
                continue;
            }
            if let Some(k) = self.highlight_kind
                && entry.selectors[entry.index].pseudo_element != Some(k)
            {
                continue;
            }
            // (Revalidation rules already matched for the style sharing
            // cache: as they did.)
            let known = match &self.known_revalidation {
                Some((k, siblings_only))
                    if entry.revalidate && (!siblings_only || entry.revalidate_siblings) =>
                {
                    Some(
                        k.binary_search(&(std::ptr::from_ref(map) as usize, i as u32))
                            .is_ok(),
                    )
                }
                _ => None,
            };
            let mut proximity = 0;
            match known {
                Some(false) => continue,
                Some(true) => {
                    matched += 1;
                    if entry.scopes.is_some() {
                        proximity = self.entry_proximity(entry, element).unwrap_or(0);
                    }
                }
                None => {
                    let Some(p) = self.entry_proximity(entry, element) else {
                        continue;
                    };
                    proximity = p;
                    matched += 1;
                    if let Some(cs) = &entry.containers
                        && !cs.iter().all(|c| c.matches(&self.containers))
                    {
                        continue;
                    }
                }
            }
            if entry.revalidate
                && let Some(rec) = self.sharing.as_mut().and_then(|s| s.recording.as_mut())
            {
                rec.push((
                    std::ptr::from_ref(map) as usize,
                    i as u32,
                    entry.revalidate_siblings,
                ));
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
                    proximity,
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
                        proximity,
                        order: entry.order,
                    },
                    block: &entry.block,
                    important: true,
                });
            }
        }
        if counting {
            let mut c = COUNTERS.get();
            c.candidates += self.candidates.len() as u64 + filtered;
            c.filtered += filtered;
            c.matched += matched;
            COUNTERS.set(c);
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
                PseudoElement::Selection | PseudoElement::Highlight(_) => &d.selection,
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

    /// The `@position-try` rule `name` as seen from `element` (its shadow
    /// tree's rules first).
    fn position_try_rule(
        &self,
        element: NodeId,
        name: &str,
    ) -> Option<Arc<crate::stylesheet::PositionTryRule>> {
        let data: &CascadeData = self.data;
        self.mctx
            .dom
            .containing_shadow_root(element)
            .and_then(|r| self.shadow.get(&r))
            .and_then(|d| d.position_try.get(name))
            .or_else(|| data.position_try.get(name))
            .cloned()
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
        let mut compute_kf = |extra: &[&Arc<DeclarationBlock>]| -> Arc<ComputedValues> {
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
                        proximity: 0,
                        order: u32::MAX - n + i as u32,
                    },
                    block: x,
                    important: false,
                });
            }
            b.sort_by_key(|b| b.key);
            Arc::new(compute(&b, inputs).0)
        };
        // The old style of an element the timeline did not track.
        let before_change = self.previous.and_then(|p| {
            let s = p.element_styles(key.0)?;
            match key.1 {
                None => Some(s.primary.clone()),
                Some(PseudoElement::Before) => s.before.clone(),
                Some(PseudoElement::After) => s.after.clone(),
                Some(_) => None,
            }
        });
        tl.resolve_element(key, &base, before_change, &lookup, &mut compute_kf)
    }

    /// The keyframe blocks that the element's finished animations leave
    /// applied (see [`crate::animation::Animation::final_offset`]), in
    /// increasing priority.
    fn animation_end_blocks(
        &self,
        element: NodeId,
        style: &ComputedValues,
    ) -> Vec<&'a Arc<DeclarationBlock>> {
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
                out.extend(rule.blocks_at(offset));
            }
        }
        out
    }

    /// [`Resolver::share_lookup`], timed for traces when `timed`.
    fn timed_share_lookup(
        &mut self,
        timed: bool,
        element: NodeId,
        e: &ElementData,
        parent: NodeId,
        parent_style: &Arc<ComputedValues>,
        parent_custom: &Arc<CustomProperties>,
    ) -> Result<(Arc<MatchedBlocks>, u64), Option<Box<ShareEntry>>> {
        let t = timed.then(std::time::Instant::now);
        let r = self.share_lookup(element, e, parent, parent_style, parent_custom);
        if let Some(t) = t {
            let mut c = COUNTERS.get();
            c.share_ns += t.elapsed().as_nanos() as u64;
            COUNTERS.set(c);
        }
        r
    }

    /// Looks in the style sharing cache (see [`StyleSharing`]) for an
    /// element whose blocks `element` (a child of `parent` in the flat
    /// tree, with its style and custom properties) may take: `Ok` with
    /// them and that element's sharing identity; else the cache entry to
    /// add once `element` is styled (`None`: it may not share).
    fn share_lookup(
        &mut self,
        element: NodeId,
        e: &ElementData,
        parent: NodeId,
        parent_style: &Arc<ComputedValues>,
        parent_custom: &Arc<CustomProperties>,
    ) -> Result<(Arc<MatchedBlocks>, u64), Option<Box<ShareEntry>>> {
        self.share_lookup_in(element, e, parent, parent_style, parent_custom, false)
    }

    /// The sharing identity of `node` (a parent): that of the element it
    /// shared with or a new one if it was styled in this pass, else (with
    /// its ancestors that were not) by what the selectors that are not
    /// revalidated read of it and its ancestors (see [`StructuralKey`]).
    fn share_ident_of(&mut self, node: NodeId) -> u64 {
        // (Above the root: none.)
        const TOP: u64 = u64::MAX;
        let dom = self.mctx.dom;
        let data: &CascadeData = self.data;
        let shadow: &ShadowCascades = self.shadow;
        let Some(sh) = self.sharing.as_mut() else {
            return TOP;
        };
        // The ancestors without an identity, nearest first.
        let mut chain = Vec::new();
        let mut base = TOP;
        let mut cur = Some(node);
        while let Some(n) = cur {
            if let Some(&i) = sh.idents.get(&n) {
                base = i;
                break;
            }
            if dom.element(n).is_none() {
                break;
            }
            if chain.len() == 256 {
                // (Deeper: one of its own.)
                base = sh.next_ident;
                sh.next_ident += 1;
                break;
            }
            chain.push(n);
            cur = dom.flat_tree_parent(n);
        }
        for &n in chain.iter().rev() {
            let Some(e) = dom.element(n) else {
                break;
            };
            let own = if shadow.is_empty() {
                None
            } else {
                dom.containing_shadow_root(n)
            };
            let tree = own.and_then(|r| shadow.get(&r));
            let key = StructuralKey {
                parent: base,
                rules: own.map_or(0, |_| tree.map_or(1, |d| Arc::as_ptr(d) as usize)),
                namespace: e.namespace.clone(),
                local_name: (*e.local_name).into(),
                class: e.attribute_ns(None, "class").map(Into::into),
                id: e
                    .attribute_ns(None, "id")
                    .filter(|id| {
                        let k = crate::rule_map::id_key(id);
                        data.mentions_id(k) || tree.is_some_and(|d| d.mentions_id(k))
                    })
                    .map(Into::into),
            };
            let next = &mut sh.next_ident;
            base = *sh.structural.entry(key).or_insert_with(|| {
                *next += 1;
                *next - 1
            });
            sh.idents.insert(n, base);
        }
        base
    }

    /// Gives `element`, which keeps the blocks it matched before, the
    /// sharing identity of a similar element in the cache (a new one if
    /// there is none, which later similar elements take): children of
    /// elements alike share with each other.
    fn share_ident(
        &mut self,
        element: NodeId,
        e: &ElementData,
        parent: NodeId,
        parent_style: &Arc<ComputedValues>,
        parent_custom: &Arc<CustomProperties>,
    ) {
        let _ = self.share_lookup_in(element, e, parent, parent_style, parent_custom, true);
    }

    /// [`Resolver::share_lookup`], or [`Resolver::share_ident`] with
    /// `ident_only`.
    fn share_lookup_in(
        &mut self,
        element: NodeId,
        e: &ElementData,
        parent: NodeId,
        parent_style: &Arc<ComputedValues>,
        parent_custom: &Arc<CustomProperties>,
        ident_only: bool,
    ) -> Result<(Arc<MatchedBlocks>, u64), Option<Box<ShareEntry>>> {
        let dom = self.mctx.dom;
        if dom.assigned_slot(element).is_some() || dom.in_top_layer(element) {
            return Err(None);
        }
        if self.sharing.is_none() {
            return Err(None);
        }
        if !ident_only {
            rustomium_base::stats::count("style.share_lookups");
        }
        let parent_ident = self.share_ident_of(parent);
        // The rules of a shadow tree are those of its cascade data, which
        // trees with the same sheets share: elements of different trees
        // of one component match alike (what depends on their hosts,
        // `:host()` selectors, is revalidated). Its host's tree is the
        // same too (what it inherits is compared by pointer).
        let shadow = self.shadow;
        let tree_rules = |root: Option<NodeId>| -> usize {
            root.map_or(0, |r| shadow.get(&r).map_or(1, |d| Arc::as_ptr(d) as usize))
        };
        let scope = if shadow.is_empty() {
            ShareScope::default()
        } else {
            let own = dom.containing_shadow_root(element);
            ShareScope {
                rules: tree_rules(own),
                host_tree: own
                    .and_then(|r| dom.shadow_host(r))
                    .map(|h| dom.containing_shadow_root(h)),
                shadow_rules: tree_rules(dom.shadow_root(element)),
            }
        };
        let mut entry = Box::new(ShareEntry {
            element,
            ident: 0,
            parent_ident,
            parent_style: parent_style.clone(),
            parent_custom: parent_custom.clone(),
            container: self
                .containers
                .last()
                .map_or(0, |c| c.element.index() as usize + 1),
            scope,
            hints: None,
            parent,
            sig: 0,
            reval: None,
            reval_siblings: None,
            known: None,
            matched: None,
        });
        entry.hints = self.presentational_hints(element, e);
        let Some(sh) = self.sharing.as_ref() else {
            return Err(None);
        };
        // (An ID no selector of its trees mentions does not change what
        // it matches: elements with unique IDs share too.)
        let data: &CascadeData = self.data;
        let id_matters = |id: &str| {
            let k = crate::rule_map::id_key(id);
            data.mentions_id(k)
                || [
                    dom.containing_shadow_root(element),
                    dom.shadow_root(element),
                ]
                .into_iter()
                .flatten()
                .filter_map(|r| shadow.get(&r))
                .any(|d| d.mentions_id(k))
        };
        let (class, id, style) = (
            e.attribute_ns(None, "class"),
            e.attribute_ns(None, "id").filter(|id| id_matters(id)),
            style_attribute(dom, element, e),
        );
        entry.sig = {
            let mut h = crate::fxhash::FxHasher::default();
            (&*e.local_name, class, id, style).hash(&mut h);
            h.finish()
        };
        let similar = |c: &ShareEntry| {
            c.sig == entry.sig
                && c.parent_ident == entry.parent_ident
                && Arc::ptr_eq(&c.parent_style, &entry.parent_style)
                && Arc::ptr_eq(&c.parent_custom, &entry.parent_custom)
                && c.container == entry.container
                && c.scope == entry.scope
                && match (&c.hints, &entry.hints) {
                    (None, None) => true,
                    (Some(a), Some(b)) => Arc::ptr_eq(a, b),
                    _ => false,
                }
                && dom.element(c.element).is_some_and(|x| {
                    x.local_name == e.local_name
                        && x.namespace == e.namespace
                        && x.attribute_ns(None, "class") == class
                        && x.attribute_ns(None, "id").filter(|id| id_matters(id)) == id
                        && style_attribute(dom, c.element, x) == style
                })
        };
        // (The entries alike, most recent first, and whether each is a
        // sibling; on the stack: the cache holds `SHARING_CACHE_SIZE`.)
        let mut found = [0usize; SHARING_CACHE_SIZE];
        let mut siblings = [false; SHARING_CACHE_SIZE];
        let mut n = 0;
        for i in (0..sh.entries.len()).rev() {
            if n < SHARING_CACHE_SIZE && similar(&sh.entries[i]) {
                found[n] = i;
                siblings[n] = sh.entries[i].parent == parent;
                n += 1;
            }
        }
        if ident_only {
            // (Similar elements are alike for their children's selectors:
            // what differs between them is revalidated by the children.)
            let Some(sh) = self.sharing.as_mut() else {
                return Err(None);
            };
            if n > 0 {
                let ident = sh.entries[found[0]].ident;
                sh.idents.insert(element, ident);
            } else {
                // (Matched nothing new: never shared from, only similar.)
                entry.ident = sh.next_ident;
                sh.next_ident += 1;
                sh.idents.insert(element, entry.ident);
                if sh.entries.len() >= SHARING_CACHE_SIZE {
                    sh.entries.remove(0);
                }
                sh.entries.push(*entry);
            }
            return Err(None);
        }
        if n == 0 {
            return Err(Some(entry));
        }
        let (found, siblings) = (&found[..n], &siblings[..n]);
        // What it matches of the revalidation rules: between siblings, of
        // those whose subject compound needs it (the rest is matched on
        // the common parent and above), else all.
        let sibling_list = siblings
            .iter()
            .any(|&s| s)
            .then(|| self.revalidation_matches(element, e, true));
        let all_list = siblings
            .iter()
            .any(|&s| !s)
            .then(|| self.revalidation_matches(element, e, false));
        let Some(sh) = self.sharing.as_mut() else {
            return Err(None);
        };
        for (&i, &sibling) in found.iter().zip(siblings) {
            let c = &sh.entries[i];
            let (theirs, mine) = if sibling {
                (&c.reval_siblings, &sibling_list)
            } else {
                (&c.reval, &all_list)
            };
            if theirs.is_some()
                && theirs == mine
                && let Some(m) = c.matched.clone()
            {
                let hit = sh.entries.remove(i);
                let ident = hit.ident;
                sh.entries.push(hit);
                return Ok((m, ident));
            }
        }
        entry.known = match (all_list, sibling_list) {
            (Some(all), _) => Some((all, false)),
            (None, Some(sib)) => Some((sib, true)),
            (None, None) => None,
        };
        Err(Some(entry))
    }

    /// Whether the selector of `entry` matches `element` (with the ancestor
    /// memo where the entry asks for it, unless this is a reference
    /// resolve).
    fn matches_entry(&self, entry: &RuleEntry, element: NodeId) -> bool {
        self.entry_proximity(entry, element).is_some()
    }

    /// Whether `entry` matches `element`, with its scope proximity's
    /// cascade weight (0 for unscoped rules: fewer hops between the
    /// scoping root and the element weigh more).
    fn entry_proximity(&self, entry: &RuleEntry, element: NodeId) -> Option<u8> {
        if let Some(scopes) = &entry.scopes {
            let hops = self.mctx.match_in_scopes(scopes, element, &|| {
                self.mctx.matches(entry.selector(), element)
            })?;
            return Some(255 - u8::try_from(hops.min(254)).unwrap_or(254));
        }
        self.matches_entry_unscoped(entry, element).then_some(0)
    }

    fn matches_entry_unscoped(&self, entry: &RuleEntry, element: NodeId) -> bool {
        if entry.ancestor_memo && !self.reference && ancestor_memo_enabled() {
            self.mctx.matches_memo(entry.selector(), element)
        } else {
            self.mctx.matches(entry.selector(), element)
        }
    }

    /// The revalidation rules (see [`crate::rule_map::needs_revalidation`])
    /// that apply to `element` (not slotted or the root),
    /// in the maps [`Resolver::style_element`] matches it against, sorted.
    fn revalidation_matches(
        &mut self,
        element: NodeId,
        e: &ElementData,
        siblings: bool,
    ) -> Vec<(usize, u32)> {
        let data: &'a CascadeData = self.data;
        let shadow: &'a ShadowCascades = self.shadow;
        let dom = self.mctx.dom;
        let own = if shadow.is_empty() {
            None
        } else {
            dom.containing_shadow_root(element)
        };
        let maps = |d: &'a CascadeData| [&d.primary, &d.before, &d.after, &d.marker, &d.selection];
        let mut out = Vec::new();
        for map in maps(data) {
            self.revalidate_scoped(map, element, e, own.is_some(), siblings, &mut out);
        }
        if let Some(root) = own
            && let Some(sd) = shadow.get(&root)
        {
            let saved = self.mctx.set_scope(Some(root));
            for map in maps(sd) {
                self.revalidate_scoped(map, element, e, false, siblings, &mut out);
            }
            self.mctx.set_scope(saved);
        }
        // A shadow host: the `:host` rules of its shadow tree (as
        // [`Resolver::collect_tree_blocks`] and
        // [`Resolver::collect_pseudo_blocks`] match them).
        if !shadow.is_empty()
            && let Some(root) = dom.shadow_root(element)
            && let Some(sd) = shadow.get(&root)
        {
            let saved = self.mctx.set_scope(Some(root));
            for map in [&sd.host, &sd.before, &sd.after, &sd.marker, &sd.selection] {
                self.revalidate_scoped(map, element, e, false, siblings, &mut out);
            }
            self.mctx.set_scope(saved);
        }
        out.sort_unstable();
        out
    }

    /// The revalidation rules of `map` that apply to `element` (as
    /// [`Resolver::collect_scoped`] would find them), added to `out`.
    fn revalidate_scoped(
        &mut self,
        map: &RuleMap,
        element: NodeId,
        e: &ElementData,
        ua_user_only: bool,
        siblings: bool,
        out: &mut Vec<(usize, u32)>,
    ) {
        let mut candidates = std::mem::take(&mut self.candidates);
        candidates.clear();
        let is_root = self.mctx.dom.parent_element(element).is_none();
        self.fill_keys(element, e);
        map.revalidation_candidates(
            siblings,
            &self.keys.1,
            is_root,
            &self.filter,
            &mut candidates,
        );
        for &i in &candidates {
            let entry = &map.entries[i];
            if ua_user_only && entry.origin == Origin::Author {
                continue;
            }
            if !self.matches_entry(entry, element) {
                continue;
            }
            if let Some(cs) = &entry.containers
                && !cs.iter().all(|c| c.matches(&self.containers))
            {
                continue;
            }
            out.push((std::ptr::from_ref(map) as usize, i as u32));
        }
        self.candidates = candidates;
    }

    /// [`compute`] with this resolver's buffers and, unless this is a
    /// reference resolve, the stylist's `var()` memo.
    fn compute(
        &mut self,
        blocks: &[ApplicableBlock<'_>],
        inputs: &ComputeInputs<'_>,
    ) -> (ComputedValues, Arc<CustomProperties>) {
        let memo = (!self.reference && crate::cascade::var_memo_enabled())
            .then_some(&mut self.stylist.var_memo);
        crate::cascade::compute_with(blocks, inputs, &mut self.cascade_scratch, memo)
    }

    /// Styles `element`. With `reuse`, from the blocks it matched before
    /// (its selectors match as before; what it inherits or its `style`
    /// attribute changed, with `new_attr`: the attribute's blocks are
    /// taken anew) instead of matching its selectors. What it matched is
    /// left in `self.last_matched`.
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
        reuse: Option<Arc<MatchedBlocks>>,
        new_attr: bool,
    ) -> (ElementStyles, Arc<CustomProperties>) {
        let dom = self.mctx.dom;
        self.last_matched = None;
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
                    highlights: Vec::new(),
                },
                parent_custom.clone(),
            );
        };
        let data = self.data;
        #[cfg(test)]
        STYLED.set(STYLED.get() + 1);
        let timed = trace::enabled().then(std::time::Instant::now);
        // The style sharing cache: the blocks a similar element matched.
        let share_parent = self.share_parent.take();
        let mut new_entry = None;
        let mut shared_ident = None;
        let reuse = match reuse {
            Some(m) => {
                // (Its sharing identity, for its children: that of a
                // similar element.)
                if let Some(p) = share_parent.filter(|_| !is_root && self.sharing.is_some()) {
                    self.share_ident(element, e, p, parent, parent_custom);
                }
                Some(m)
            }
            None => match share_parent.filter(|_| !is_root && self.sharing.is_some()) {
                Some(p) => match self.timed_share_lookup(
                    timed.is_some(),
                    element,
                    e,
                    p,
                    parent,
                    parent_custom,
                ) {
                    Ok((m, ident)) => {
                        shared_ident = Some(ident);
                        Some(m)
                    }
                    Err(entry) => {
                        new_entry = entry;
                        None
                    }
                },
                None => None,
            },
        };
        let shared = shared_ident.is_some();
        if new_entry.is_some()
            && let Some(sh) = &mut self.sharing
        {
            sh.recording = Some(Vec::new());
        }
        self.known_revalidation = new_entry.as_mut().and_then(|n| n.known.take());
        // (In the allocation of the previous element's.)
        let mut blocks: Vec<ApplicableBlock<'_>> = std::mem::take(&mut self.blocks_buf);
        // Presentational hints (author level, below all author rules).
        let hints = match (&reuse, &new_entry) {
            (Some(_), _) => None,
            (None, Some(entry)) => entry.hints.clone(),
            (None, None) => self.presentational_hints(element, e),
        };
        let geometry = if e.namespace == Some(Namespace::Svg) {
            self.svg_geometry(element, e)
        } else {
            None
        };
        // The style attribute (and whether the block is the element's own
        // CSSOM block, which no other element has).
        let mut own_block = false;
        let attr_block = style_attribute(dom, element, e)
            .filter(|_| {
                (reuse.is_none() || new_attr)
                    && matches!(
                        e.namespace,
                        Some(Namespace::Html | Namespace::Svg | Namespace::MathMl)
                    )
            })
            .map(|text| {
                // (The CSSOM's parse, when it is that of this text.)
                if self.inline_blocks
                    && let Some(b) = crate::inline_style::InlineStyle::block_for(dom, element, text)
                {
                    own_block = true;
                    return b.clone();
                }
                let cache = &mut self.stylist.attr_cache;
                match cache.get(text) {
                    Some(b) => b.clone(),
                    None => {
                        let b = Arc::new(DeclarationBlock::parse_style_attribute(text));
                        cache.insert(text.to_owned(), b.clone());
                        b
                    }
                }
            });
        // (What it matched before with the new attribute's blocks.)
        let mut inline_patch: Option<(Arc<InlineBase>, Vec<LonghandId>)> = None;
        let reuse = match reuse {
            Some(m) if new_attr => {
                let is_attr =
                    |b: &OwnedBlock| b.key == STYLE_ATTRIBUTE || b.key == STYLE_ATTRIBUTE_IMPORTANT;
                let old_attr = m.primary.iter().filter(|b| is_attr(b)).count();
                let important = attr_block.as_ref().is_some_and(|b| b.has_important());
                let primary: Arc<[OwnedBlock]> = match &attr_block {
                    // The same entries (the common case): the new block in
                    // their places, in one allocation.
                    Some(new) if old_attr == 1 + usize::from(important) => m
                        .primary
                        .iter()
                        .map(|b| OwnedBlock {
                            key: b.key,
                            block: if is_attr(b) {
                                new.clone()
                            } else {
                                b.block.clone()
                            },
                            important: b.important,
                        })
                        .collect(),
                    _ => {
                        let mut primary: Vec<OwnedBlock> =
                            m.primary.iter().filter(|b| !is_attr(b)).cloned().collect();
                        if let Some(b) = &attr_block {
                            primary.push(OwnedBlock {
                                key: STYLE_ATTRIBUTE,
                                block: b.clone(),
                                important: false,
                            });
                            if important {
                                primary.push(OwnedBlock {
                                    key: STYLE_ATTRIBUTE_IMPORTANT,
                                    block: b.clone(),
                                    important: true,
                                });
                            }
                        }
                        primary.sort_by_key(|b| b.key);
                        primary.into()
                    }
                };
                // (Its values before, to patch.)
                if self.inline_patch {
                    let old = m
                        .primary
                        .iter()
                        .find(|b| b.key == STYLE_ATTRIBUTE)
                        .map(|b| &*b.block);
                    inline_patch = m
                        .base
                        .clone()
                        .zip(inline_changes(old, attr_block.as_deref()));
                }
                Some(Arc::new(MatchedBlocks {
                    primary,
                    pseudo: m.pseudo.clone(),
                    base: None,
                }))
            }
            r => r,
        };
        if let Some(m) = &reuse {
            blocks.extend(m.primary.iter().map(OwnedBlock::applicable));
            #[cfg(test)]
            if shared {
                SHARED.set(SHARED.get() + 1);
            } else {
                REUSED.set(REUSED.get() + 1);
            }
            if counting() {
                let mut c = COUNTERS.get();
                if shared {
                    c.style_shared += 1;
                } else {
                    c.reused += 1;
                }
                COUNTERS.set(c);
            }
        } else {
            self.collect_tree_blocks(element, e, &mut blocks);
            if let Some(h) = &hints {
                blocks.push(ApplicableBlock {
                    key: HINTS_KEY,
                    block: h,
                    important: false,
                });
            }
            if let Some(b) = &attr_block {
                blocks.push(ApplicableBlock {
                    key: STYLE_ATTRIBUTE,
                    block: b,
                    important: false,
                });
                if b.has_important() {
                    blocks.push(ApplicableBlock {
                        key: STYLE_ATTRIBUTE_IMPORTANT,
                        block: b,
                        important: true,
                    });
                }
            }
            blocks.sort_by_key(|b| b.key);
        }
        // (The style sharing key: none for an element styled from what it
        // matched before with its own CSSOM block, which no other element
        // has.)
        let shareable = reuse.is_none() || !own_block;
        // What it matched, interned (siblings often match the same): one
        // hash of the block list, which then stands for it in the key.
        let primary_matched = if shareable {
            let mut keys = std::mem::take(&mut self.block_keys);
            keys.clear();
            keys.extend(
                blocks
                    .iter()
                    .map(|b| (Arc::as_ptr(b.block) as usize, b.important, b.key)),
            );
            let p = match self.matched_primary.get(keys.as_slice()) {
                Some(p) => p.clone(),
                None => {
                    let p: Arc<[OwnedBlock]> = match &reuse {
                        Some(m) => m.primary.clone(),
                        None => blocks.iter().map(OwnedBlock::of).collect(),
                    };
                    self.matched_primary.insert(keys.clone(), p.clone());
                    p
                }
            };
            self.block_keys = keys;
            p
        } else {
            match &reuse {
                Some(m) => m.primary.clone(),
                None => unreachable!("a key without blocks to reuse"),
            }
        };
        let key: Option<ShareKey> = shareable.then(|| {
            (
                Arc::as_ptr(parent) as usize,
                self.containers
                    .last()
                    .map_or(0, |c| c.element.index() as usize + 1),
                is_root,
                Arc::as_ptr(parent_custom) as *const () as usize,
                Arc::as_ptr(&primary_matched) as *const () as usize,
            )
        });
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
            registry: &self.data.registry,
        };
        let matched = timed.map(|t| (t, std::time::Instant::now()));
        let hit = key
            .as_ref()
            .filter(|_| !self.reference)
            .and_then(|k| self.share.get(k));
        let shared = hit.is_some();
        let (mut primary, mut custom) = if let Some(hit) = hit {
            hit.clone()
        } else {
            let v = match inline_patch
                .as_ref()
                .filter(|(base, _)| base.applies(element, &inputs))
            {
                // Only declarations of the `style` attribute changed:
                // recomputes the longhands they declare.
                Some((base, changed)) => {
                    #[cfg(test)]
                    PATCHED.set(PATCHED.get() + 1);
                    // (In place when nothing else holds the values;
                    // after a frame the previous styles do, and they are
                    // copied into the new allocation.)
                    let mut values = base.values.clone();
                    if !changed.is_empty() {
                        crate::cascade::patch(
                            &blocks,
                            &inputs,
                            Arc::make_mut(&mut values),
                            &base.custom,
                            changed,
                        );
                    }
                    let v = (values, base.custom.clone());
                    if inline_patch_checked() {
                        check_patch(dom, element, &v.0, &blocks, &inputs);
                    }
                    v
                }
                None => match (shareable && !self.reference)
                    .then(|| self.stylist.cascade_memo.get(&self.block_keys, &inputs))
                    .flatten()
                {
                    Some(v) => {
                        if counting() {
                            let mut c = COUNTERS.get();
                            c.memo_hits += 1;
                            COUNTERS.set(c);
                        }
                        v
                    }
                    None => {
                        if shareable && !self.reference && rustomium_base::stats::enabled() {
                            rustomium_base::stats::count("style.memo.misses");
                            if self
                                .stylist
                                .stale_memo
                                .as_ref()
                                .is_some_and(|m| m.get(&self.block_keys, &inputs).is_some())
                            {
                                rustomium_base::stats::count("style.memo.stale_hits");
                            }
                        }
                        let (cv, custom) = self.compute(&blocks, &inputs);
                        let v = (Arc::new(cv), custom);
                        if shareable && !self.reference {
                            self.stylist.cascade_memo.insert(
                                &self.block_keys,
                                &primary_matched,
                                parent,
                                &inputs,
                                &v,
                            );
                        }
                        v
                    }
                },
            };
            if let Some(key) = key.filter(|_| !self.reference) {
                self.share.insert(key, v.clone());
            }
            v
        };
        // The geometry attributes of SVG shapes (kept out of the hints that
        // elements share and of the memo: their values are mostly unique),
        // in the blocks from here on.
        if let Some(g) = &geometry {
            blocks.push(ApplicableBlock {
                key: HINTS_KEY,
                block: g,
                important: false,
            });
            blocks.sort_by_key(|b| b.key);
            let changed: Vec<LonghandId> = g
                .iter()
                .filter_map(|d| match &d.decl {
                    crate::properties::PropertyDeclaration::Longhand(id, _) => Some(*id),
                    _ => None,
                })
                .collect();
            // (Elements alike, such as the icons of many buttons, share the
            // style before and the geometry: the result is shared too.)
            let gkey: Option<GeometryKey> = (Arc::strong_count(&primary) > 1).then(|| {
                let (w, h) = inputs.container;
                (
                    Arc::as_ptr(&primary) as usize,
                    Arc::as_ptr(g) as usize,
                    inputs.parent as *const ComputedValues as usize,
                    [w, h].map(|v| v.map_or(u32::MAX, f32::to_bits)),
                    [inputs.root_font_size, inputs.root_line_height].map(f32::to_bits),
                    inputs.is_root,
                )
            });
            if let Some(hit) = gkey.as_ref().and_then(|k| self.geometry_patched.get(k)) {
                primary = hit.2.clone();
            } else {
                let before = gkey.is_some().then(|| primary.clone());
                crate::cascade::patch(
                    &blocks,
                    &inputs,
                    Arc::make_mut(&mut primary),
                    &custom,
                    &changed,
                );
                if let (Some(k), Some(before)) = (gkey, before) {
                    self.geometry_patched
                        .insert(k, (before, g.clone(), primary.clone()));
                }
            }
        }
        // The styles of the element's `@position-try` options.
        if crate::anchor::wants_try_styles(&primary) {
            let rules: Vec<Option<Arc<crate::stylesheet::PositionTryRule>>> = primary
                .anchor
                .try_fallbacks
                .iter()
                .map(|f| match f {
                    crate::anchor::TryFallback::Rule(Some(name), _) => {
                        self.position_try_rule(element, name)
                    }
                    _ => None,
                })
                .collect();
            let mut styles = Vec::with_capacity(rules.len());
            for r in &rules {
                styles.push(r.as_ref().map(|r| {
                    let mut b = blocks.clone();
                    b.push(ApplicableBlock {
                        key: POSITION_TRY_KEY,
                        block: &r.block,
                        important: false,
                    });
                    b.sort_by_key(|b| b.key);
                    let (cv, _) = self.compute(&b, &inputs);
                    Arc::new(cv)
                }));
            }
            Arc::make_mut(&mut Arc::make_mut(&mut primary).anchor).try_styles = styles.into();
        }
        // (Kept for a later change of the `style` attribute alone.)
        let base =
            (self.inline_patch && blocks.iter().any(|b| b.key == STYLE_ATTRIBUTE)).then(|| {
                Arc::new(InlineBase {
                    element,
                    values: primary.clone(),
                    custom: custom.clone(),
                    parent: parent.clone(),
                    parent_custom: parent_custom.clone(),
                    is_root: inputs.is_root,
                    parent_display: inputs.parent_display,
                    root: (inputs.root_font_size, inputs.root_line_height),
                    device: *inputs.device,
                    container: inputs.container,
                })
            });
        if let Some((start, matched)) = matched {
            let mut c = COUNTERS.get();
            c.match_ns += (matched - start).as_nanos() as u64;
            c.cascade_ns += matched.elapsed().as_nanos() as u64;
            COUNTERS.set(c);
        }
        if counting() {
            let mut c = COUNTERS.get();
            c.elements += 1;
            c.shared += u64::from(shared);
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
                            proximity: 0,
                            order: u32::MAX - n + i as u32,
                        },
                        block: b,
                        important: false,
                    });
                }
                blocks.sort_by_key(|b| b.key);
                let (cv, c) = self.compute(&blocks, &inputs);
                primary = Arc::new(cv);
                custom = c;
            }
        }
        blocks.clear();
        self.blocks_buf = blocks
            .into_iter()
            .map(|_| -> ApplicableBlock<'static> { unreachable!("cleared") })
            .collect();

        // Pseudo-elements (and the blocks they matched; `None`: not
        // collected).
        let mut pseudo_matched: [Option<Arc<[OwnedBlock]>>; 5] = Default::default();
        let mut fresh = reuse.is_none();
        let mut pseudo = |me: &mut Self, map: &'a RuleMap, kind: PseudoElement, slot: usize| {
            if (map.entries.is_empty() && me.shadow.is_empty()) || primary.display == Display::None
            {
                return None;
            }
            let mut pb: Vec<ApplicableBlock<'_>> = Vec::new();
            // (Custom highlights, slot 5 and up, are matched afresh: the
            // matched blocks keep the fixed pseudo-elements only.)
            let matched_list = match reuse.as_ref().and_then(|m| m.pseudo.get(slot)?.as_ref()) {
                Some(list) => {
                    pb.extend(list.iter().map(OwnedBlock::applicable));
                    pseudo_matched[slot] = Some(list.clone());
                    list.clone()
                }
                None => {
                    me.collect_pseudo_blocks(map, kind, element, e, &mut pb);
                    pb.sort_by_key(|b| b.key);
                    let list = if pb.is_empty() {
                        me.no_blocks.clone()
                    } else {
                        // (Interned: elements that match the same share
                        // the pseudo-element's style, see below.)
                        let mut keys = std::mem::take(&mut me.block_keys);
                        keys.clear();
                        keys.extend(
                            pb.iter()
                                .map(|b| (Arc::as_ptr(b.block) as usize, b.important, b.key)),
                        );
                        let list = match me.matched_primary.get(keys.as_slice()) {
                            Some(l) => l.clone(),
                            None => {
                                let l: Arc<[OwnedBlock]> = pb.iter().map(OwnedBlock::of).collect();
                                me.matched_primary.insert(keys.clone(), l.clone());
                                l
                            }
                        };
                        me.block_keys = keys;
                        list
                    };
                    if let Some(m) = pseudo_matched.get_mut(slot) {
                        *m = Some(list.clone());
                        fresh = true;
                    }
                    list
                }
            };
            if pb.is_empty() && kind != PseudoElement::Marker {
                return None;
            }
            // `::before` / `::after` without a `content` declaration have
            // no box (`content: normal`): rules such as `*::before {
            // box-sizing: border-box }` match every element, whose
            // pseudo-element styles were computed for nothing. (Unless
            // animations or transitions could give it content, or it had
            // a box before, which the timeline may still animate.)
            if matches!(kind, PseudoElement::Before | PseudoElement::After)
                && !pb.iter().any(|b| me.may_give_content(b.block))
                && (me.timeline.is_none()
                    || me.previous.is_none_or(|p| {
                        p.element_styles(element).is_none_or(|s| {
                            if kind == PseudoElement::Before {
                                s.before.is_none()
                            } else {
                                s.after.is_none()
                            }
                        })
                    }))
            {
                if counting() {
                    let mut c = COUNTERS.get();
                    c.pseudo_skipped += 1;
                    COUNTERS.set(c);
                }
                return None;
            }
            let inputs = ComputeInputs {
                parent: &primary,
                parent_custom: &custom,
                pseudo: Some(kind),
                is_root: false,
                parent_display: Some(primary.display),
                ..inputs
            };
            // Elements that share their primary style (and what they
            // matched) have the same pseudo-element styles: computed once.
            let list = matched_list;
            let key: PseudoShareKey = (
                Arc::as_ptr(&primary) as usize,
                Arc::as_ptr(&custom) as *const () as usize,
                slot,
                Arc::as_ptr(&list) as *const () as usize,
                me.containers
                    .last()
                    .map_or(0, |c| c.element.index() as usize + 1),
            );
            let cv = match me.pseudo_share.get(&key).filter(|_| !me.reference) {
                Some(hit) => hit.values.clone(),
                None => {
                    let (cv, _) = me.compute(&pb, &inputs);
                    let cv = Arc::new(cv);
                    // (Not when it took an attribute of the element.)
                    let own = matches!(&cv.content, Content::Items(items)
                        if items.iter().any(|i| matches!(i, ContentItem::Attr(_))));
                    if !own && !me.reference {
                        me.pseudo_share.insert(
                            key,
                            PseudoShared {
                                _pinned: (primary.clone(), custom.clone(), list),
                                values: cv.clone(),
                            },
                        );
                    }
                    cv
                }
            };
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
        let before = gen_box(pseudo(self, &data.before, PseudoElement::Before, 0));
        let after = gen_box(pseudo(self, &data.after, PseudoElement::After, 1));
        let is_list_item = matches!(
            primary.display,
            Display::Normal {
                list_item: true,
                ..
            }
        );
        let marker = if is_list_item {
            pseudo(self, &data.marker, PseudoElement::Marker, 2)
                .or_else(|| Some(Arc::new(ComputedValues::inherited_from(&primary))))
        } else {
            None
        };
        self.highlight_kind = Some(PseudoElement::Selection);
        let selection = pseudo(self, &data.selection, PseudoElement::Selection, 3);
        // Custom highlights (`::highlight(name)`, in the same map), for
        // the names that have rules.
        let mut highlights = Vec::new();
        if !data.selection.entries.is_empty() || !self.shadow.is_empty() {
            let mut names: Vec<u16> = Vec::new();
            let shadow_maps = self.shadow.values().map(|d| &d.selection);
            for m in std::iter::once(&data.selection).chain(shadow_maps) {
                for entry in &m.entries {
                    if let Some(PseudoElement::Highlight(id)) =
                        entry.selectors[entry.index].pseudo_element
                        && !names.contains(&id)
                    {
                        names.push(id);
                    }
                }
            }
            for id in names {
                let kind = PseudoElement::Highlight(id);
                self.highlight_kind = Some(kind);
                if let Some(cv) = pseudo(self, &data.selection, kind, 5) {
                    highlights.push((id, cv));
                }
            }
        }
        self.highlight_kind = None;
        let backdrop = if dom.in_top_layer(element) {
            pseudo(self, &data.backdrop, PseudoElement::Backdrop, 4)
                .filter(|s| s.display != Display::None)
        } else {
            None
        };
        self.last_matched = match reuse {
            Some(m) if !fresh && base.is_none() && m.base.is_none() => Some(m),
            Some(mut m) if !fresh => {
                // (In place when not shared: after a change of the `style`
                // attribute, it was made above.)
                match Arc::get_mut(&mut m) {
                    Some(own) => own.base = base,
                    None => {
                        m = Arc::new(MatchedBlocks {
                            primary: primary_matched,
                            pseudo: m.pseudo.clone(),
                            base,
                        });
                    }
                }
                Some(m)
            }
            _ => Some(Arc::new(MatchedBlocks {
                primary: primary_matched,
                pseudo: pseudo_matched,
                base,
            })),
        };
        self.known_revalidation = None;
        if let Some(sh) = &mut self.sharing {
            let recorded = sh.recording.take();
            if let Some(ident) = shared_ident {
                // (Its children may share with the other element's.)
                sh.idents.insert(element, ident);
            }
            if let (Some(mut entry), Some(m)) = (new_entry, &self.last_matched) {
                if let Some(mut r) = recorded {
                    r.sort_unstable();
                    entry.reval_siblings =
                        Some(r.iter().filter(|x| x.2).map(|x| (x.0, x.1)).collect());
                    entry.reval = Some(r.into_iter().map(|x| (x.0, x.1)).collect());
                }
                entry.matched = Some(m.clone());
                entry.ident = sh.next_ident;
                sh.next_ident += 1;
                sh.idents.insert(element, entry.ident);
                if sh.entries.len() >= SHARING_CACHE_SIZE {
                    sh.entries.remove(0);
                }
                sh.entries.push(*entry);
            }
        }
        if let Some(t) = timed {
            let mut c = COUNTERS.get();
            c.style_ns += t.elapsed().as_nanos() as u64;
            COUNTERS.set(c);
        }
        (
            ElementStyles {
                primary,
                before,
                after,
                marker,
                selection,
                backdrop,
                highlights,
            },
            custom,
        )
    }

    /// The block of the geometry attributes of SVG element `e` (see
    /// [`crate::svg::geometry_hints`]).
    fn svg_geometry(&mut self, element: NodeId, e: &ElementData) -> Option<Arc<DeclarationBlock>> {
        let dom = self.mctx.dom;
        let outermost = &*e.local_name == "svg"
            && dom.parent_element(element).is_none_or(|p| {
                dom.element(p).map(|pe| &pe.namespace) != Some(&Some(Namespace::Svg))
            });
        let css = crate::svg::geometry_hints(e, outermost);
        (!css.is_empty()).then(|| self.stylist.hint_block(css))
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
            // (By what they depend on: the text is built once for elements
            // alike.)
            let mut inputs = Vec::new();
            let hash = crate::svg::hint_inputs(e, outermost, parent.is_none(), &mut inputs);
            let same = |h: &SvgHints| {
                *h.name == *e.local_name
                    && h.flags == (outermost, parent.is_none())
                    && h.attributes.len() == inputs.len()
                    && h.attributes
                        .iter()
                        .zip(&inputs)
                        .all(|((a, b), (c, d))| **a == **c && **b == **d)
            };
            if let Some(h) = self
                .stylist
                .svg_hints
                .get(&hash)
                .and_then(|list| list.iter().find(|h| same(h)))
            {
                return h.block.clone();
            }
            let css = crate::svg::presentation_hints(e, outermost, parent.is_none());
            let block = (!css.is_empty()).then(|| self.stylist.hint_block(css));
            self.stylist
                .svg_hints
                .entry(hash)
                .or_default()
                .push(SvgHints {
                    name: e.local_name.to_string().into(),
                    flags: (outermost, parent.is_none()),
                    attributes: inputs.iter().map(|&(a, b)| (a.into(), b.into())).collect(),
                    block: block.clone(),
                });
            return block;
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
        Some(self.stylist.hint_block(css))
    }
}
