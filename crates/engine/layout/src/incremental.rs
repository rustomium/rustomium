//! Incremental relayout: layouts of unchanged subtrees are kept between
//! layout passes.
//!
//! Every pass builds the document's boxes anew, into the arena of the box
//! tree kept from the previous pass, and matches them against that tree
//! ([`update_tree`]): a box is *clean* when it and its whole subtree are
//! unchanged (same kind, node, pseudo-element, computed values, text,
//! replaced sizes, decorations and children). Changes of the DOM or of
//! computed styles therefore mark their boxes and all ancestors dirty
//! without a separate invalidation log, and the result cannot miss a
//! layout input the box tree carries (list markers, `::before` content,
//! image sizes, form-control sizes, inherited values, ...).
//!
//! A clean box keeps the box of the previous pass, and with it its id
//! ([`BoxTree`] is an arena with stable ids): the results kept for it are
//! found under the same id. The other boxes of the previous pass are
//! released, the new ones take their slots.
//!
//! During layout, results are recorded at two kinds of boundaries and
//! reused in the next pass for clean boxes whose layout inputs are equal:
//!
//! - **independent formatting contexts** ([`block::layout_bfc_root`]: BFC
//!   roots, floats, inline-blocks, flex and grid containers and items,
//!   tables, table cells and captions, abspos boxes): the result depends
//!   only on the subtree and on [`FcInputs`] (horizontal metrics,
//!   containing block, forced height). Flex and grid containers relay out
//!   when an item changes, but keep the layouts of unchanged items whose
//!   inputs match; a table relays out as a whole.
//! - **in-flow blocks** in a block formatting context without floats
//!   ([`block::layout_in_flow_block`]): relative to its border box, such a
//!   block's layout depends only on its subtree and containing block; its
//!   margins collapse with the surrounding ones through the recorded
//!   leading and trailing margins ([`BlockEntry`]). Blocks in a BFC with
//!   floats relay out (conservative: floats intrude into lines).
//!
//! So a change relays out its box, the boxes on the path to the root and
//! whatever their changed sizes affect; everything else is copied (child
//! lists are shared, see [`crate::FragmentList`]). Line boxes of a changed
//! inline formatting context are rebuilt (re-shaping only that paragraph).
//! Min/max-content sizes of clean boxes are kept as well.
//!
//! Not kept: subtrees with a fieldset's rendered legend (their legend gap
//! is a side table), subgrids (their tracks come from the parent grid),
//! and everything after a font change (the cache is dropped).

use std::collections::HashMap;
use std::rc::Rc;

use crate::block::{Cb, PendingAbs, Strut};
use std::sync::Arc;

use crate::box_tree::{BoxId, BoxKind, BoxTree, LayoutBox};
use crate::context::{IntrinsicSizes, LayoutContext};
use crate::fragment::BoxFragment;
use crate::sizing::Horizontal;

/// Most kept results per box (a flex item is laid out with several inputs).
const MAX_ENTRIES: usize = 4;

/// How far ahead the children of a box are searched for a match (an
/// inserted or removed sibling shifts the rest).
const LOOKAHEAD: usize = 16;

/// Inputs of an independent formatting context's layout.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct FcInputs {
    pub(crate) h: Horizontal,
    pub(crate) cb: Cb,
    pub(crate) forced_height: Option<f32>,
    pub(crate) forced_definite: bool,
}

/// A kept independent formatting context layout.
#[derive(Debug)]
pub(crate) struct FcEntry {
    inputs: FcInputs,
    frag: BoxFragment,
    /// Pending abspos descendants, relative to `frag`.
    pending: Vec<PendingAbs>,
}

