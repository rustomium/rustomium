//! Incremental relayout: layouts of unchanged subtrees are kept between
//! layout passes.
//!
//! Every pass builds a new box tree and matches it against the previous
//! pass's tree ([`diff`]): a box is *clean* when it and its whole subtree
//! are unchanged (same kind, node, pseudo-element, computed values, text,
//! replaced sizes, decorations and children). Changes of the DOM or of
//! computed styles therefore mark their boxes and all ancestors dirty
//! without a separate invalidation log, and the result cannot miss a
//! layout input the box tree carries (list markers, `::before` content,
//! image sizes, form-control sizes, inherited values, ...).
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

const NONE: u32 = u32::MAX;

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
    tree: BoxTree,
    font_generation: u64,
    fc: HashMap<BoxId, Vec<Rc<FcEntry>>>,
    block: HashMap<BoxId, Vec<Rc<BlockEntry>>>,
    intrinsic: HashMap<BoxId, IntrinsicSizes>,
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

    /// The number of boxes of the kept box tree (0 if none): a size hint
    /// for the next one.
    pub(crate) fn previous_boxes(&self) -> usize {
        self.prev.as_ref().map_or(0, |p| p.tree.len())
    }

    /// Whether a previous layout is kept.
    pub fn is_empty(&self) -> bool {
        self.prev.is_none()
    }

    pub(crate) fn take_previous(&mut self, font_generation: u64) -> Option<PreviousPass> {
        self.prev
            .take()
            .filter(|p| p.font_generation == font_generation)
            .map(PreviousPass)
    }

    pub(crate) fn store(&mut self, tree: BoxTree, font_generation: u64, rec: Recorded) {
        self.prev = Some(Previous {
            tree,
            font_generation,
            fc: rec.fc,
            block: rec.block,
            intrinsic: rec.intrinsic,
        });
    }
}

/// The previous pass, while the next one runs.
#[derive(Debug)]
pub(crate) struct PreviousPass(Previous);

/// What a pass records for the next one.
#[derive(Debug, Default)]
pub(crate) struct Recorded {
    fc: HashMap<BoxId, Vec<Rc<FcEntry>>>,
    block: HashMap<BoxId, Vec<Rc<BlockEntry>>>,
    pub(crate) intrinsic: HashMap<BoxId, IntrinsicSizes>,
}

/// Per-pass incremental state (in the [`LayoutContext`]).
#[derive(Debug, Default)]
pub(crate) struct PassState<'p> {
    prev: Option<&'p Previous>,
    /// New box → old box, for clean boxes.
    new_to_old: Vec<u32>,
    /// Old box → new box, for clean boxes.
    old_to_new: Vec<u32>,
    /// Boxes whose subtree has a rendered legend (never kept).
    legend: Vec<bool>,
    pub(crate) rec: Recorded,
    pub(crate) stats: IncrementalStats,
}

impl<'p> PassState<'p> {
    /// Matches `tree` (new, mutable to adopt the old tree's shared
    /// computed values where they are equal) against the previous pass.
    pub(crate) fn new(prev: Option<&'p PreviousPass>, tree: &mut BoxTree) -> PassState<'p> {
        let mut s = PassState {
            prev: prev.map(|p| &p.0),
            ..PassState::default()
        };
        s.stats.boxes = tree.len();
        if let Some(p) = s.prev {
            s.new_to_old = vec![NONE; tree.len()];
            s.old_to_new = vec![NONE; p.tree.len()];
            diff(&p.tree, tree, &mut s.new_to_old, &mut s.old_to_new);
            s.stats.clean = s.new_to_old.iter().filter(|&&o| o != NONE).count();
            s.stats.incremental = true;
        }
        s.legend = legend_flags(tree);
        s
    }

    /// Keeps the previous pass's min/max-content sizes of clean boxes this
    /// pass did not ask for (inside kept subtrees).
    pub(crate) fn carry_intrinsic(&mut self) {
        let Some(p) = self.prev else { return };
        for (old, sizes) in &p.intrinsic {
            if let Some(&n) = self.old_to_new.get(old.index())
                && n != NONE
            {
                self.rec
                    .intrinsic
                    .entry(BoxId::from_index(n as usize))
                    .or_insert(*sizes);
            }
        }
    }

    fn old_of(&self, id: BoxId) -> Option<BoxId> {
        match self.new_to_old.get(id.index()) {
            Some(&o) if o != NONE => Some(BoxId::from_index(o as usize)),
            _ => None,
        }
    }

    fn map_pending(&self, pending: &[PendingAbs]) -> Option<Vec<PendingAbs>> {
        pending
            .iter()
            .map(|p| {
                let n = *self.old_to_new.get(p.box_id.index())?;
                (n != NONE).then(|| PendingAbs {
                    box_id: BoxId::from_index(n as usize),
                    // Claimed already (the old box ids are stale anyway).
                    slot: None,
                    ..*p
                })
            })
            .collect()
    }
}

/// For each box, whether its subtree holds a fieldset's rendered legend.
fn legend_flags(tree: &BoxTree) -> Vec<bool> {
    let mut out = Vec::new();
    if !(0..tree.len()).any(|i| tree.get(BoxId::from_index(i)).rendered_legend.is_some()) {
        return out;
    }
    out = vec![false; tree.len()];
    fn visit(tree: &BoxTree, id: BoxId, out: &mut [bool], depth: usize) -> bool {
        let b = tree.get(id);
        let mut any = b.rendered_legend.is_some();
        if depth < crate::box_tree::MAX_DEPTH * 8 {
            for &c in &b.children {
                any |= visit(tree, c, out, depth + 1);
            }
        }
        out[id.index()] = any;
        any
    }
    if let Some(r) = tree.root() {
        visit(tree, r, &mut out, 0);
    }
    for (i, flag) in out.iter_mut().enumerate() {
        // Boxes outside the root's subtree (none expected): never kept.
        *flag |= tree.get(BoxId::from_index(i)).rendered_legend.is_some();
    }
    out
}

/// Whether two boxes are equal apart from their children. Equal computed
/// values in another allocation: anonymous boxes (and text directly in
/// them), whose values nobody else holds, adopt `old`'s; other boxes count
/// as changed, so their fragments always hold the embedder's shared values
/// (animations and paint-only changes patch fragments by pointer).
fn same_box(old: &LayoutBox, new: &mut LayoutBox, anon_parent: bool) -> bool {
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
        new.style = old.style.clone();
    }
    true
}