/// A kept in-flow block layout (see `block::place_kept_block`).
#[derive(Debug)]
pub(crate) struct BlockEntry {
    pub(crate) cb: Cb,
    /// The fragment, positioned at `offset` (see below).
    pub(crate) frag: BoxFragment,
    /// The fragment's position relative to the block's static border-box
    /// position (the relative-positioning offset).
    pub(crate) offset: (f32, f32),
    pub(crate) margin_left: f32,
    pub(crate) mt: f32,
    pub(crate) mb: f32,
    /// Border or padding separates the top margin from the contents.
    pub(crate) top_separated: bool,
    /// Margins inside that collapse with the top margin.
    pub(crate) leading: Strut,
    /// Margins at the end of the contents that collapse with the bottom
    /// margin.
    pub(crate) trailing: Strut,
    /// The smallest y (relative to the top border edge) at which the
    /// contents queried the block formatting context's floats: the layout
    /// is kept only while every float ends above it.
    pub(crate) queries: Option<f32>,
    /// Pending abspos descendants, relative to `frag`'s border box.
    pub(crate) pending: Vec<PendingAbs>,
}

/// Counters of one layout pass (for traces and load statistics).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[allow(missing_docs)]
pub struct IncrementalStats {
    /// Boxes in the tree.
    pub boxes: usize,
    /// Boxes built in this pass (the clean ones among them were replaced
    /// by the boxes of the previous pass they equal).
    pub built: usize,
    /// Clean boxes (unchanged subtrees) found by matching the previous tree.
    pub clean: usize,
    /// Formatting-context layouts kept.
    pub kept_contexts: usize,
    /// In-flow block layouts kept.
    pub kept_blocks: usize,
    /// Formatting-context and block layouts computed.
    pub laid_out: usize,
    /// Whether the previous layout was usable at all.
    pub incremental: bool,
    /// Time spent building the box tree, matching it against the previous
    /// one, and laying out (microseconds).
    pub build_us: u64,
    pub match_us: u64,
    pub layout_us: u64,
}

/// The results of a layout pass kept for the next one.
#[derive(Debug)]
struct Previous {
    /// The document's box tree (see [`BoxTree`]): the next pass updates it
    /// in place, so the boxes of unchanged subtrees keep their ids.
    tree: BoxTree,
    font_generation: u64,
    results: Recorded,
}

/// Layout results kept between passes (see the module docs). Owned by the
/// embedder per document and passed to [`crate::layout_incremental`].
#[derive(Debug, Default)]
pub struct LayoutCache {
    prev: Option<Previous>,
    /// Counters of the last pass.
    pub stats: IncrementalStats,
}

impl LayoutCache {
    /// An empty cache.
    pub fn new() -> Self {
        Self::default()
    }

    /// Forgets everything kept (the next layout is a full one).
    pub fn clear(&mut self) {
        self.prev = None;
    }

    /// Whether a previous layout is kept.
    pub fn is_empty(&self) -> bool {
        self.prev.is_none()
    }

    /// The kept box tree and the results recorded for it, if they were
    /// made with the fonts of `font_generation`.
    pub(crate) fn take_previous(
        &mut self,
        font_generation: u64,
    ) -> Option<(BoxTree, PreviousPass)> {
        self.prev
            .take()
            .filter(|p| p.font_generation == font_generation)
            .map(|p| (p.tree, PreviousPass(p.results)))
    }

    pub(crate) fn store(&mut self, tree: BoxTree, font_generation: u64, rec: Recorded) {
        self.prev = Some(Previous {
            tree,
            font_generation,
            results: rec,
        });
    }
}

/// The results of the previous pass, while the next one runs.
#[derive(Debug)]
pub(crate) struct PreviousPass(Recorded);

/// What a pass records for the next one.
#[derive(Debug, Default)]
pub(crate) struct Recorded {
    fc: HashMap<BoxId, Vec<Rc<FcEntry>>>,
    block: HashMap<BoxId, Vec<Rc<BlockEntry>>>,
    pub(crate) intrinsic: HashMap<BoxId, IntrinsicSizes>,
}

/// Per-pass incremental state (in the [`LayoutContext`]).
#[derive(Debug)]
pub(crate) struct PassState<'p> {
    /// The previous pass's results: valid for the boxes kept from it
    /// ([`BoxTree::is_kept`]), under the same ids.
    prev: Option<&'p Recorded>,
    tree: &'p BoxTree,
    pub(crate) rec: Recorded,
    pub(crate) stats: IncrementalStats,
}

impl<'p> PassState<'p> {
    /// The state of a pass over `tree`, which was updated
    /// ([`update_tree`]) from the tree `prev` was recorded with.
    pub(crate) fn new(prev: Option<&'p PreviousPass>, tree: &'p BoxTree) -> PassState<'p> {
        let mut s = PassState {
            prev: prev.map(|p| &p.0),
            tree,
            rec: Recorded::default(),
            stats: IncrementalStats::default(),
        };
        s.stats.boxes = tree.len();
        if s.prev.is_some() {
            s.stats.clean = tree.kept();
            s.stats.incremental = true;
        }
        s
    }

    /// Keeps the previous pass's min/max-content sizes of clean boxes this
    /// pass did not ask for (inside kept subtrees).
    pub(crate) fn carry_intrinsic(&mut self) {
        let Some(p) = self.prev else { return };
        for (id, sizes) in &p.intrinsic {
            if self.tree.is_kept(*id) {
                self.rec.intrinsic.entry(*id).or_insert(*sizes);
            }
        }
    }

    /// The previous pass's results, if box `id` is clean.
    fn kept(&self, id: BoxId) -> Option<&'p Recorded> {
        self.prev.filter(|_| self.tree.is_kept(id))
    }
}

/// The pending abspos boxes of a kept layout: their slots were claimed
/// when it was made.
fn claimed(pending: &[PendingAbs]) -> Vec<PendingAbs> {
    pending
        .iter()
        .map(|p| PendingAbs { slot: None, ..*p })
        .collect()
}

/// Whether old box `o` and new box `n` are equal apart from their children.
/// Equal computed values in another allocation: anonymous boxes (and text
/// directly in them), whose values nobody else holds, adopt `o`'s; other
/// boxes count as changed, so their fragments always hold the embedder's
/// shared values (animations and paint-only changes patch fragments by
/// pointer).
fn same_box(tree: &mut BoxTree, o: BoxId, n: BoxId, anon_parent: bool) -> bool {
    let (old, new) = (tree.get(o), tree.get(n));
    if old.node != new.node
        || old.pseudo != new.pseudo
        || old.kind != new.kind
        || old.first_part != new.first_part
        || old.last_part != new.last_part
        || old.span != new.span
        || old.row_span != new.row_span
        || old.rendered_legend != new.rendered_legend
        || old.children.len() != new.children.len()
        || old.decorations != new.decorations
    {
        return false;
    }
    if !Arc::ptr_eq(&old.style, &new.style) {
        if *old.style != *new.style {
            return false;
        }
        let anonymous = new.node.is_none() || (matches!(new.kind, BoxKind::Text(_)) && anon_parent);
        if !anonymous {
            return false;
        }
        let style = old.style.clone();
        tree.get_mut(n).style = style;
    }
    true
}

/// Children are matched by generating node, pseudo-element and kind.
fn same_key(a: &LayoutBox, b: &LayoutBox) -> bool {
    a.node == b.node
        && a.pseudo == b.pseudo
        && std::mem::discriminant(&a.kind) == std::mem::discriminant(&b.kind)
}

/// Makes `new` the tree's root: the root of the boxes this pass added to
/// the arena ([`BoxTree::build_into`]). It is matched against the previous
/// root: where a new box and its whole subtree equal the old box they are
/// matched with (same kind, node, pseudo-element, computed values, text,
/// replaced sizes, decorations and children), the old box takes the new
/// one's place, keeping its id, and the new one is released. All other old
/// boxes are released. Afterwards the boxes kept from earlier passes
/// ([`BoxTree::is_kept`]) are exactly the clean ones.
pub(crate) fn update_tree(tree: &mut BoxTree, new: Option<BoxId>) {
    let root = match (tree.root(), new) {
        (None, n) => n,
        (Some(o), None) => {
            release_subtree(tree, o);
            None
        }
        (Some(o), Some(n)) if o == n => Some(n),
        (Some(o), Some(n)) => {
            if !same_key(tree.get(o), tree.get(n)) {
                release_subtree(tree, o);
                Some(n)
            } else if match_box(tree, o, n, false, 0) {
                Some(o)
            } else {
                Some(n)
            }
        }
    };
    tree.set_root(root);
}