/// Children are matched by generating node, pseudo-element and kind.
fn same_key(a: &LayoutBox, b: &LayoutBox) -> bool {
    a.node == b.node
        && a.pseudo == b.pseudo
        && std::mem::discriminant(&a.kind) == std::mem::discriminant(&b.kind)
}

/// Matches the new tree against the old one, filling the maps for clean
/// boxes.
fn diff(old: &BoxTree, new: &mut BoxTree, n2o: &mut [u32], o2n: &mut [u32]) {
    let (Some(nr), Some(or)) = (new.root(), old.root()) else {
        return;
    };
    if same_key(old.get(or), new.get(nr)) {
        match_box(old, new, or, nr, n2o, o2n, false, 0);
    }
}

#[allow(clippy::too_many_arguments)]
fn match_box(
    old: &BoxTree,
    new: &mut BoxTree,
    o: BoxId,
    n: BoxId,
    n2o: &mut [u32],
    o2n: &mut [u32],
    anon_parent: bool,
    depth: usize,
) -> bool {
    let mut clean = same_box(old.get(o), new.get_mut(n), anon_parent);
    let anonymous = new.get(n).node.is_none();
    if depth > crate::box_tree::MAX_DEPTH * 8 {
        return false;
    }
    let old_children = &old.get(o).children;
    let mut j = 0;
    let mut skipped = false;
    // (By index: the recursion borrows `new` mutably.)
    for i in 0..new.get(n).children.len() {
        let nc = new.get(n).children[i];
        let found = (j..old_children.len().min(j + LOOKAHEAD))
            .find(|&k| same_key(old.get(old_children[k]), new.get(nc)));
        match found {
            Some(k) => {
                skipped |= k != j;
                let c = match_box(
                    old,
                    new,
                    old_children[k],
                    nc,
                    n2o,
                    o2n,
                    anonymous,
                    depth + 1,
                );
                clean &= c;
                j = k + 1;
            }
            None => {
                skipped = true;
                clean = false;
            }
        }
    }
    if skipped || j != old_children.len() {
        clean = false;
    }
    if clean {
        n2o[n.index()] = o.index() as u32;
        o2n[o.index()] = n.index() as u32;
    }
    clean
}

impl LayoutContext<'_> {
    /// Whether results of `id` may be kept (and looked up).
    pub(crate) fn cacheable(&self, id: BoxId) -> bool {
        self.incremental.is_some()
            && !self.subgrid.contains_key(&id)
            && !self
                .incremental
                .as_ref()
                .is_some_and(|s| s.legend.get(id.index()).copied().unwrap_or(false))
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
        let old = s.old_of(id)?;
        let e = s
            .prev?
            .fc
            .get(&old)?
            .iter()
            .find(|e| e.inputs == *inputs)?
            .clone();
        let pending = s.map_pending(&e.pending)?;
        let frag = e.frag.clone();
        s.stats.kept_contexts += 1;
        // Kept for the next pass too, under the new id (with new ids).
        let e = if pending
            .iter()
            .zip(&e.pending)
            .all(|(a, b)| a.box_id == b.box_id)
        {
            e
        } else {
            Rc::new(FcEntry {
                inputs: e.inputs,
                frag: e.frag.clone(),
                pending: pending.clone(),
            })
        };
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
        let old = s.old_of(id)?;
        let e = s
            .prev?
            .block
            .get(&old)?
            .iter()
            .find(|e| e.cb == cb)?
            .clone();
        let pending = s.map_pending(&e.pending)?;
        s.stats.kept_blocks += 1;
        let e = if pending
            .iter()
            .zip(&e.pending)
            .all(|(a, b)| a.box_id == b.box_id)
        {
            e
        } else {
            Rc::new(BlockEntry {
                cb: e.cb,
                frag: e.frag.clone(),
                offset: e.offset,
                margin_left: e.margin_left,
                mt: e.mt,
                mb: e.mb,
                top_separated: e.top_separated,
                leading: e.leading,
                trailing: e.trailing,
                queries: e.queries,
                pending: pending.clone(),
            })
        };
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
        let old = s.old_of(id)?;
        s.prev?.intrinsic.get(&old).copied()
    }
}

fn push_entry<T>(v: &mut Vec<Rc<T>>, e: Rc<T>) {
    if v.len() >= MAX_ENTRIES {
        v.remove(0);
    }
    v.push(e);
}