/// Releases old box `id` and its descendants.
fn release_subtree(tree: &mut BoxTree, id: BoxId) {
    let mut stack = vec![id];
    while let Some(id) = stack.pop() {
        stack.append(&mut tree.get_mut(id).children);
        tree.release(id);
    }
}

/// Matches new box `n` against old box `o` (they have the same key). If
/// they and their subtrees are equal, `n` is released and `true` returned:
/// the caller uses `o` instead. Otherwise `o` is released, with the
/// subtrees of those of its children that no child of `n` was matched with.
fn match_box(tree: &mut BoxTree, o: BoxId, n: BoxId, anon_parent: bool, depth: usize) -> bool {
    let mut clean = same_box(tree, o, n, anon_parent);
    let anonymous = tree.get(n).node.is_none();
    if depth > crate::box_tree::MAX_DEPTH * 8 {
        release_subtree(tree, o);
        return false;
    }
    // (Nothing reads the children of `o` while its subtree is matched.)
    let old_children = std::mem::take(&mut tree.get_mut(o).children);
    let mut j = 0;
    let mut skipped = false;
    // (By index: the recursion borrows the tree mutably.)
    for i in 0..tree.get(n).children.len() {
        let nc = tree.get(n).children[i];
        let found = (j..old_children.len().min(j + LOOKAHEAD))
            .find(|&k| same_key(tree.get(old_children[k]), tree.get(nc)));
        match found {
            Some(k) => {
                // The old children skipped over find no partner.
                for &s in &old_children[j..k] {
                    release_subtree(tree, s);
                }
                skipped |= k != j;
                let c = match_box(tree, old_children[k], nc, anonymous, depth + 1);
                if c {
                    tree.get_mut(n).children[i] = old_children[k];
                }
                clean &= c;
                j = k + 1;
            }
            None => {
                skipped = true;
                clean = false;
            }
        }
    }
    for &s in &old_children[j..] {
        release_subtree(tree, s);
    }
    if skipped || j != old_children.len() {
        clean = false;
    }
    if clean {
        // The children of `n` are those of `o` now.
        tree.get_mut(o).children = old_children;
        tree.release(n);
    } else {
        tree.release(o);
    }
    clean
}

impl LayoutContext<'_> {
    /// Whether results of `id` may be kept (and looked up).
    pub(crate) fn cacheable(&self, id: BoxId) -> bool {
        self.incremental.is_some() && !self.subgrid.contains_key(&id) && !self.tree.has_legend(id)
    }

    /// A kept layout of formatting context `id` for `inputs`: from this
    /// pass (the same box laid out again with the same inputs) or from the
    /// previous one (an unchanged subtree).
    pub(crate) fn kept_fc(
        &mut self,
        id: BoxId,
        inputs: &FcInputs,
    ) -> Option<(BoxFragment, Vec<PendingAbs>)> {
        let s = self.incremental.as_mut()?;
        if let Some(e) = s
            .rec
            .fc
            .get(&id)
            .and_then(|v| v.iter().find(|e| e.inputs == *inputs))
        {
            s.stats.kept_contexts += 1;
            return Some((e.frag.clone(), e.pending.clone()));
        }
        let e = s
            .kept(id)?
            .fc
            .get(&id)?
            .iter()
            .find(|e| e.inputs == *inputs)?
            .clone();
        let pending = claimed(&e.pending);
        let frag = e.frag.clone();
        s.stats.kept_contexts += 1;
        // Kept for the next pass too.
        push_entry(s.rec.fc.entry(id).or_default(), e);
        Some((frag, pending))
    }

    /// Records the layout of formatting context `id`.
    pub(crate) fn record_fc(
        &mut self,
        id: BoxId,
        inputs: FcInputs,
        result: &(BoxFragment, Vec<PendingAbs>),
    ) {
        let Some(s) = self.incremental.as_mut() else {
            return;
        };
        s.stats.laid_out += 1;
        let e = Rc::new(FcEntry {
            inputs,
            frag: result.0.clone(),
            pending: result.1.clone(),
        });
        push_entry(s.rec.fc.entry(id).or_default(), e);
    }

    /// A kept layout of in-flow block `id` for containing block `cb`, with
    /// its pending abspos descendants (relative to its border box).
    pub(crate) fn kept_block(
        &mut self,
        id: BoxId,
        cb: Cb,
    ) -> Option<(Rc<BlockEntry>, Vec<PendingAbs>)> {
        if !self.cacheable(id) {
            return None;
        }
        let s = self.incremental.as_mut()?;
        if let Some(e) = s
            .rec
            .block
            .get(&id)
            .and_then(|v| v.iter().find(|e| e.cb == cb))
        {
            s.stats.kept_blocks += 1;
            return Some((e.clone(), e.pending.clone()));
        }
        let e = s
            .kept(id)?
            .block
            .get(&id)?
            .iter()
            .find(|e| e.cb == cb)?
            .clone();
        let pending = claimed(&e.pending);
        s.stats.kept_blocks += 1;
        // Kept for the next pass too.
        push_entry(s.rec.block.entry(id).or_default(), e.clone());
        Some((e, pending))
    }

    /// Records the layout of in-flow block `id`.
    pub(crate) fn record_block(&mut self, id: BoxId, entry: BlockEntry) {
        if !self.cacheable(id) {
            return;
        }
        let Some(s) = self.incremental.as_mut() else {
            return;
        };
        s.stats.laid_out += 1;
        push_entry(s.rec.block.entry(id).or_default(), Rc::new(entry));
    }

    /// Min/max-content sizes of clean box `id` from the previous pass.
    pub(crate) fn kept_intrinsic(&self, id: BoxId) -> Option<IntrinsicSizes> {
        let s = self.incremental.as_ref()?;
        s.kept(id)?.intrinsic.get(&id).copied()
    }
}

fn push_entry<T>(v: &mut Vec<Rc<T>>, e: Rc<T>) {
    if v.len() >= MAX_ENTRIES {
        v.remove(0);
    }
    v.push(e);
}

#[cfg(test)]
mod tests {
    use rustomium_dom::Dom;
    use rustomium_text::FontContext;

    use crate::testing::SimpleStyler;
    use crate::{
        LayoutCache, LayoutOptions, Size, first_difference, layout_incremental, layout_with_options,
    };

    /// The kept tree is updated in place: released slots are reused, and
    /// every box of the arena is in the tree.
    #[test]
    fn passes_update_the_tree_in_place() {
        let html = "<table><tr><td>a</td> <td>b</td></tr> text</table>\
            <ul><li>one</li><li>two <b>bold</b></li></ul>\
            <div id=a><span>inline <div>block</div> split</span></div><p>tail</p>";
        let (dom, doc) = Dom::parse_html(html, Default::default());
        let mut fonts = FontContext::bundled_only();
        let options = LayoutOptions {
            viewport: Size::new(800.0, 600.0),
            intrinsic_sizes: None,
        };
        let mut cache = LayoutCache::new();
        let mut slots = 0;
        for pass in 0..4 {
            // (The test styler allocates new values each time: every box
            // with a node is new in every pass, anonymous ones are kept.)
            let styles = SimpleStyler::new(&dom, doc, "td { padding: 1px }");
            let incremental =
                layout_incremental(&dom, doc, &styles, &mut fonts, options, &mut cache);
            let full = layout_with_options(&dom, doc, &styles, &mut fonts, options);
            assert_eq!(first_difference(&incremental, &full, &dom), None);
            let tree = &cache.prev.as_ref().expect("kept").tree;
            assert_eq!(tree.check_consistency(), Ok(()));
            assert_eq!(cache.stats.boxes, tree.len());
            assert_eq!(cache.stats.incremental, pass > 0);
            if pass == 1 {
                slots = tree.slot_count();
                // (Both trees are in the arena while they are matched; the
                // builder also makes a few boxes it then leaves out.)
                assert!(
                    slots <= 2 * tree.len() + 8,
                    "{slots} slots, {} boxes",
                    tree.len()
                );
            } else if pass > 1 {
                assert_eq!(tree.slot_count(), slots, "released slots are reused");
            }
        }
    }
}
